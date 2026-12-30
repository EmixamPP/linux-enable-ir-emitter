use crate::configuration::Configuration;
use crate::video::uvc::descriptor::ControlCandidate;
use crate::video::uvc::{Device, XuControl};

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use futures::FutureExt;
use tokio::sync::mpsc::{Receiver, Sender};

trait ControlDevice {
    fn msxu_ir_candidates(&self) -> Vec<ControlCandidate>;
    fn find_controls(&self, candidates: &[ControlCandidate]) -> Vec<XuControl>;
    fn controls_excluding(&self, excluded: &[(u8, u8)]) -> Vec<XuControl>;
    fn apply_control(&self, ctrl: &mut XuControl) -> std::io::Result<()>;
}

impl ControlDevice for Device {
    fn msxu_ir_candidates(&self) -> Vec<ControlCandidate> {
        Device::msxu_ir_candidates(self)
    }

    fn find_controls(&self, candidates: &[ControlCandidate]) -> Vec<XuControl> {
        Device::find_controls(self, candidates)
    }

    fn controls_excluding(&self, excluded: &[(u8, u8)]) -> Vec<XuControl> {
        Device::controls_excluding(self, excluded)
    }

    fn apply_control(&self, ctrl: &mut XuControl) -> std::io::Result<()> {
        Device::apply_control(self, ctrl)
    }
}

/// Requests sent from the [`Enabler`].
#[derive(Debug)]
pub enum Message {
    /// Asks if the IR emitter is working. Expects a response of type [`IsIrWorking`].
    IsIrWorking,
    /// Contains all the controls available on the device. Does not expect a response.
    Controls(Vec<XuControl>),
    /// Only contains the updated value for [`XuControl::cur`],
    /// and the [`XuControl::unit`] [`XuControl::selector`] for identification. Does not expect a response.
    UpdateControl(XuControl),
    /// The IR emitter is already working. Does not expect a response.
    AlreadyWorking,
    /// The configuration ended and was successful. Does not expect a response.
    Success,
    /// The configuration ended and failed. Does not expect a response.
    Failure,
    /// The configuration stopped because of an error. Does not expect a response.
    Error(String),
}

/// Responses to a [`Message::IsIrWorking`] from the [`Enabler`].
#[derive(Debug, PartialEq, Eq)]
pub enum IsIrWorking {
    Yes,
    No,
    /// Must be sent in case the configuration process should be aborted.
    Abort,
}

/// Device configuration for the [`Enabler`].
#[derive(Debug)]
pub struct Config {
    /// Path to the UVC device.
    pub device: PathBuf,
    /// Number of IR emitters on the device.
    pub emitters: usize,
    /// Maximum number of negative answers before incrementing the next byte of a control.
    /// If None, defaults to 256 which is the maximum possible.
    pub neg_answer_limit: Option<u16>,
    /// Increment step for each byte of a control when trying to find the right value.
    pub inc_step: u8,
}

/// Tool that tries to find the right configuration for enabling the IR emitter(s).
/// It is designed to support asynchronous communication.
pub struct Enabler {
    device: Box<dyn ControlDevice + Send>,
    neg_answer_limit: u16,
    emitters: usize,
    configuration: Configuration,
    inc_step: u8,
    request_tx: Sender<Message>,
    response_rx: Receiver<IsIrWorking>,
    abort: bool,
}

impl Enabler {
    /// Creates a new enabler.
    pub fn new(
        config: Config,
        request_tx: Sender<Message>,
        response_rx: Receiver<IsIrWorking>,
    ) -> Result<Self> {
        if config.emitters == 0 {
            bail!("the number of emitters must be at least 1");
        }
        if config.inc_step == 0 {
            bail!("the increment step must be at least 1");
        }
        Ok(Self {
            configuration: Configuration::new(&config.device),
            device: Box::new(Device::open(config.device)?),
            neg_answer_limit: config.neg_answer_limit.unwrap_or(256),
            emitters: config.emitters,
            request_tx,
            response_rx,
            abort: false,
            inc_step: config.inc_step,
        })
    }

