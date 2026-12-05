//! Connected Canon EOS camera driver: handshake, EVF live view, and event pumping.
//!
//! [`CanonCamera::run`] opens a PTP session on any [`PtpSession`], verifies the required Canon
//! EOS vendor operations, and runs the `libgphoto2` `camera_prepare_canon_eos_capture` /
//! live-view preamble:
//!
//! 1. `SetRemoteMode(1)` (`0x9114`), `SetEventMode(1)` (`0x9115`), then drain the initial bulk
//!    `GetEventData` (`0x9116`) property dump.
//! 2. If `EVFOutputDevice` (`0xD1B0`) has not appeared yet, retry (pause, drain) up to nine
//!    times, as the camera can answer an empty dump when polled too early.
//! 3. Set `EVFMode` (`0xD1B1`) to `1` only if it was reported and is not already `1`; a
//!    `DeviceBusy` (`0x2019`) answer is tolerated (movie mode).
//! 4. Set `EVFOutputDevice` to PC (`2`) only if it was reported with no bit set besides bit `0`
//!    (TFT), i.e. `(cur & !1) == 0`.
//!
//! After the caller's closure it mirrors `camera_unprepare_canon_eos_capture`, best effort and
//! stopping at no step: `EVFOutputDevice = 0` (only if step 4 ran), drain events,
//! `SetRemoteMode(0)` (reset camera state), `SetRemoteMode(1)` (re-enable the camera display),
//! `SetEventMode(0)`, then `CloseSession`. `TerminateViewfinder` (`0x9152`) is not sent: the
//! driver enables live view through `EVFOutputDevice`, never `InitiateViewfinder` (`0x9151`).
//! Teardown runs on every return path of [`CanonCamera::run`], but not if the future it returns
//! is dropped (cancelled) mid-run: there is no async `Drop`, so the camera is then left in
//! remote mode until it is power-cycled or the next session resets it.
//!
//! `KeepDeviceOn` (`0x911D`) is deliberately not sent yet (deferred): `libgphoto2` pings it about
//! every 10 s during live view so the camera does not auto-shut-down, so a long-lived session
//! can see the body power off until that lands. Events drained during the handshake and
//! teardown are consumed, not surfaced to the caller.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/config.c` (`camera_prepare_canon_eos_capture`,
//!   `camera_unprepare_canon_eos_capture`), `library.c` (live-view preamble),
//!   `ptp.c` (`ptp_canon_eos_get_viewfinder_image`, `ptp_check_eos_events`)
//! - `docs/architecture.md`

use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{evf_output, op, prop, response};
use super::error::CanonError;
use super::events::{CanonEvent, EventBatch, parse_events};
use super::live_view::decode_live_view_frame;
use crate::ptp::session::{PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, Reader};

/// `GetViewFinderData` (`0x9153`) parameters, matching `libgphoto2`
/// (`ptp_canon_eos_get_viewfinder_image`): a `0x00200000` transfer-size hint and two zeros.
const VIEWFINDER_REQUEST_PARAMS: [u32; 3] = [0x0020_0000, 0, 0];

/// Pause-and-drain retries waiting for `EVFOutputDevice` to appear (`libgphoto2` `tries = 10`).
const EVF_PROP_RETRIES: u32 = 9;

/// Upper bound on `GetEventData` passes in one drain, so a camera that never goes quiet cannot
/// wedge the handshake or teardown.
const MAX_DRAIN_PASSES: usize = 32;

/// Canon EOS vendor operations required to open a live-view/event session.
const REQUIRED_OPERATIONS: [u16; 5] = [
    op::SET_REMOTE_MODE,
    op::SET_EVENT_MODE,
    op::GET_EVENT_DATA,
    op::SET_DEVICE_PROP_VALUE_EX,
    op::GET_VIEWFINDER_DATA,
];

/// Tunables for [`CanonCamera`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CanonConfig {
    /// Pause between live-view warm-up retries and handshake property retries.
    pub poll_interval: Duration,
    /// Time allowed to wait for a live-view frame while the camera responds with
    /// `EVF_NOT_READY` (`0xA102`) or `DEVICE_BUSY` (`0x2019`).
    pub live_view_timeout: Duration,
}

