//! Pure-Rust parser for UVC VideoControl Extension Unit (`VC_EXTENSION_UNIT`) descriptors.
//!
//! Used to identify the Microsoft Camera Control Extension Unit (`MS_CAMERA_CONTROL_XU`,
//! `{0f3f95dc-2632-4c4e-92c9-a04782f43bc8}`) and prioritize its documented controls before
//! falling back to the exhaustive `(unit, selector)` search.

use std::io::Read;
use std::path::Path;

/// Standard USB descriptor type for a Device descriptor.
const USB_DESCRIPTOR_TYPE_DEVICE: u8 = 0x01;
/// Standard USB descriptor type for a Configuration descriptor.
const USB_DESCRIPTOR_TYPE_CONFIGURATION: u8 = 0x02;
/// Standard USB descriptor type for an Interface descriptor.
pub const USB_DESCRIPTOR_TYPE_INTERFACE: u8 = 0x04;
/// Class-specific Interface descriptor type (`CS_INTERFACE`).
pub const USB_DESCRIPTOR_TYPE_CS_INTERFACE: u8 = 0x24;
/// UVC VideoControl `VC_HEADER` descriptor subtype.
pub const UVC_VC_HEADER: u8 = 0x01;
/// UVC VideoControl `VC_EXTENSION_UNIT` descriptor subtype.
pub const UVC_VC_EXTENSION_UNIT: u8 = 0x06;
/// USB Video device class (`CC_VIDEO`).
pub const USB_CLASS_VIDEO: u8 = 0x0e;
/// USB VideoControl interface subclass (`SC_VIDEOCONTROL`).
pub const USB_SUBCLASS_VIDEO_CONTROL: u8 = 0x01;

/// Microsoft Camera Control Extension Unit GUID (`MS_CAMERA_CONTROL_XU`):
/// `{0f3f95dc-2632-4c4e-92c9-a04782f43bc8}`.
///
/// Stored in Microsoft mixed-endian wire layout as transmitted in USB descriptors:
/// Data1 (u32 LE), Data2 (u16 LE), Data3 (u16 LE), Data4 (8 bytes big-endian).
pub const MS_CAMERA_CONTROL_XU_GUID: [u8; 16] = [
    0xdc, 0x95, 0x3f, 0x0f, // 0f3f95dc (u32 LE)
    0x32, 0x26, // 2632 (u16 LE)
    0x4e, 0x4c, // 4c4e (u16 LE)
    0x92, 0xc9, // 92c9 (bytes)
    0xa0, 0x47, 0x82, 0xf4, 0x3b, 0xc8, // a04782f43bc8 (bytes)
];

/// MSXU control selector `0x06` (`FACE_AUTHENTICATION` /
/// `KSPROPERTY_CAMERACONTROL_EXTENDED_IRTORCHMODE` / `KSPROPERTY_CAMERACONTROL_EXTENDED_FACEAUTH_MODE`).
///
/// Per UVC specification, bit `N` (0-based) of `bmControls` corresponds to selector `N + 1`,
/// so selector `0x06` is bit 5 (`bmControls[0] & 0x20`).
pub const MSXU_SELECTOR_IR_TORCH_MODE: u8 = 0x06;

const SYSFS_V4L_DIR: &str = "/sys/class/video4linux";
/// Maximum bytes to read from a USB device's sysfs `descriptors` file.
/// A single USB device + configuration descriptor can be at most ~64 KiB,
/// so 128 KiB covers valid descriptors while bounding reads safely.
const MAX_DESCRIPTORS_LEN: u64 = 128 * 1024;

/// A parsed UVC `VC_EXTENSION_UNIT` descriptor (`bDescriptorType = 0x24`, `bDescriptorSubtype = 0x06`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionUnitDescriptor {
    /// USB interface number (`bInterfaceNumber`) containing this extension unit, if known.
    pub interface_number: Option<u8>,
    /// UVC specification version (`bcdUVC`) from the enclosing `VC_HEADER`, e.g. `0x0110` or `0x0150`.
    pub uvc_version: Option<u16>,
    /// Extension unit ID (`bUnitID`).
    pub unit_id: u8,
    /// Raw 16-byte `guidExtensionCode` in USB descriptor (mixed-endian) wire order.
    pub guid: [u8; 16],
    /// Declared number of controls (`bNumControls`).
    pub num_controls: u8,
    /// Little-endian bitmap of supported controls (`bmControls`).
    /// Bit `N` (0-based) corresponds to selector `N + 1`.
    pub controls_bitmap: Vec<u8>,
}

impl ExtensionUnitDescriptor {
    /// Returns `true` if this extension unit matches `MS_CAMERA_CONTROL_XU`.
    pub fn is_msxu(&self) -> bool {
        self.guid == MS_CAMERA_CONTROL_XU_GUID
    }

    /// Returns `true` if the given 1-based UVC selector bit is set in `bmControls`.
    pub fn supports_selector(&self, selector: u8) -> bool {
        let Some(bit_index) = selector.checked_sub(1).map(usize::from) else {
            return false;
        };
        let byte_index = bit_index / 8;
        let bit_mask = 1u8 << (bit_index % 8);
        self.controls_bitmap
            .get(byte_index)
            .is_some_and(|byte| (byte & bit_mask) != 0)
    }