    /// Filters controls to those that are writable and not blacklisted.
    fn filter_controls(&self, controls: Vec<XuControl>) -> Vec<XuControl> {
        controls
            .into_iter()
            .filter(|c| {
                if !c.writable() {
                    log::info!("Ignoring read-only control: {c}");
                    false
                } else if self.configuration.is_blacklisted(c) {
                    log::info!("Ignoring blacklisted control: {c}");
                    false
                } else {
                    true
                }
            })
            .collect()
    }

    /// Probes prioritized MSXU descriptor candidates first without issuing an exhaustive scan.
    ///
    /// Returns `(controls_to_try, excluded_pairs)` where `excluded_pairs` contains every MSXU
    /// `(unit, selector)` candidate seen (including blacklisted, read-only, unqueryable, and
    /// probed candidates) so the exhaustive fallback never probes or re-probes them.
    fn msxu_controls(&self) -> (Vec<XuControl>, Vec<(u8, u8)>) {
        let all_candidates = self.device.msxu_ir_candidates();
        let excluded: Vec<(u8, u8)> = all_candidates
            .iter()
            .map(|c| (c.unit, c.selector))
            .collect();
        let candidates: Vec<ControlCandidate> = all_candidates
            .into_iter()
            .filter(|c| {
                if self
                    .configuration
                    .is_unit_selector_blacklisted(c.unit, c.selector)
                {
                    log::info!(
                        "Ignoring blacklisted MSXU candidate: unit={} selector={}",
                        c.unit,
                        c.selector
                    );
                    false
                } else {
                    true
                }
            })
            .collect();
        if candidates.is_empty() {
            return (Vec::new(), excluded);
        }
        log::info!(
            "Prioritizing {} MSXU descriptor candidate(s) before exhaustive search.",
            candidates.len()
        );
        let controls = self.filter_controls(self.device.find_controls(&candidates));
        (controls, excluded)
    }

    /// Gets all writable, non-blacklisted controls from the device, excluding already-tried pairs.
    fn controls_excluding(&self, excluded: &[(u8, u8)]) -> Vec<XuControl> {
        self.filter_controls(self.device.controls_excluding(excluded))
    }

    /// Tries each control in `controls`.
    ///
    /// Returns `Ok(true)` if the search has finished (all required emitters were enabled
    /// or the user aborted), `Ok(false)` if none of the remaining controls satisfied all
    /// `self.emitters`, or `Err(_)` on a reset failure or communication channel error.
    async fn run_controls(&mut self, controls: &mut [XuControl]) -> Result<bool> {
        for ctrl in controls {
            match self.try_control(ctrl).await {
                Ok(true) => {
                    log::info!("The control enables the IR emitter.");
                    self.configuration.add_to_savelist(ctrl);
                    self.emitters -= 1;
                    if self.emitters == 0 {
                        self.send(Message::Success).await?;
                        return Ok(true);
                    }
                }
                failed => {
                    log::info!("Resetting control to initial value.");
                    ctrl.reset();
                    if let Err(err) = self.device.apply_control(ctrl) {
                        self.configuration.add_to_blacklist(ctrl);
                        log::warn!("The control has been added to the blacklist.");
                        self.send(Message::Failure).await?;
                        return Err(err).context("impossible to reset the control");
                    }
                    self.send_ctrl(ctrl).await?;

                    if self.abort {
                        log::info!("Configuration aborted by user.");
                        self.send_now_or_never(Message::Failure).await;
                        return Ok(true);
                    }

                    if let Err(err) = failed {
                        // If the try_control failure was not related to the device, return the error
                        if err.downcast_ref::<std::io::Error>().is_none() {
                            self.send(Message::Failure).await?;
                            return Err(err);
                        }
                    }
                }
            };
        }
        Ok(false)
    }