impl CanonConfig {
    /// A configuration with the given retry pause and live-view warm-up budget.
    #[must_use]
    pub const fn new(poll_interval: Duration, live_view_timeout: Duration) -> Self {
        Self {
            poll_interval,
            live_view_timeout,
        }
    }
}

impl Default for CanonConfig {
    /// 50 ms retry pauses and a 5 s live-view warm-up budget.
    fn default() -> Self {
        Self::new(Duration::from_millis(50), Duration::from_secs(5))
    }
}

/// How far the handshake got, so teardown undoes exactly what was attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    /// Session open, nothing sent yet.
    Opened,
    /// `SetRemoteMode(1)` attempted.
    Remote,
    /// `SetEventMode(1)` attempted.
    Event,
    /// `EVFOutputDevice = PC` attempted.
    Evf,
}

/// Camera state learned from `GetEventData` property changes.
#[derive(Debug, Clone, Copy, Default)]
struct EosState {
    battery: Option<u16>,
    evf_mode: Option<u16>,
    evf_output: Option<u32>,
}

impl EosState {
    /// Folds property-change events into the tracked state. Each property is read at its
    /// `libgphoto2` width; a value too short for it leaves the old state alone.
    fn apply(&mut self, events: &[CanonEvent]) {
        for event in events {
            if let CanonEvent::PropertyChanged { code, value } = event {
                let mut reader = Reader::new(value);
                if *code == prop::BATTERY_LEVEL {
                    self.battery = reader.u16().ok().or(self.battery);
                } else if *code == prop::EVF_MODE {
                    self.evf_mode = reader.u16().ok().or(self.evf_mode);
                } else if *code == prop::EVF_OUTPUT_DEVICE {
                    self.evf_output = reader.u32().ok().or(self.evf_output);
                }
            }
        }
    }
}

/// A connected Canon EOS camera over any [`PtpSession`].
///
/// Only [`CanonCamera::run`] constructs one, so EVF teardown and `CloseSession` run on every
/// return path of `run`.
///
/// `Debug` redacts the device serial number via [`DeviceInfo`].
#[derive(Debug)]
pub struct CanonCamera<S> {
    session: S,
    config: CanonConfig,
    device: DeviceInfo,
    state: EosState,
}

impl<S: PtpSession> CanonCamera<S> {
    /// Opens a PTP session, runs the Canon EOS handshake, invokes `body`, then runs the
    /// best-effort teardown (see the module docs) and closes the session before returning.
    ///
    /// On error, `body`'s error wins over teardown and close errors. After a successful `body`,
    /// the first teardown failure is returned, then a close failure. Every teardown step is
    /// attempted while the session is still open, and `close` always runs.
    ///
    /// If the returned future is dropped before it completes, teardown does not run.
    ///
    /// # Errors
    ///
    /// Any [`CanonError`] from opening, handshaking, `body`, teardown, or closing.
    pub async fn run<R>(
        session: &mut S, config: CanonConfig,
        body: impl AsyncFnOnce(&mut CanonCamera<&mut S>) -> Result<R, CanonError>,
    ) -> Result<R, CanonError> {
        session.open().await?;
        let mut reached = Stage::Opened;
        let mut eos = EosState::default();
        let result = match connect_canon(session, &config, &mut reached, &mut eos).await {
            Ok(device) => {
                let mut camera = CanonCamera {
                    session: &mut *session,
                    config,
                    device,
                    state: eos,
                };
                body(&mut camera).await
            }
            Err(err) => Err(err),
        };
        let torn_down = teardown(session, reached).await;
        let closed = session.close().await;
        match result {
            Ok(value) => torn_down
                .and_then(|()| closed.map_err(CanonError::from))
                .map(|()| value),
            Err(err) => Err(err),
        }
    }