    /// Decodes all set control bits in `bmControls` into 1-based UVC selectors in ascending order.
    ///
    /// Selectors above `u8::MAX` (255) cannot be represented in a UVC control query and are skipped.
    pub fn selectors(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (byte_index, &byte) in self.controls_bitmap.iter().enumerate() {
            // Selectors are 1-based u8 values (1..=255), so bytes at index >= 32 (bit >= 256)
            // cannot represent valid UVC control selectors.
            if byte_index >= 32 {
                break;
            }
            if byte == 0 {
                continue;
            }
            for bit in 0..8usize {
                if (byte & (1u8 << bit)) != 0 {
                    let Some(selector) = byte_index
                        .checked_mul(8)
                        .and_then(|base| base.checked_add(bit))
                        .and_then(|bit_index| bit_index.checked_add(1))
                        .and_then(|s| u8::try_from(s).ok())
                    else {
                        continue;
                    };
                    out.push(selector);
                }
            }
        }
        out
    }
}

/// A `(unit, selector)` candidate extracted from a USB UVC extension unit descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlCandidate {
    pub unit: u8,
    pub selector: u8,
}

/// Parses all valid UVC `VC_EXTENSION_UNIT` descriptors from raw USB descriptor bytes.
///
/// Only descriptors under a VideoControl interface (`bInterfaceClass = 0x0e`,
/// `bInterfaceSubClass = 0x01`) are returned. When `target_interface` is `Some(num)`,
/// only descriptors belonging to that `bInterfaceNumber` are included.
///
/// Parsing stops safely if a descriptor length is invalid (`< 2`) or extends past `data`.
/// Individual malformed `VC_EXTENSION_UNIT` descriptors are skipped without failing the walk.
pub fn parse_extension_units(
    data: &[u8],
    target_interface: Option<u8>,
) -> Vec<ExtensionUnitDescriptor> {
    let mut units = Vec::new();
    let mut offset = 0usize;
    let mut current_interface: Option<(u8, u8, u8)> = None;
    let mut current_uvc_version: Option<u16> = None;

    while offset < data.len() {
        let blen = data[offset] as usize;
        if blen < 2 {
            break;
        }
        let Some(end) = offset.checked_add(blen) else {
            break;
        };
        if end > data.len() {
            break;
        }
        let desc = &data[offset..end];
        offset = end;

        match desc[1] {
            USB_DESCRIPTOR_TYPE_DEVICE | USB_DESCRIPTOR_TYPE_CONFIGURATION => {
                current_interface = None;
                current_uvc_version = None;
            }
            USB_DESCRIPTOR_TYPE_INTERFACE => {
                if desc.len() >= 9 {
                    current_interface = Some((desc[2], desc[5], desc[6]));
                } else {
                    current_interface = None;
                }
                current_uvc_version = None;
            }
            USB_DESCRIPTOR_TYPE_CS_INTERFACE => {
                let Some((if_num, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL)) = current_interface
                else {
                    continue;
                };
                if desc.len() < 3 {
                    continue;
                }
                match desc[2] {
                    UVC_VC_HEADER => {
                        if desc.len() >= 5 {
                            current_uvc_version = Some(u16::from_le_bytes([desc[3], desc[4]]));
                        }
                    }
                    UVC_VC_EXTENSION_UNIT => {
                        if target_interface.is_some_and(|target| target != if_num) {
                            continue;
                        }
                        if let Some(xu) =
                            parse_vc_extension_unit(desc, Some(if_num), current_uvc_version)
                        {
                            units.push(xu);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    units
}

/// Parses a single `VC_EXTENSION_UNIT` descriptor slice according to UVC 1.1 Table 3-9 / 1.5 Table 3-10.
fn parse_vc_extension_unit(
    desc: &[u8],
    interface_number: Option<u8>,
    uvc_version: Option<u16>,
) -> Option<ExtensionUnitDescriptor> {
    // Fixed header before baSourceID is 22 bytes (indices 0..=21):
    //   0: bLength
    //   1: bDescriptorType (0x24)
    //   2: bDescriptorSubtype (0x06)
    //   3: bUnitID
    //   4..20: guidExtensionCode (16 bytes)
    //   20: bNumControls
    //   21: bNrInPins (p)
    //   22..22+p: baSourceID
    //   22+p: bControlSize (n)
    //   23+p..23+p+n: bmControls
    //   23+p+n: iExtension
    if desc.len() < 24
        || desc[1] != USB_DESCRIPTOR_TYPE_CS_INTERFACE
        || desc[2] != UVC_VC_EXTENSION_UNIT
    {
        return None;
    }

    // Per UVC 1.1/1.5 Section 3.7.2.7, `bUnitID` is a non-zero constant uniquely
    // identifying the unit; ID 0 addresses the VideoControl interface itself.
    let unit_id = desc[3];
    if unit_id == 0 {
        return None;
    }
    let guid: [u8; 16] = desc.get(4..20)?.try_into().ok()?;
    let num_controls = desc[20];
    let nr_in_pins = usize::from(desc[21]);

    let ctrl_size_offset = 22usize.checked_add(nr_in_pins)?;
    let ctrl_size = usize::from(*desc.get(ctrl_size_offset)?);
    let controls_start = ctrl_size_offset.checked_add(1)?;
    let controls_end = controls_start.checked_add(ctrl_size)?;
    // Must also contain the trailing `iExtension` byte.
    // Checking `desc.len() < min_len` (rather than `!=`) matches Linux `uvcvideo`
    // so descriptors with trailing padding bytes are handled safely.
    let min_len = controls_end.checked_add(1)?;
    if desc.len() < min_len {
        return None;
    }

    Some(ExtensionUnitDescriptor {
        interface_number,
        uvc_version,
        unit_id,
        guid,
        num_controls,
        controls_bitmap: desc[controls_start..controls_end].to_vec(),
    })
}

/// Extracts MSXU `(unit, selector)` candidates from raw USB descriptors.
///
/// Candidates for selector `0x06` (`MSXU_SELECTOR_IR_TORCH_MODE` / `FACE_AUTHENTICATION`)
/// are placed first in unit discovery order, followed by any other advertised MSXU selectors.
/// Duplicate `(unit, selector)` entries are removed while preserving priority order.
pub fn msxu_candidates_from_descriptors(
    data: &[u8],
    target_interface: Option<u8>,
) -> Vec<ControlCandidate> {
    let msxu_units: Vec<ExtensionUnitDescriptor> = parse_extension_units(data, target_interface)
        .into_iter()
        .filter(ExtensionUnitDescriptor::is_msxu)
        .collect();

    let mut candidates = Vec::new();
    let push_unique = |list: &mut Vec<ControlCandidate>, unit: u8, selector: u8| {
        let candidate = ControlCandidate { unit, selector };
        if !list.contains(&candidate) {
            list.push(candidate);
        }
    };

    // Priority 1: IR torch / face authentication selector 0x06.
    for xu in &msxu_units {
        if xu.supports_selector(MSXU_SELECTOR_IR_TORCH_MODE) {
            push_unique(&mut candidates, xu.unit_id, MSXU_SELECTOR_IR_TORCH_MODE);
        }
    }

    // Priority 2: remaining advertised MSXU selectors.
    for xu in &msxu_units {
        for selector in xu.selectors() {
            if selector != MSXU_SELECTOR_IR_TORCH_MODE {
                push_unique(&mut candidates, xu.unit_id, selector);
            }
        }
    }

    candidates
}

/// Extracts only the prioritized IR torch / face authentication (`0x06`) MSXU candidates.
pub fn msxu_ir_candidates_from_descriptors(
    data: &[u8],
    target_interface: Option<u8>,
) -> Vec<ControlCandidate> {
    msxu_candidates_from_descriptors(data, target_interface)
        .into_iter()
        .filter(|c| c.selector == MSXU_SELECTOR_IR_TORCH_MODE)
        .collect()
}

/// Validates that a resolved V4L device node name is strictly `video<digits>`.
///
/// Prevents unexpected path traversal when constructing `/sys/class/video4linux/<node>`.
fn is_valid_video_node_name(name: &str) -> bool {
    name.strip_prefix("video")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads only MSXU selector `0x06` (`FACE_AUTHENTICATION` / `IRTORCHMODE`) candidates
/// for `dev_path` from Linux sysfs (strictly read-only).
pub fn read_msxu_ir_candidates_for_device(dev_path: &Path) -> Vec<ControlCandidate> {
    let Some((descriptors, if_num)) =
        read_usb_descriptors_from_sysfs(Path::new(SYSFS_V4L_DIR), dev_path)
    else {
        return Vec::new();
    };
    let candidates = msxu_ir_candidates_from_descriptors(&descriptors, Some(if_num));
    log::debug!(
        "Parsed {} MSXU IR candidate(s) for {} (USB interface {}): {:?}",
        candidates.len(),
        dev_path.display(),
        if_num,
        candidates
    );
    candidates
}

#[cfg(test)]
fn read_msxu_candidates_from_sysfs(sysfs_dir: &Path, dev_path: &Path) -> Vec<ControlCandidate> {
    let Some((descriptors, if_num)) = read_usb_descriptors_from_sysfs(sysfs_dir, dev_path) else {
        return Vec::new();
    };
    let candidates = msxu_candidates_from_descriptors(&descriptors, Some(if_num));
    log::debug!(
        "Parsed {} MSXU candidate(s) for {} (USB interface {}): {:?}",
        candidates.len(),
        dev_path.display(),
        if_num,
        candidates
    );
    candidates
}

fn read_usb_descriptors_from_sysfs(sysfs_dir: &Path, dev_path: &Path) -> Option<(Vec<u8>, u8)> {
    let canonical_node = dev_path.canonicalize().ok()?;
    let node_name = canonical_node.file_name()?.to_str()?;
    if !is_valid_video_node_name(node_name) {
        log::debug!(
            "Skipping USB descriptor lookup for non-video node name {:?}.",
            node_name
        );
        return None;
    }

    let node_dir = sysfs_dir.join(node_name);
    let interface_dir = node_dir.join("device").canonicalize().ok()?;
    // Per Linux USB sysfs ABI, `bInterfaceNumber` is formatted as lowercase hex ("%02x").
    let if_num_str = std::fs::read_to_string(interface_dir.join("bInterfaceNumber")).ok()?;
    let if_num = u8::from_str_radix(if_num_str.trim(), 16).ok()?;

    let usb_dir = interface_dir.parent()?;
    let descriptors_path = usb_dir.join("descriptors");
    let file = match std::fs::File::open(&descriptors_path) {
        Ok(file) => file,
        Err(err) => {
            log::debug!(
                "Could not open USB descriptors at {}: {err}.",
                descriptors_path.display()
            );
            return None;
        }
    };

    let mut buf = Vec::new();
    if let Err(err) = file.take(MAX_DESCRIPTORS_LEN).read_to_end(&mut buf) {
        log::debug!(
            "Could not read USB descriptors from {}: {err}.",
            descriptors_path.display()
        );
        return None;
    }

    Some((buf, if_num))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// Builds a minimal USB Interface descriptor (9 bytes).
    fn iface_desc(if_num: u8, alt: u8, class: u8, subclass: u8, proto: u8) -> Vec<u8> {
        vec![
            9,
            USB_DESCRIPTOR_TYPE_INTERFACE,
            if_num,
            alt,
            1,
            class,
            subclass,
            proto,
            0,
        ]
    }

    /// Builds a minimal UVC `VC_HEADER` descriptor (13 bytes, 1 streaming interface).
    fn vc_header_desc(bcd_uvc: u16, streaming_if: u8) -> Vec<u8> {
        let [lo, hi] = bcd_uvc.to_le_bytes();
        vec![
            13,
            USB_DESCRIPTOR_TYPE_CS_INTERFACE,
            UVC_VC_HEADER,
            lo,
            hi,
            0,
            0,
            0,
            0,
            0,
            0,
            1,
            streaming_if,
        ]
    }

    /// Builds a spec-compliant UVC `VC_EXTENSION_UNIT` descriptor.
    fn xu_desc(
        unit_id: u8,
        guid: [u8; 16],
        num_controls: u8,
        source_ids: &[u8],
        bm_controls: &[u8],
        i_extension: u8,
    ) -> Vec<u8> {
        let b_len = 24 + source_ids.len() + bm_controls.len();
        let mut d = Vec::with_capacity(b_len);
        d.push(u8::try_from(b_len).unwrap());
        d.push(USB_DESCRIPTOR_TYPE_CS_INTERFACE);
        d.push(UVC_VC_EXTENSION_UNIT);
        d.push(unit_id);
        d.extend_from_slice(&guid);
        d.push(num_controls);
        d.push(u8::try_from(source_ids.len()).unwrap());
        d.extend_from_slice(source_ids);
        d.push(u8::try_from(bm_controls.len()).unwrap());
        d.extend_from_slice(bm_controls);
        d.push(i_extension);
        d
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            out.extend_from_slice(p);
        }
        out
    }

    #[test]
    fn test_msxu_guid_mixed_endian_encoding() {
        // {0f3f95dc-2632-4c4e-92c9-a04782f43bc8}
        let mut expected = [0u8; 16];
        expected[0..4].copy_from_slice(&0x0f3f_95dcu32.to_le_bytes());
        expected[4..6].copy_from_slice(&0x2632u16.to_le_bytes());
        expected[6..8].copy_from_slice(&0x4c4eu16.to_le_bytes());
        expected[8..16].copy_from_slice(&[0x92, 0xc9, 0xa0, 0x47, 0x82, 0xf4, 0x3b, 0xc8]);
        assert_eq!(MS_CAMERA_CONTROL_XU_GUID, expected);
    }

    #[test]
    fn test_thinkpad_p16s_gen2_uvc11_ir_and_rgb_interfaces() {
        // Issue #301: ThinkPad P16s Gen 2 (Chicony/SunplusIT 04f2:b7c0)
        // RGB interface 0: same MSXU GUID, bmControls = [0x06, 0x01, 0x00, 0x00] -> 0x02, 0x03, 0x09 (no 0x06)
        // IR interface 2:  MSXU unit 7,    bmControls = [0xe6, 0x01, 0x00, 0x00] -> 0x02, 0x03, 0x06, 0x07, 0x08, 0x09
        let stream = concat(&[
            iface_desc(0, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            vc_header_desc(0x0110, 1),
            xu_desc(
                7,
                MS_CAMERA_CONTROL_XU_GUID,
                3,
                &[1],
                &[0x06, 0x01, 0x00, 0x00],
                0,
            ),
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            vc_header_desc(0x0110, 3),
            xu_desc(
                7,
                MS_CAMERA_CONTROL_XU_GUID,
                6,
                &[9],
                &[0xe6, 0x01, 0x00, 0x00],
                0,
            ),
        ]);

        // RGB interface must NOT produce selector 0x06.
        let rgb_units = parse_extension_units(&stream, Some(0));
        assert_eq!(rgb_units.len(), 1);
        assert_eq!(rgb_units[0].uvc_version, Some(0x0110));
        assert_eq!(rgb_units[0].selectors(), vec![0x02, 0x03, 0x09]);
        assert!(!rgb_units[0].supports_selector(MSXU_SELECTOR_IR_TORCH_MODE));
        assert!(msxu_ir_candidates_from_descriptors(&stream, Some(0)).is_empty());

        // IR interface produces unit 7 with selector 0x06 prioritized first.
        let ir_units = parse_extension_units(&stream, Some(2));
        assert_eq!(ir_units.len(), 1);
        assert_eq!(ir_units[0].unit_id, 7);
        assert_eq!(
            ir_units[0].selectors(),
            vec![0x02, 0x03, 0x06, 0x07, 0x08, 0x09]
        );
        let candidates = msxu_candidates_from_descriptors(&stream, Some(2));
        assert_eq!(
            candidates[0],
            ControlCandidate {
                unit: 7,
                selector: 0x06
            }
        );
        assert_eq!(
            msxu_ir_candidates_from_descriptors(&stream, Some(2)),
            vec![ControlCandidate {
                unit: 7,
                selector: 0x06
            }]
        );
    }

    #[test]
    fn test_thinkpad_x13_yoga_gen4_dual_msxu_units() {
        // Issue #301: ThinkPad X13 Yoga Gen 4 (Bison 5986:118c)
        // IR interface has two MSXU units:
        //   unit 8:  bmControls = [0x06] -> selectors 0x02, 0x03 (no 0x06)
        //   unit 14: bmControls = [0x26] -> selectors 0x02, 0x03, 0x06
        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            vc_header_desc(0x0110, 3),
            xu_desc(8, MS_CAMERA_CONTROL_XU_GUID, 3, &[1], &[0x06], 0),
            xu_desc(14, MS_CAMERA_CONTROL_XU_GUID, 4, &[8], &[0x26], 0),
        ]);

        let units = parse_extension_units(&stream, Some(2));
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].unit_id, 8);
        assert_eq!(units[0].selectors(), vec![0x02, 0x03]);
        assert_eq!(units[1].unit_id, 14);
        assert_eq!(units[1].selectors(), vec![0x02, 0x03, 0x06]);

        let candidates = msxu_candidates_from_descriptors(&stream, Some(2));
        assert_eq!(
            candidates[0],
            ControlCandidate {
                unit: 14,
                selector: 0x06
            }
        );
        assert_eq!(
            msxu_ir_candidates_from_descriptors(&stream, Some(2)),
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06
            }]
        );
    }

    #[test]
    fn test_ideapad_pro_5_uvc15_with_vendor_xu() {
        // Issue #301: Lenovo IdeaPad Pro 5 16IPH11 (SunplusIT/Bison 5986:2183, UVC 1.50)
        // Vendor XU {63610682-5070-49ab-b8cc-b3855e8d221d} (unit 4) must be ignored.
        // MSXU unit 7: bmControls = [0x26, 0x01] -> selectors 0x02, 0x03, 0x06, 0x09.
        let vendor_guid: [u8; 16] = [
            0x82, 0x06, 0x61, 0x63, 0x70, 0x50, 0xab, 0x49, 0xb8, 0xcc, 0xb3, 0x85, 0x5e, 0x8d,
            0x22, 0x1d,
        ];
        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            vc_header_desc(0x0150, 3),
            xu_desc(4, vendor_guid, 1, &[1], &[0x00, 0x02], 0),
            xu_desc(7, MS_CAMERA_CONTROL_XU_GUID, 4, &[4], &[0x26, 0x01], 0),
        ]);

        let units = parse_extension_units(&stream, Some(2));
        assert_eq!(units.len(), 2);
        assert!(!units[0].is_msxu());
        assert!(units[1].is_msxu());
        assert_eq!(units[1].uvc_version, Some(0x0150));
        assert_eq!(units[1].selectors(), vec![0x02, 0x03, 0x06, 0x09]);

        let candidates = msxu_candidates_from_descriptors(&stream, Some(2));
        assert_eq!(
            candidates,
            vec![
                ControlCandidate {
                    unit: 7,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 7,
                    selector: 0x02
                },
                ControlCandidate {
                    unit: 7,
                    selector: 0x03
                },
                ControlCandidate {
                    unit: 7,
                    selector: 0x09
                },
            ]
        );
    }

    #[test]
    fn test_real_shinetech_3277_0055_descriptors() {
        // Captured from a real Shinetech USB2.0 FHD UVC WebCam (3277:0055).
        // RGB interface 0 (UVC 1.10): units 4 and 7 (neither is MSXU).
        // IR interface 2 (UVC 1.50): units 11, 10 (vendor), and 14 (MSXU, selectors 0x06 and 0x09).
        let stream = concat(&[
            iface_desc(0, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            vec![
                0x0d, 0x24, 0x01, 0x10, 0x01, 0x6e, 0x00, 0xc0, 0xe1, 0xe4, 0x00, 0x01, 0x01,
            ],
            vec![
                0x1d, 0x24, 0x06, 0x04, 0x8c, 0xa7, 0x29, 0x12, 0xb4, 0x47, 0x94, 0x40, 0xb0, 0xce,
                0xdb, 0x07, 0x38, 0x6f, 0xb9, 0x38, 0x02, 0x01, 0x02, 0x04, 0x00, 0x06, 0x00, 0x00,
                0x00,
            ],
            vec![
                0x1d, 0x24, 0x06, 0x07, 0x5a, 0x10, 0xb8, 0x26, 0x13, 0x07, 0x70, 0x48, 0x97, 0x9d,
                0xda, 0x79, 0x44, 0x4b, 0xb6, 0x8e, 0x01, 0x01, 0x04, 0x04, 0x00, 0x10, 0x00, 0x00,
                0x07,
            ],
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            vec![
                0x0d, 0x24, 0x01, 0x50, 0x01, 0x7f, 0x00, 0xc0, 0xe1, 0xe4, 0x00, 0x01, 0x03,
            ],
            vec![
                0x1d, 0x24, 0x06, 0x0b, 0x73, 0xda, 0xb5, 0x45, 0xc1, 0x23, 0x3d, 0x4a, 0xa3, 0x68,
                0x61, 0x0f, 0x07, 0x8c, 0x43, 0x97, 0x00, 0x01, 0x09, 0x04, 0x00, 0x00, 0x00, 0x00,
                0x00,
            ],
            vec![
                0x1d, 0x24, 0x06, 0x0a, 0x8c, 0xa7, 0x29, 0x12, 0xb4, 0x47, 0x94, 0x40, 0xb0, 0xce,
                0xdb, 0x07, 0x38, 0x6f, 0xb9, 0x38, 0x02, 0x01, 0x0b, 0x04, 0x00, 0x06, 0x00, 0x00,
                0x00,
            ],
            vec![
                0x1d, 0x24, 0x06, 0x0e, 0xdc, 0x95, 0x3f, 0x0f, 0x32, 0x26, 0x4e, 0x4c, 0x92, 0xc9,
                0xa0, 0x47, 0x82, 0xf4, 0x3b, 0xc8, 0x02, 0x01, 0x0a, 0x04, 0x20, 0x01, 0x00, 0x00,
                0x09,
            ],
        ]);

        assert!(msxu_candidates_from_descriptors(&stream, Some(0)).is_empty());

        let ir_units = parse_extension_units(&stream, Some(2));
        assert_eq!(ir_units.len(), 3);
        assert_eq!(ir_units[2].uvc_version, Some(0x0150));
        assert_eq!(ir_units[2].unit_id, 14);
        assert!(ir_units[2].is_msxu());
        assert_eq!(ir_units[2].selectors(), vec![0x06, 0x09]);

        assert_eq!(
            msxu_candidates_from_descriptors(&stream, Some(2)),
            vec![
                ControlCandidate {
                    unit: 14,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 14,
                    selector: 0x09
                },
            ]
        );
    }

    #[test]
    fn test_nr_in_pins_and_control_size_variations() {
        // bNrInPins = 0, bControlSize = 0
        let zero_pins = xu_desc(3, MS_CAMERA_CONTROL_XU_GUID, 0, &[], &[], 0);
        // bNrInPins = 3, bControlSize = 2
        let three_pins = xu_desc(
            5,
            MS_CAMERA_CONTROL_XU_GUID,
            1,
            &[1, 2, 3],
            &[0x20, 0x00],
            0,
        );
        let stream = concat(&[
            iface_desc(0, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            zero_pins,
            three_pins,
        ]);

        let units = parse_extension_units(&stream, None);
        assert_eq!(units.len(), 2);
        assert!(units[0].selectors().is_empty());
        assert_eq!(units[1].unit_id, 5);
        assert_eq!(units[1].selectors(), vec![0x06]);
    }

    #[test]
    fn test_selector_bounds_and_no_wraparound() {
        let mut bitmap = vec![0u8; 32];
        bitmap[0] = 0x80; // bit 7 -> selector 8
        bitmap[1] = 0x01; // bit 8 -> selector 9
        bitmap[31] = 0xc0; // bit 254 -> selector 255, bit 255 -> 256 (skipped)
        let xu = ExtensionUnitDescriptor {
            interface_number: Some(0),
            uvc_version: Some(0x0150),
            unit_id: 7,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 4,
            controls_bitmap: bitmap,
        };

        assert!(!xu.supports_selector(0));
        assert!(xu.supports_selector(8));
        assert!(xu.supports_selector(9));
        assert!(xu.supports_selector(255));
        assert_eq!(xu.selectors(), vec![8, 9, 255]);
    }

    #[test]
    fn test_malformed_and_truncated_descriptors_do_not_panic() {
        // Empty input.
        assert!(parse_extension_units(&[], None).is_empty());

        // Zero bLength (must terminate instead of looping forever).
        assert!(parse_extension_units(&[0, 0, 0], None).is_empty());

        // bLength = 1 (invalid).
        assert!(parse_extension_units(&[1, 0x24], None).is_empty());

        // bLength exceeds buffer length.
        assert!(parse_extension_units(&[30, 0x24, 0x06, 0x07], None).is_empty());

        // Valid interface, followed by XU missing iExtension byte.
        let mut truncated_xu = xu_desc(7, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0);
        truncated_xu.pop();
        let new_len = truncated_xu.len() as u8;
        truncated_xu[0] = new_len;
        let stream = concat(&[
            iface_desc(0, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            truncated_xu,
        ]);
        assert!(parse_extension_units(&stream, None).is_empty());

        // bNrInPins points past end of descriptor.
        let mut bad_pins = vec![24, 0x24, 0x06, 7];
        bad_pins.extend_from_slice(&MS_CAMERA_CONTROL_XU_GUID);
        bad_pins.push(1);
        bad_pins.push(200); // huge bNrInPins
        bad_pins.push(1);
        bad_pins.push(0x20);
        let stream2 = concat(&[
            iface_desc(0, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            bad_pins,
        ]);
        assert!(parse_extension_units(&stream2, None).is_empty());

        // Non-VideoControl (VideoStreaming) interface must be ignored.
        let vs_stream = concat(&[
            iface_desc(1, 0, USB_CLASS_VIDEO, 2, 0),
            xu_desc(7, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
        ]);
        assert!(parse_extension_units(&vs_stream, None).is_empty());
    }

    #[test]
    fn test_video_node_name_validation() {
        assert!(is_valid_video_node_name("video0"));
        assert!(is_valid_video_node_name("video12"));
        assert!(!is_valid_video_node_name("video"));
        assert!(!is_valid_video_node_name("video2/.."));
        assert!(!is_valid_video_node_name("../video2"));
        assert!(!is_valid_video_node_name("foo2"));
    }

    #[test]
    fn test_read_msxu_candidates_from_sysfs_hex_interface() {
        let root = PathBuf::from("target/tmp/descriptor_test/hex_iface");
        let _ = std::fs::remove_dir_all(&root);
        let sysfs = root.join("sys/class/video4linux");
        let dev = root.join("dev");
        let usb = root.join("sys/devices/usb3/3-9");
        let iface_dir = usb.join("3-9:1.10");
        let node_dir = sysfs.join("video2");

        std::fs::create_dir_all(&iface_dir).unwrap();
        std::fs::create_dir_all(&node_dir).unwrap();
        std::fs::create_dir_all(&dev).unwrap();

        // bInterfaceNumber 0x0a = decimal 10.
        std::fs::write(iface_dir.join("bInterfaceNumber"), "0a\n").unwrap();
        let desc = concat(&[
            iface_desc(0x00, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            xu_desc(99, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
            iface_desc(0x0a, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            xu_desc(14, MS_CAMERA_CONTROL_XU_GUID, 2, &[1], &[0x20, 0x01], 0),
        ]);
        std::fs::write(usb.join("descriptors"), desc).unwrap();
        symlink(
            std::fs::canonicalize(&iface_dir).unwrap(),
            node_dir.join("device"),
        )
        .unwrap();
        std::fs::write(dev.join("video2"), "").unwrap();

        let candidates = read_msxu_candidates_from_sysfs(&sysfs, &dev.join("video2"));
        assert_eq!(
            candidates,
            vec![
                ControlCandidate {
                    unit: 14,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 14,
                    selector: 0x09
                },
            ]
        );

        // Missing descriptors file falls back gracefully to empty.
        std::fs::remove_file(usb.join("descriptors")).unwrap();
        assert!(read_msxu_candidates_from_sysfs(&sysfs, &dev.join("video2")).is_empty());

        // Non-video device node falls back gracefully to empty.
        std::fs::write(dev.join("not_a_video"), "").unwrap();
        assert!(read_msxu_candidates_from_sysfs(&sysfs, &dev.join("not_a_video")).is_empty());
    }

    #[test]
    fn test_zero_unit_id_rejected() {
        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            xu_desc(0, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
            xu_desc(7, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
        ]);

        let units = parse_extension_units(&stream, Some(2));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].unit_id, 7);
        assert_eq!(
            msxu_ir_candidates_from_descriptors(&stream, Some(2)),
            vec![ControlCandidate {
                unit: 7,
                selector: MSXU_SELECTOR_IR_TORCH_MODE
            }]
        );
    }

    #[test]
    fn test_control_size_over_32_and_trailing_padding() {
        // bControlSize = 40 (> 32 bytes): bits beyond byte 31 must be ignored without overflow.
        let mut bitmap = vec![0u8; 40];
        bitmap[0] = 0x20; // selector 0x06
        bitmap[31] = 0xc0; // selector 255 + bit 255 (256, skipped)
        bitmap[32] = 0xff; // bits 256..263 (skipped)
        bitmap[39] = 0xff; // bits 312..319 (skipped)

        let mut padded_xu = xu_desc(11, MS_CAMERA_CONTROL_XU_GUID, 2, &[1], &bitmap, 0);
        // Append extra trailing padding bytes and update bLength accordingly.
        padded_xu.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
        let new_len = u8::try_from(padded_xu.len()).unwrap();
        padded_xu[0] = new_len;

        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            padded_xu,
        ]);

        let units = parse_extension_units(&stream, Some(2));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].unit_id, 11);
        assert_eq!(units[0].selectors(), vec![0x06, 255]);
        assert!(units[0].supports_selector(0x06));
        assert!(units[0].supports_selector(255));
    }

    #[test]
    fn test_duplicate_units_and_multi_msxu_priority_order() {
        // Two MSXU units both supporting selector 0x06, plus a duplicated descriptor for unit 9.
        // Expected priority: all 0x06 selectors first in discovery order (9, then 14),
        // followed by remaining selectors deduplicated.
        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            xu_desc(9, MS_CAMERA_CONTROL_XU_GUID, 2, &[1], &[0x22], 0), // 0x02, 0x06
            xu_desc(14, MS_CAMERA_CONTROL_XU_GUID, 2, &[9], &[0x24], 0), // 0x03, 0x06
            xu_desc(9, MS_CAMERA_CONTROL_XU_GUID, 2, &[1], &[0x22], 0), // duplicate
        ]);

        assert_eq!(
            msxu_ir_candidates_from_descriptors(&stream, Some(2)),
            vec![
                ControlCandidate {
                    unit: 9,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 14,
                    selector: 0x06
                },
            ]
        );
        assert_eq!(
            msxu_candidates_from_descriptors(&stream, Some(2)),
            vec![
                ControlCandidate {
                    unit: 9,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 14,
                    selector: 0x06
                },
                ControlCandidate {
                    unit: 9,
                    selector: 0x02
                },
                ControlCandidate {
                    unit: 14,
                    selector: 0x03
                },
            ]
        );
    }

    #[test]
    fn test_multi_configuration_resets_interface_context() {
        let config_desc = vec![9, USB_DESCRIPTOR_TYPE_CONFIGURATION, 0, 0, 1, 2, 0, 0, 0];
        let stream = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 0),
            xu_desc(7, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
            // New configuration resets active interface context; stray XU before next interface is ignored.
            config_desc,
            xu_desc(99, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
        ]);

        assert_eq!(
            msxu_ir_candidates_from_descriptors(&stream, Some(2)),
            vec![ControlCandidate {
                unit: 7,
                selector: 0x06
            }]
        );
    }

    #[test]
    fn test_read_msxu_candidates_via_v4l_by_id_symlink_and_video10() {
        let root = PathBuf::from("target/tmp/descriptor_test/symlink_video10");
        let _ = std::fs::remove_dir_all(&root);
        let sysfs = root.join("sys/class/video4linux");
        let dev = root.join("dev");
        let by_id = dev.join("v4l/by-id");
        let usb = root.join("sys/devices/usb3/3-4");
        let iface_dir = usb.join("3-4:1.10");
        let node_dir = sysfs.join("video10");

        std::fs::create_dir_all(&iface_dir).unwrap();
        std::fs::create_dir_all(&node_dir).unwrap();
        std::fs::create_dir_all(&by_id).unwrap();

        // Uppercase hex bInterfaceNumber ("0A" = 10) and multi-digit video10.
        std::fs::write(iface_dir.join("bInterfaceNumber"), "0A\n").unwrap();
        let desc = concat(&[
            iface_desc(0x0a, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            xu_desc(14, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
        ]);
        std::fs::write(usb.join("descriptors"), desc).unwrap();
        symlink(
            std::fs::canonicalize(&iface_dir).unwrap(),
            node_dir.join("device"),
        )
        .unwrap();
        std::fs::write(dev.join("video10"), "").unwrap();

        // Relative symlink mimicking /dev/v4l/by-id/usb-... -> ../../video10.
        let link = by_id.join("usb-Test_IR_WebCam-video-index0");
        symlink("../../video10", &link).unwrap();

        let candidates = read_msxu_candidates_from_sysfs(&sysfs, &link);
        assert_eq!(
            candidates,
            vec![ControlCandidate {
                unit: 14,
                selector: MSXU_SELECTOR_IR_TORCH_MODE
            }]
        );
    }

    #[test]
    fn test_oversized_sysfs_descriptors_bounded_and_non_usb_device() {
        let root = PathBuf::from("target/tmp/descriptor_test/oversized_and_non_usb");
        let _ = std::fs::remove_dir_all(&root);
        let sysfs = root.join("sys/class/video4linux");
        let dev = root.join("dev");
        let usb = root.join("sys/devices/usb3/3-5");
        let iface_dir = usb.join("3-5:1.2");
        let node_dir = sysfs.join("video11");

        std::fs::create_dir_all(&iface_dir).unwrap();
        std::fs::create_dir_all(&node_dir).unwrap();
        std::fs::create_dir_all(&dev).unwrap();

        std::fs::write(iface_dir.join("bInterfaceNumber"), "02\n").unwrap();
        let mut oversized = concat(&[
            iface_desc(0x02, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            xu_desc(8, MS_CAMERA_CONTROL_XU_GUID, 1, &[1], &[0x20], 0),
        ]);
        // Pad past MAX_DESCRIPTORS_LEN (128 KiB) with harmless 2-byte descriptors.
        while oversized.len() <= (MAX_DESCRIPTORS_LEN as usize) + 4096 {
            oversized.extend_from_slice(&[2, 0xff]);
        }
        std::fs::write(usb.join("descriptors"), oversized).unwrap();
        symlink(
            std::fs::canonicalize(&iface_dir).unwrap(),
            node_dir.join("device"),
        )
        .unwrap();
        std::fs::write(dev.join("video11"), "").unwrap();

        let candidates = read_msxu_candidates_from_sysfs(&sysfs, &dev.join("video11"));
        assert_eq!(
            candidates,
            vec![ControlCandidate {
                unit: 8,
                selector: MSXU_SELECTOR_IR_TORCH_MODE
            }]
        );

        // Non-USB V4L device (e.g. v4l2loopback or platform sensor without bInterfaceNumber).
        let platform_dir = root.join("sys/devices/virtual/v4l2loopback");
        let node12 = sysfs.join("video12");
        std::fs::create_dir_all(&platform_dir).unwrap();
        std::fs::create_dir_all(&node12).unwrap();
        symlink(
            std::fs::canonicalize(&platform_dir).unwrap(),
            node12.join("device"),
        )
        .unwrap();
        std::fs::write(dev.join("video12"), "").unwrap();
        assert!(read_msxu_candidates_from_sysfs(&sysfs, &dev.join("video12")).is_empty());
    }

    #[test]
    fn test_parser_fuzz_random_and_mutated_inputs_never_panic() {
        use rand::{Rng, SeedableRng};
        use rand_chacha::ChaCha8Rng;

        let mut rng = ChaCha8Rng::seed_from_u64(0x5eed_0301);
        let base_valid = concat(&[
            iface_desc(2, 0, USB_CLASS_VIDEO, USB_SUBCLASS_VIDEO_CONTROL, 1),
            vc_header_desc(0x0150, 3),
            xu_desc(14, MS_CAMERA_CONTROL_XU_GUID, 2, &[1], &[0x20, 0x01], 0),
        ]);

        for case in 0..1000usize {
            let buf: Vec<u8> = if case % 2 == 0 {
                // Fully random descriptor buffer.
                let len = rng.random_range(0..=300);
                (0..len).map(|_| rng.random()).collect()
            } else {
                // Randomly mutated / truncated valid descriptor stream.
                let mut mutated = base_valid.clone();
                let mutations = rng.random_range(1..=12);
                for _ in 0..mutations {
                    if !mutated.is_empty() {
                        let idx = rng.random_range(0..mutated.len());
                        mutated[idx] = rng.random();
                    }
                }
                let cut = rng.random_range(0..=mutated.len());
                mutated.truncate(cut);
                mutated
            };

            let target = if case % 3 == 0 { None } else { Some(2) };
            let units = parse_extension_units(&buf, target);
            for xu in &units {
                assert_ne!(xu.unit_id, 0);
                let _ = xu.selectors();
                let _ = xu.supports_selector(0);
                let _ = xu.supports_selector(MSXU_SELECTOR_IR_TORCH_MODE);
                let _ = xu.supports_selector(u8::MAX);
            }

            let all_candidates = msxu_candidates_from_descriptors(&buf, target);
            let ir_candidates = msxu_ir_candidates_from_descriptors(&buf, target);
            for (i, c) in all_candidates.iter().enumerate() {
                assert_ne!(c.unit, 0);
                assert_ne!(c.selector, 0);
                assert!(!all_candidates[i + 1..].contains(c));
            }
            for c in &ir_candidates {
                assert_eq!(c.selector, MSXU_SELECTOR_IR_TORCH_MODE);
            }
        }
    }

    #[test]
    fn test_read_local_video2_descriptor_if_present() {
        let dev = Path::new("/dev/video2");
        if !dev.exists() {
            return;
        }
        // Strictly read-only sysfs lookup; never opens /dev/video2 or sends ioctls.
        let candidates = read_msxu_ir_candidates_for_device(dev);
        assert!(
            candidates
                .iter()
                .all(|c| c.selector == MSXU_SELECTOR_IR_TORCH_MODE && c.unit != 0)
        );
    }
}