    /// Tries to find a configuration for the controls that enables the IR emitter(s).
    ///
    /// Prioritizes documented MSXU descriptor candidates (selector `0x06`) first,
    /// and seamlessly falls back to the exhaustive `(unit, selector)` search if no
    /// MSXU candidate is available or none enable the emitter.
    ///
    /// # Panics
    /// Must be called within a multi-threaded tokio runtime.
    pub async fn configure(&mut self) -> Result<()> {
        // check if not already working
        self.ask_isworking().await?;
        if self.recv_isworking().await? {
            self.send(Message::AlreadyWorking).await?;
            bail!("the IR emitter is already working");
        }

        // Fast path: try MSXU candidates from the USB descriptor before scanning 0..255 x 0..255.
        let (mut msxu_controls, tried) = tokio::task::block_in_place(|| self.msxu_controls());
        if !msxu_controls.is_empty() {
            self.send(Message::Controls(msxu_controls.clone())).await?;
            if self.run_controls(&mut msxu_controls).await? {
                return Ok(());
            }
            log::info!(
                "MSXU descriptor candidate(s) did not enable the IR emitter; falling back to exhaustive UVC control search."
            );
        }

        // listing the controls is slow and blocking, do not block the other tasks of the runtime meanwhile
        let mut controls = tokio::task::block_in_place(|| self.controls_excluding(&tried));
        self.send(Message::Controls(controls.clone())).await?;
        if self.run_controls(&mut controls).await? {
            return Ok(());
        }

        self.send(Message::Failure).await?;
        bail!("failed to find the controls that enables the ir emitter(s)");
    }

    async fn send(&mut self, msg: Message) -> Result<()> {
        self.request_tx
            .send(msg)
            .await
            .context("channel closed while sending message")
    }

    async fn send_now_or_never(&mut self, msg: Message) {
        let _ = self.request_tx.send(msg).now_or_never();
    }

    async fn recv_isworking(&mut self) -> Result<bool> {
        match self
            .response_rx
            .recv()
            .await
            .context("channel closed while waiting for response")?
        {
            IsIrWorking::Yes => Ok(true),
            IsIrWorking::No => Ok(false),
            IsIrWorking::Abort => {
                self.abort = true;
                bail!("configuration aborted");
            }
        }
    }

    async fn send_ctrl(&mut self, ctrl: &XuControl) -> Result<()> {
        self.send(Message::UpdateControl(ctrl.essential_clone()))
            .await
    }

    async fn ask_isworking(&mut self) -> Result<()> {
        self.send(Message::IsIrWorking).await
    }

    /// Tries to find if `ctrl` can enable the IR emitter when modified.
    ///
    /// True if the control can enable the IR emitter otherwise false.
    /// In case an error is returned, if the kind is std::io::Error, then
    /// it means that the control may have temporarily broke the device.
    ///
    /// # Errors
    /// Returns either an std::io::Error if the device failed to apply a control,
    /// or an anyhow::Error if a communication channel was closed.
    async fn try_control(&mut self, ctrl: &mut XuControl) -> Result<bool> {
        let mut neg_answer = 0;
        let mut cur_byte = 0; // the current control byte that is being incremented

        while self.increment(ctrl, &mut cur_byte, &mut neg_answer) {
            self.send_ctrl(ctrl).await?;
            self.device.apply_control(ctrl)?;
            self.ask_isworking().await?;

            log::debug!("IR enabler waiting for response...");
            match self.recv_isworking().await? {
                true => return Ok(true),
                false => neg_answer += 1,
            }
        }
        Ok(false)
    }