    /// The standard `DeviceInfo` dataset reported by the camera.
    #[must_use]
    pub const fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    /// Latest battery power enumeration (`0xD111`), see [`battery`](super::codes::battery):
    /// not a percentage. `None` until the camera has reported it.
    #[must_use]
    pub const fn battery_level(&self) -> Option<u16> {
        self.state.battery
    }

    /// Latest known value of `EVF_OUTPUT_DEVICE` (`0xD1B0`), `None` if never reported.
    #[must_use]
    pub const fn evf_output(&self) -> Option<u32> {
        self.state.evf_output
    }

    /// Latest known value of `EVF_MODE` (`0xD1B1`), `None` if never reported.
    #[must_use]
    pub const fn evf_mode(&self) -> Option<u16> {
        self.state.evf_mode
    }

    /// Fetches one live-view JPEG frame via `GetViewFinderData` (`0x9153`), without retrying,
    /// decoding the segmented response with [`decode_live_view_frame`].
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] on `0xA102` (`EVF_NOT_READY`) or `0x2019` (`DEVICE_BUSY`),
    /// [`CanonError::InvalidFrame`] for malformed or oversized frames, or [`CanonError::Session`].
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let not_ready = [response::EVF_NOT_READY, response::DEVICE_BUSY];
        match self
            .session
            .transaction(op::GET_VIEWFINDER_DATA, &VIEWFINDER_REQUEST_PARAMS, None)
            .await
        {
            Ok(outcome) => Ok(decode_live_view_frame(&outcome.data)?),
            Err(SessionError::Response { code, .. }) if not_ready.contains(&code) => {
                Err(CanonError::LiveViewNotReady)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Fetches the next live-view JPEG frame, retrying boundedly on `0xA102` (`EVF_NOT_READY`)
    /// and `0x2019` (`DEVICE_BUSY`) up to [`CanonConfig::live_view_timeout`].
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] if the budget expires before a frame arrives, or any
    /// other error from [`CanonCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        while !self.remaining(started, limit).is_zero() {
            match self.fetch_live_view_frame().await {
                Err(CanonError::LiveViewNotReady) => self.pause_within(started, limit).await,
                other => return other,
            }
        }
        Err(CanonError::LiveViewNotReady)
    }

    /// Reads the queued Canon EOS events once via `GetEventData` (`0x9116`), updating tracked
    /// battery and EVF state.
    ///
    /// The camera's queue is destructively read, so a malformed stream is not an error: the
    /// events decoded before the bad record are returned with the cause in
    /// [`EventBatch::error`].
    ///
    /// # Errors
    ///
    /// [`CanonError::Session`] if the transaction fails.
    pub async fn pump_events(&mut self) -> Result<EventBatch, CanonError> {
        poll_events(&mut self.session, &mut self.state).await
    }

    fn pause_within(&self, started: Instant, limit: Duration) -> tokio::time::Sleep {
        sleep(
            self.config
                .poll_interval
                .min(self.remaining(started, limit)),
        )
    }

    fn remaining(&self, started: Instant, limit: Duration) -> Duration {
        limit.saturating_sub(self.waited(started))
    }

    fn waited(&self, started: Instant) -> Duration {
        self.session.now().saturating_duration_since(started)
    }
}

/// One `GetEventData` pass, folding property changes into `eos`.
async fn poll_events<S: PtpSession>(
    session: &mut S, eos: &mut EosState,
) -> Result<EventBatch, CanonError> {
    let outcome = session.transaction(op::GET_EVENT_DATA, &[], None).await?;
    let batch = parse_events(&outcome.data);
    eos.apply(&batch.events);
    Ok(batch)
}

/// Repeats `GetEventData` until the camera reports nothing (`ptp_check_eos_events`), consuming
/// the events.
async fn drain_events<S: PtpSession>(
    session: &mut S, eos: &mut EosState,
) -> Result<(), CanonError> {
    for _ in 0..MAX_DRAIN_PASSES {
        if poll_events(session, eos).await?.events.is_empty() {
            break;
        }
    }
    Ok(())
}