    /// Increments the control value by 1 in an big endian representation.
    ///
    /// `cur_byte` is the current control byte that is being incremented.
    /// It is used to keep track of which byte to increment when incrementing in loop the `ctrl`.
    /// Can be seen as the "state" of the increment operation.
    ///
    /// If the number of `neg_answer` is above `self.neg_answer_limit`,
    /// or if the current byte is at its maximum value (if defined) or 255,
    /// reset the current byte and increment the next byte.
    ///
    /// In case of increment success, returns true.
    /// Returns false, when all the bytes has been incremented.
    pub fn increment(
        &self,
        ctrl: &mut XuControl,
        cur_byte: &mut usize,
        neg_answer: &mut u16,
    ) -> bool {
        // check if all bytes have been incremented
        if *cur_byte >= ctrl.cur().len() {
            return false;
        }

        // check if neg answer is above the limit
        // or the maximum value for the byte has been reached
        if *neg_answer > self.neg_answer_limit
            || ctrl.cur_mut()[*cur_byte] == {
                ctrl.max()
                    .and_then(|v| v.get(*cur_byte).copied())
                    .unwrap_or(255)
            }
        {
            // reset
            ctrl.cur_mut()[*cur_byte] = ctrl.init()[*cur_byte];
            *neg_answer = 0;
            // increment next byte
            *cur_byte += 1;
            return self.increment(ctrl, cur_byte, neg_answer);
        }

        // increment current byte
        ctrl.cur_mut()[*cur_byte] += self.inc_step;
        true
    }
}

impl Drop for Enabler {
    fn drop(&mut self) {
        if let Err(err) = self.configuration.save() {
            log::error!("Error while saving configuration: {err:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::_CONFIG;
    use serial_test::serial;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct MockState {
        exhaustive_called: bool,
        exhaustive_excluded: Vec<(u8, u8)>,
        applied: Vec<(u8, u8, Vec<u8>)>,
        probed_candidates: Vec<ControlCandidate>,
    }

    struct MockDevice {
        msxu_candidates: Vec<ControlCandidate>,
        controls: Vec<XuControl>,
        fail_apply_value: Option<(u8, u8, Vec<u8>)>,
        state: Arc<Mutex<MockState>>,
    }

    impl MockDevice {
        fn new(
            msxu_candidates: Vec<ControlCandidate>,
            controls: Vec<XuControl>,
            state: Arc<Mutex<MockState>>,
        ) -> Self {
            Self {
                msxu_candidates,
                controls,
                fail_apply_value: None,
                state,
            }
        }
    }

    impl ControlDevice for MockDevice {
        fn msxu_ir_candidates(&self) -> Vec<ControlCandidate> {
            self.msxu_candidates.clone()
        }

        fn find_controls(&self, candidates: &[ControlCandidate]) -> Vec<XuControl> {
            self.state
                .lock()
                .unwrap()
                .probed_candidates
                .extend_from_slice(candidates);
            candidates
                .iter()
                .filter_map(|cand| {
                    self.controls
                        .iter()
                        .find(|c| c.unit() == cand.unit && c.selector() == cand.selector)
                        .cloned()
                })
                .collect()
        }

        fn controls_excluding(&self, excluded: &[(u8, u8)]) -> Vec<XuControl> {
            let mut state = self.state.lock().unwrap();
            state.exhaustive_called = true;
            state.exhaustive_excluded = excluded.to_vec();
            self.controls
                .iter()
                .filter(|c| !excluded.contains(&(c.unit(), c.selector())))
                .cloned()
                .collect()
        }

        fn apply_control(&self, ctrl: &mut XuControl) -> std::io::Result<()> {
            self.state.lock().unwrap().applied.push((
                ctrl.unit(),
                ctrl.selector(),
                ctrl.cur().to_vec(),
            ));
            if let Some((u, s, ref val)) = self.fail_apply_value
                && ctrl.unit() == u
                && ctrl.selector() == s
                && ctrl.cur() == val.as_slice()
            {
                return Err(std::io::Error::other("simulated reset failure"));
            }
            Ok(())
        }
    }

    fn make_ctrl(unit: u8, selector: u8, cur: Vec<u8>, max: Vec<u8>, writable: bool) -> XuControl {
        XuControl::new(unit, selector, cur, Some(max), None, None, None, writable).unwrap()
    }

    fn make_enabler(
        device_name: &str,
        mock: MockDevice,
        neg_answer_limit: u16,
    ) -> (Enabler, Receiver<Message>, Sender<IsIrWorking>) {
        let _ = std::fs::remove_file(_CONFIG);
        let (req_tx, req_rx) = mpsc::channel(32);
        let (resp_tx, resp_rx) = mpsc::channel(32);
        let enabler = Enabler {
            device: Box::new(mock),
            neg_answer_limit,
            emitters: 1,
            configuration: Configuration::new(device_name),
            inc_step: 1,
            request_tx: req_tx,
            response_rx: resp_rx,
            abort: false,
        };
        (enabler, req_rx, resp_tx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_msxu_candidate_tried_first_and_skips_exhaustive_search() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(4, 10, vec![0], vec![2], true),
                make_ctrl(14, 0x06, vec![0], vec![2], true),
            ],
            Arc::clone(&state),
        );
        let (mut enabler, mut req_rx, resp_tx) = make_enabler("/dev/video_msxu_success", mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        // Initial check: emitter is not already working.
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();

        // First Controls message contains only the MSXU candidate.
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (14, 0x06));
            }
            other => panic!("expected Controls message, got {other:?}"),
        }

        // First probe lights the emitter.
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(
            !state.exhaustive_called,
            "exhaustive scan must be skipped when MSXU succeeds"
        );
        assert_eq!(state.applied, vec![(14, 0x06, vec![1])]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_msxu_failure_falls_back_to_exhaustive_without_retrying() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 7,
                selector: 0x06,
            }],
            vec![
                make_ctrl(7, 0x06, vec![0], vec![1], true),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        let (mut enabler, mut req_rx, resp_tx) = make_enabler("/dev/video_msxu_fallback", mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        // Initial check: emitter is dark.
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();

        // Fast path: MSXU unit 7 selector 0x06 fails.
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (7, 0x06));
            }
            other => panic!("expected MSXU Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        // Reset update for failed MSXU control.
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));

        // Fallback path: exhaustive search excludes already-tried (7, 0x06).
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (4, 2));
            }
            other => panic!("expected fallback Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(state.exhaustive_called);
        assert_eq!(state.exhaustive_excluded, vec![(7, 0x06)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_no_msxu_descriptor_goes_straight_to_exhaustive_search() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![],
            vec![make_ctrl(4, 2, vec![0], vec![1], true)],
            Arc::clone(&state),
        );
        let (mut enabler, mut req_rx, resp_tx) = make_enabler("/dev/video_no_msxu", mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (4, 2));
            }
            other => panic!("expected Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(state.exhaustive_called);
        assert!(state.exhaustive_excluded.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_abort_during_msxu_does_not_fall_back() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(14, 0x06, vec![0], vec![2], true),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        let (mut enabler, mut req_rx, resp_tx) = make_enabler("/dev/video_msxu_abort", mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Controls(_))));
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Abort).await.unwrap();
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::Failure)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(
            !state.exhaustive_called,
            "abort during MSXU fast path must not trigger exhaustive search"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_blacklisted_msxu_candidate_is_not_probed() {
        let _ = std::fs::remove_file(_CONFIG);
        let dev = "/dev/video_msxu_blacklisted";
        let mut cfg = Configuration::new(dev);
        cfg.add_to_blacklist(&make_ctrl(14, 0x06, vec![0], vec![1], true));
        cfg.save().unwrap();

        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(14, 0x06, vec![0], vec![1], true),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        let (req_tx, mut req_rx) = mpsc::channel(32);
        let (resp_tx, resp_rx) = mpsc::channel(32);
        let mut enabler = Enabler {
            device: Box::new(mock),
            neg_answer_limit: 2,
            emitters: 1,
            configuration: Configuration::new(dev),
            inc_step: 1,
            request_tx: req_tx,
            response_rx: resp_rx,
            abort: false,
        };

        let task = tokio::spawn(async move { enabler.configure().await });

        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (4, 2));
            }
            other => panic!("expected fallback Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(
            state.probed_candidates.is_empty(),
            "blacklisted MSXU candidate must not be probed via GET/SET queries"
        );
        assert!(state.exhaustive_called);
        assert_eq!(
            state.exhaustive_excluded,
            vec![(14, 0x06)],
            "blacklisted MSXU candidate must also be excluded from exhaustive fallback scan"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_readonly_msxu_candidate_not_reprobed_in_fallback() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(14, 0x06, vec![0], vec![1], false),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        let (mut enabler, mut req_rx, resp_tx) = make_enabler("/dev/video_msxu_readonly", mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (4, 2));
            }
            other => panic!("expected fallback Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(state.exhaustive_called);
        assert_eq!(state.exhaustive_excluded, vec![(14, 0x06)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_reset_failure_during_msxu_blacklists_and_stops_without_fallback() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(14, 0x06, vec![0], vec![1], true),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        // Fail when attempting to reset (14, 0x06) back to its initial value [0].
        mock.fail_apply_value = Some((14, 0x06, vec![0]));
        let dev = "/dev/video_msxu_reset_fail";
        let (mut enabler, mut req_rx, resp_tx) = make_enabler(dev, mock, 2);

        let task = tokio::spawn(async move { enabler.configure().await });

        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Controls(_))));
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Failure)));

        let err = task.await.unwrap().unwrap_err();
        assert!(
            format!("{err:#}").contains("impossible to reset the control"),
            "unexpected error: {err:#}"
        );
        let state = state.lock().unwrap();
        assert!(
            !state.exhaustive_called,
            "reset failure during MSXU must not trigger exhaustive search"
        );
        // Verify the failed control was persisted to the blacklist on Drop.
        let reloaded = Configuration::new(dev);
        assert!(reloaded.is_unit_selector_blacklisted(14, 0x06));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn test_multi_emitter_msxu_enables_first_fallback_enables_second() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mock = MockDevice::new(
            vec![ControlCandidate {
                unit: 14,
                selector: 0x06,
            }],
            vec![
                make_ctrl(14, 0x06, vec![0], vec![1], true),
                make_ctrl(4, 2, vec![0], vec![1], true),
            ],
            Arc::clone(&state),
        );
        let dev = "/dev/video_msxu_two_emitters";
        let (mut enabler, mut req_rx, resp_tx) = make_enabler(dev, mock, 2);
        enabler.emitters = 2;

        let task = tokio::spawn(async move { enabler.configure().await });

        // Initial check: neither emitter is working.
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::No).await.unwrap();

        // Fast path enables emitter #1.
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (14, 0x06));
            }
            other => panic!("expected MSXU Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();

        // Still 1 emitter left -> fallback excludes (14, 0x06) and enables emitter #2.
        match req_rx.recv().await {
            Some(Message::Controls(ctrls)) => {
                assert_eq!(ctrls.len(), 1);
                assert_eq!((ctrls[0].unit(), ctrls[0].selector()), (4, 2));
            }
            other => panic!("expected fallback Controls message, got {other:?}"),
        }
        assert!(matches!(
            req_rx.recv().await,
            Some(Message::UpdateControl(_))
        ));
        assert!(matches!(req_rx.recv().await, Some(Message::IsIrWorking)));
        resp_tx.send(IsIrWorking::Yes).await.unwrap();
        assert!(matches!(req_rx.recv().await, Some(Message::Success)));

        task.await.unwrap().unwrap();
        let state = state.lock().unwrap();
        assert!(state.exhaustive_called);
        assert_eq!(state.exhaustive_excluded, vec![(14, 0x06)]);

        let saved = Configuration::new(dev).get_savelist();
        assert_eq!(saved.len(), 2);
    }
}