async fn connect_canon<S: PtpSession>(
    session: &mut S, config: &CanonConfig, reached: &mut Stage, eos: &mut EosState,
) -> Result<DeviceInfo, CanonError> {
    let device = DeviceInfo::decode(&session.get_device_info().await?)?;
    let all_supported = REQUIRED_OPERATIONS
        .iter()
        .all(|&code| device.operations_supported.contains(&OperationCode(code)));
    if !all_supported {
        return Err(CanonError::Unsupported);
    }
    *reached = Stage::Remote;
    session.transaction(op::SET_REMOTE_MODE, &[1], None).await?;
    *reached = Stage::Event;
    session.transaction(op::SET_EVENT_MODE, &[1], None).await?;
    drain_events(session, eos).await?;
    for _ in 0..EVF_PROP_RETRIES {
        if eos.evf_output.is_some() {
            break;
        }
        sleep(config.poll_interval).await;
        drain_events(session, eos).await?;
    }
    if eos.evf_mode.is_some_and(|mode| mode != 1) {
        match set_prop_u32(session, prop::EVF_MODE, 1).await {
            Ok(()) => eos.evf_mode = Some(1),
            // Movie mode answers busy but live view can proceed.
            Err(CanonError::Session(SessionError::Response { code, .. }))
                if code == response::DEVICE_BUSY => {}
            Err(err) => return Err(err),
        }
    }
    if eos.evf_output.is_some_and(|output| output & !1 == 0) {
        *reached = Stage::Evf;
        set_prop_u32(session, prop::EVF_OUTPUT_DEVICE, evf_output::PC).await?;
        eos.evf_output = Some(evf_output::PC);
    }
    Ok(device)
}

/// Best-effort undo of what the handshake attempted, in `libgphoto2`'s unprepare order. Every
/// step runs while the session is open; the first error is returned.
async fn teardown<S: PtpSession>(session: &mut S, reached: Stage) -> Result<(), CanonError> {
    let mut first = Ok(());
    let mut eos = EosState::default();
    if reached >= Stage::Evf && session.is_open() {
        keep_first(
            &mut first,
            set_prop_u32(session, prop::EVF_OUTPUT_DEVICE, evf_output::OFF).await,
        );
    }
    if reached >= Stage::Event && session.is_open() {
        keep_first(&mut first, drain_events(session, &mut eos).await);
    }
    if reached >= Stage::Remote {
        for mode in [0, 1] {
            if session.is_open() {
                keep_first(
                    &mut first,
                    set_mode(session, op::SET_REMOTE_MODE, mode).await,
                );
            }
        }
    }
    if reached >= Stage::Event && session.is_open() {
        keep_first(&mut first, set_mode(session, op::SET_EVENT_MODE, 0).await);
    }
    first
}

fn keep_first(first: &mut Result<(), CanonError>, next: Result<(), CanonError>) {
    if first.is_ok() {
        *first = next;
    }
}

async fn set_mode<S: PtpSession>(
    session: &mut S, operation: u16, mode: u32,
) -> Result<(), CanonError> {
    session.transaction(operation, &[mode], None).await?;
    Ok(())
}

/// Encodes a Canon EOS `SetDevicePropValueEx` (`0x9110`) payload for a 32-bit property value:
/// `[12u32, prop_code as u32, value]` in little-endian order. Narrower properties (for example
/// the `u16` `EVFMode`) take the same little-endian, zero-padded encoding, as in `libgphoto2`.
pub(crate) fn encode_set_prop_u32(code: DevicePropCode, value: u32) -> [u8; 12] {
    let [s0, s1, s2, s3] = 12u32.to_le_bytes();
    let [c0, c1, c2, c3] = u32::from(code.0).to_le_bytes();
    let [v0, v1, v2, v3] = value.to_le_bytes();
    [s0, s1, s2, s3, c0, c1, c2, c3, v0, v1, v2, v3]
}

async fn set_prop_u32<S: PtpSession>(
    session: &mut S, code: DevicePropCode, value: u32,
) -> Result<(), CanonError> {
    let payload = encode_set_prop_u32(code, value);
    session
        .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&payload))
        .await?;
    Ok(())
}
