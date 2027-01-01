//! Connected Canon EOS camera driver: handshake, EVF live view, keepalive, and event pumping.
//!
//! The handshake, teardown, cancellation caveat and `KeepDeviceOn` (`0x911D`) keepalive are
//! specified in `docs/architecture.md`, "Canon EOS driver contract".
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/config.c` (`camera_prepare_canon_eos_capture`,
//!   `camera_unprepare_canon_eos_capture`), `library.c` (live-view preamble),
//!   `ptp.c` (`ptp_canon_eos_get_viewfinder_image`, `ptp_check_eos_events`)
//! - `docs/architecture.md`

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{PTP_VENDOR_CANON, evf_output, op, prop, release_button, response};
use super::error::CanonError;
use super::events::{CanonEvent, EventBatch, parse_events};
use super::live_view::{MAX_RESPONSE_BYTES, decode_live_view_frame, decode_live_view_slice};
use crate::ptp::codes::{FORMAT_EXIF_JPEG, PTP_VENDOR_MICROSOFT, PTP_VENDOR_MTP};
use crate::ptp::session::{PtpSession, RetryBudget, SessionError, transaction_retrying_busy};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, Reader, ResponseCode};

/// Upper bound on a single downloaded still image from Canon EOS (32 MiB).
pub const MAX_STILL_BYTES: usize = 32 * 1024 * 1024;

/// `GetViewFinderData` (`0x9153`) parameters, matching `libgphoto2`
/// (`ptp_canon_eos_get_viewfinder_image`): a `0x00200000` transfer-size hint and two zeros.
const VIEWFINDER_REQUEST_PARAMS: [u32; 3] = [0x0020_0000, 0, 0];

/// Pause-and-drain retries waiting for `EVFOutputDevice` to appear (`libgphoto2` `tries = 10`).
const EVF_PROP_RETRIES: u32 = 9;

/// Upper bound on `GetEventData` passes in one drain, so a camera that never goes quiet cannot
/// wedge the handshake or teardown.
const MAX_DRAIN_PASSES: usize = 32;

/// Interval between Canon EOS `KeepDeviceOn` (`0x911D`) keepalive commands during active
/// live-view and event polling, matching `libgphoto2`'s ~10 s cadence.
const KEEP_DEVICE_ON_INTERVAL: Duration = Duration::from_secs(10);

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
    /// `EVF_NOT_READY` (`0xA102`) or `DEVICE_BUSY` (`0x2019`), and for `drain_telemetry_events`
    /// retries on `DEVICE_BUSY` (`0x2019`).
    pub live_view_timeout: Duration,
    /// Time allowed for still capture event polling (`RequestObjectTransfer` / `ObjectAdded`).
    pub capture_timeout: Duration,
    /// Whether to accept Microsoft/MTP PTP vendor extension aliases (`0x0000_0006` and
    /// `0xFFFF_FFFF`) when all required Canon EOS operations are advertised.
    ///
    /// Defaults to `false` so generic callers without independent USB VID verification fail
    /// closed with [`CanonError::IdentityUnverified`].
    pub allow_mtp_alias: bool,
}

impl CanonConfig {
    /// A configuration with the given retry pause and live-view warm-up budget, defaulting
    /// `capture_timeout` to 15 s and `allow_mtp_alias` to `false`.
    #[must_use]
    pub const fn new(poll_interval: Duration, live_view_timeout: Duration) -> Self {
        Self {
            poll_interval,
            live_view_timeout,
            capture_timeout: Duration::from_secs(15),
            allow_mtp_alias: false,
        }
    }

    /// Sets the still-capture wait budget.
    #[must_use]
    pub const fn with_capture_timeout(mut self, capture_timeout: Duration) -> Self {
        self.capture_timeout = capture_timeout;
        self
    }
}

/// A bounded still image downloaded from a Canon EOS camera.
///
/// `Debug` omits the raw image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedStill {
    /// PTP object handle that held the still image.
    pub handle: u32,
    /// PTP object format code reported for the captured object (for example `0x3801` JPEG).
    pub object_format: u16,
    /// Downloaded image bytes, bounded by [`MAX_STILL_BYTES`].
    pub data: Vec<u8>,
}

impl fmt::Debug for CapturedStill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedStill")
            .field("handle", &self.handle)
            .field("object_format", &self.object_format)
            .field("bytes", &self.data.len())
            .finish()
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
    /// `libgphoto2` width; a short EVF value revokes authority to write that property.
    fn apply(&mut self, events: &[CanonEvent]) {
        for event in events {
            if let CanonEvent::PropertyChanged { code, value } = event {
                let mut reader = Reader::new(value);
                if *code == prop::BATTERY_LEVEL {
                    self.battery = reader.u16().ok().or(self.battery);
                } else if *code == prop::EVF_MODE {
                    self.evf_mode = reader.u16().ok();
                } else if *code == prop::EVF_OUTPUT_DEVICE {
                    self.evf_output = reader.u32().ok();
                }
            }
        }
    }
}

/// A connected Canon EOS camera over any [`PtpSession`].
///
/// [`CanonCamera::run`] is the only public way to construct one (alongside crate-internal
/// `connect_owned` / `close_owned`), so EVF teardown and `CloseSession` run on every awaited
/// return path.
///
/// `Debug` omits the session and its raw payloads.
pub struct CanonCamera<S> {
    session: S,
    config: CanonConfig,
    device: DeviceInfo,
    state: EosState,
    reached: Stage,
    last_keep_alive: Instant,
}

impl<S> fmt::Debug for CanonCamera<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonCamera")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<S: PtpSession> CanonCamera<S> {
    /// Opens `session` and runs the Canon EOS handshake, returning an owned [`CanonCamera`] or
    /// tearing down and closing `session` best-effort before returning `(session, error)`.
    pub(crate) async fn connect_owned(
        mut session: S, config: CanonConfig,
    ) -> Result<Self, (S, CanonError)> {
        if let Err(err) = session.open().await {
            return Err((session, CanonError::from(err)));
        }
        let mut reached = Stage::Opened;
        let mut eos = EosState::default();
        match connect_canon(&mut session, &config, &mut reached, &mut eos).await {
            Ok(device) => {
                let last_keep_alive = session.now();
                Ok(Self {
                    session,
                    config,
                    device,
                    state: eos,
                    reached,
                    last_keep_alive,
                })
            }
            Err(err) => {
                let _ = teardown(&mut session, reached).await;
                let _ = session.close().await;
                Err((session, err))
            }
        }
    }

    /// Runs best-effort EOS teardown and `CloseSession`, returning the recovered `session`.
    pub(crate) async fn close_owned(mut self) -> (S, Result<(), CanonError>) {
        let torn_down = teardown(&mut self.session, self.reached).await;
        let closed = self.session.close().await;
        let outcome = torn_down.and_then(|()| closed.map_err(CanonError::from));
        (self.session, outcome)
    }

    /// Opens a PTP session, runs the Canon EOS handshake, invokes `body`, then runs the
    /// best-effort teardown and closes the session before returning. See the Canon EOS driver
    /// contract in `docs/architecture.md` for the handshake and teardown sequence.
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
        let mut camera = match CanonCamera::connect_owned(&mut *session, config).await {
            Ok(camera) => camera,
            Err((_session, err)) => return Err(err),
        };
        let result = body(&mut camera).await;
        let (_session, cleanup) = camera.close_owned().await;
        match result {
            Ok(value) => cleanup.map(|()| value),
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

    /// Latest known value of `EVF_OUTPUT_DEVICE` (`0xD1B0`), `None` if absent or the latest value was short.
    #[must_use]
    pub const fn evf_output(&self) -> Option<u32> {
        self.state.evf_output
    }

    /// Latest known value of `EVF_MODE` (`0xD1B1`), `None` if absent or the latest value was short.
    #[must_use]
    pub const fn evf_mode(&self) -> Option<u16> {
        self.state.evf_mode
    }

    async fn maybe_keep_device_on(&mut self) -> Result<(), CanonError> {
        if !has_op(&self.device, op::KEEP_DEVICE_ON) {
            return Ok(());
        }
        let now = self.session.now();
        if now.saturating_duration_since(self.last_keep_alive) < KEEP_DEVICE_ON_INTERVAL {
            return Ok(());
        }
        match self
            .session
            .transaction(op::KEEP_DEVICE_ON, &[], None)
            .await
        {
            Ok(_) => {
                self.last_keep_alive = self.session.now();
                Ok(())
            }
            Err(SessionError::Response { code, .. })
                if code == response::DEVICE_BUSY
                    || code == ResponseCode::OPERATION_NOT_SUPPORTED.code() =>
            {
                self.last_keep_alive = self.session.now();
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn fetch_live_view_raw(&mut self) -> Result<Vec<u8>, CanonError> {
        let not_ready = [response::EVF_NOT_READY, response::DEVICE_BUSY];
        match self
            .session
            .receive_bounded(
                op::GET_VIEWFINDER_DATA,
                &VIEWFINDER_REQUEST_PARAMS,
                MAX_RESPONSE_BYTES,
            )
            .await
        {
            Ok(outcome) => Ok(outcome.data),
            Err(SessionError::Response { code, .. }) if not_ready.contains(&code) => {
                Err(CanonError::LiveViewNotReady)
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn next_live_view_raw(&mut self) -> Result<Vec<u8>, CanonError> {
        self.maybe_keep_device_on().await?;
        let budget = RetryBudget::new(
            self.session.now(),
            self.config.live_view_timeout,
            self.config.poll_interval,
        );
        while !budget.remaining(self.session.now()).is_zero() {
            match self.fetch_live_view_raw().await {
                Err(CanonError::LiveViewNotReady) => {
                    let _ = budget.pause_if_remaining(self.session.now()).await;
                }
                other => return other,
            }
        }
        Err(CanonError::LiveViewNotReady)
    }

    /// Fetches one live-view JPEG frame via `GetViewFinderData` (`0x9153`), without retrying,
    /// decoding the segmented response with [`decode_live_view_frame`].
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] on `0xA102` (`EVF_NOT_READY`) or `0x2019` (`DEVICE_BUSY`),
    /// [`CanonError::InvalidFrame`] for malformed or oversized frames, or [`CanonError::Session`].
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let raw = self.fetch_live_view_raw().await?;
        Ok(decode_live_view_frame(&raw)?)
    }

    /// Fetches the next live-view JPEG frame, retrying boundedly on `0xA102` (`EVF_NOT_READY`)
    /// and `0x2019` (`DEVICE_BUSY`) while the [`CanonConfig::live_view_timeout`] admission
    /// budget remains. An in-flight transaction is awaited even if it finishes after the budget;
    /// a successful late frame is returned, and no further retry starts after expiration.
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] if the retry-admission budget expires, or any
    /// other error from [`CanonCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let raw = self.next_live_view_raw().await?;
        Ok(decode_live_view_frame(&raw)?)
    }

    /// Fetches the next live-view JPEG frame directly into a single `Arc<[u8]>` allocation.
    pub(crate) async fn next_live_view_arc(&mut self) -> Result<Arc<[u8]>, CanonError> {
        let raw = self.next_live_view_raw().await?;
        Ok(Arc::from(decode_live_view_slice(&raw)?))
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
        self.maybe_keep_device_on().await?;
        poll_events(&mut self.session, &mut self.state).await
    }

    /// Whether the camera advertises still capture (`RemoteReleaseOn`/`Off` or `RemoteRelease`)
    /// and `GetObject` (`0x1009`).
    #[must_use]
    pub fn supports_capture(&self) -> bool {
        has_op(&self.device, op::GET_OBJECT)
            && ((has_op(&self.device, op::REMOTE_RELEASE_ON)
                && has_op(&self.device, op::REMOTE_RELEASE_OFF))
                || has_op(&self.device, op::REMOTE_RELEASE))
    }

    /// Polls `GetEventData` (`0x9116`) for telemetry updates, retrying transient `DEVICE_BUSY`
    /// (`0x2019`) responses within [`CanonConfig::live_view_timeout`], and cancels any
    /// unsolicited `RequestObjectTransfer` (`0xC186`) handles best effort.
    pub(crate) async fn drain_telemetry_events(&mut self) -> Result<EventBatch, CanonError> {
        let limit = self.config.live_view_timeout;
        if limit.is_zero() {
            return Err(CanonError::LiveViewNotReady);
        }
        self.maybe_keep_device_on().await?;
        let budget = RetryBudget::new(self.session.now(), limit, self.config.poll_interval);
        let outcome =
            transaction_retrying_busy(&mut self.session, op::GET_EVENT_DATA, &[], None, budget)
                .await?;
        let batch = apply_event_batch(&mut self.state, &outcome.data);
        let handles = collect_transfer_handles(&batch.events, None);
        cancel_transfers(&mut self.session, &self.device, &handles).await;
        Ok(batch)
    }

    /// Triggers a still capture (`RemoteReleaseOn`/`RemoteReleaseOff` or legacy `RemoteRelease`),
    /// polls `GetEventData` (`0x9116`) within [`CanonConfig::capture_timeout`] for
    /// `RequestObjectTransfer` (`0xC186`) or `ObjectAdded` (`0xC181`/`0xC1A7`), and downloads the
    /// still boundedly via `GetObject` (`0x1009`) up to [`MAX_STILL_BYTES`].
    ///
    /// Before triggering the shutter, any queued `GetEventData` events are drained and stale
    /// `RequestObjectTransfer` handles are cancelled best effort. When `RemoteReleaseOn`/`Off`
    /// (`0x9128`/`0x9129`) are used, only shutter stages that actually succeeded are released best
    /// effort. When triggered via `RequestObjectTransfer`, `TransferComplete` (`0x9117`) is sent
    /// on download success (when advertised), or best-effort `CancelTransfer` (`0x9118`) is sent
    /// if `GetObject` fails (when advertised).
    ///
    /// # Errors
    ///
    /// [`CanonError::Unsupported`], [`CanonError::CaptureRefused`],
    /// [`CanonError::CaptureTimeout`], [`CanonError::EventDrainMalformed`],
    /// [`CanonError::EventDrainExhausted`], [`CanonError::InvalidStill`], or
    /// [`CanonError::Session`].
    pub async fn capture_still(&mut self) -> Result<CapturedStill, CanonError> {
        if !self.supports_capture() {
            return Err(CanonError::Unsupported);
        }
        let limit = self.config.capture_timeout;
        if limit.is_zero() {
            return Err(CanonError::CaptureTimeout { timeout: limit });
        }
        let busy_budget = RetryBudget::new(self.session.now(), limit, self.config.poll_interval);
        drain_events(
            &mut self.session,
            &mut self.state,
            Some(&self.device),
            Some(busy_budget),
        )
        .await
        .map_err(|err| match err {
            CanonError::Session(SessionError::Response {
                code: response::DEVICE_BUSY,
                ..
            }) => CanonError::CaptureTimeout { timeout: limit },
            other => other,
        })?;
        self.trigger_shutter().await?;
        let wait_started = self.session.now();
        let (target, extra_transfers) = self.wait_for_capture_target(wait_started, limit).await?;
        let outcome = self.download_capture_target(target).await;
        cancel_transfers(&mut self.session, &self.device, &extra_transfers).await;
        outcome
    }

    async fn download_capture_target(
        &mut self, target: CaptureTarget,
    ) -> Result<CapturedStill, CanonError> {
        let (handle, object_format) = (target.handle(), target.format());
        let outcome = match self
            .session
            .receive_bounded(op::GET_OBJECT, &[handle], MAX_STILL_BYTES)
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                if matches!(target, CaptureTarget::Transfer { .. }) {
                    cancel_transfer_if_supported(&mut self.session, &self.device, handle).await;
                }
                return Err(err.into());
            }
        };
        if matches!(target, CaptureTarget::Transfer { .. })
            && has_op(&self.device, op::TRANSFER_COMPLETE)
        {
            self.session
                .transaction(op::TRANSFER_COMPLETE, &[handle], None)
                .await?;
        }
        if outcome.data.is_empty() {
            return Err(CanonError::InvalidStill {
                reason: "empty still payload",
            });
        }
        Ok(CapturedStill {
            handle,
            object_format,
            data: outcome.data,
        })
    }

    async fn trigger_shutter(&mut self) -> Result<(), CanonError> {
        if has_op(&self.device, op::REMOTE_RELEASE_ON)
            && has_op(&self.device, op::REMOTE_RELEASE_OFF)
        {
            let mut half_pressed = false;
            let mut full_pressed = false;
            let pressed = match self
                .session
                .transaction(
                    op::REMOTE_RELEASE_ON,
                    &[release_button::HALF_PRESS, 0],
                    None,
                )
                .await
            {
                Ok(_) => {
                    half_pressed = true;
                    match self
                        .session
                        .transaction(
                            op::REMOTE_RELEASE_ON,
                            &[release_button::FULL_PRESS, 0],
                            None,
                        )
                        .await
                    {
                        Ok(_) => {
                            full_pressed = true;
                            Ok(())
                        }
                        Err(err) => Err(err),
                    }
                }
                Err(err) => Err(err),
            };
            let released = self.release_shutter(half_pressed, full_pressed).await;
            match (pressed, released) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(SessionError::Response { code, .. }), Ok(())) if is_capture_refusal(code) => {
                    Err(CanonError::CaptureRefused {
                        operation: "remote_release_on",
                        code,
                    })
                }
                (_, Err(err)) | (Err(err), Ok(())) => Err(err.into()),
            }
        } else {
            match self
                .session
                .transaction(op::REMOTE_RELEASE, &[], None)
                .await
            {
                Ok(_) => Ok(()),
                Err(SessionError::Response { code, .. }) if is_capture_refusal(code) => {
                    Err(CanonError::CaptureRefused {
                        operation: "remote_release",
                        code,
                    })
                }
                Err(err) => Err(err.into()),
            }
        }
    }

    async fn release_shutter(
        &mut self, half_pressed: bool, full_pressed: bool,
    ) -> Result<(), SessionError> {
        let full = if full_pressed && self.session.is_open() {
            self.session
                .transaction(op::REMOTE_RELEASE_OFF, &[release_button::FULL_PRESS], None)
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        let half = if half_pressed && self.session.is_open() {
            self.session
                .transaction(op::REMOTE_RELEASE_OFF, &[release_button::HALF_PRESS], None)
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        full.and(half)
    }

    async fn wait_for_capture_target(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<(CaptureTarget, Vec<u32>), CanonError> {
        let budget = RetryBudget::new(started, limit, self.config.poll_interval);
        while !budget.remaining(self.session.now()).is_zero() {
            let batch = match self.pump_events().await {
                Ok(batch) => batch,
                Err(CanonError::Session(SessionError::Response {
                    code: response::DEVICE_BUSY,
                    ..
                })) => {
                    let _ = budget.pause_if_remaining(self.session.now()).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            if let Some(err) = batch.error {
                let handles = collect_transfer_handles(&batch.events, None);
                cancel_transfers(&mut self.session, &self.device, &handles).await;
                return Err(CanonError::EventDrainMalformed(err));
            }
            if let Some(target) = extract_capture_target(&batch.events) {
                let extra_transfers =
                    collect_transfer_handles(&batch.events, Some(target.handle()));
                return Ok((target, extra_transfers));
            }
            let _ = budget.pause_if_remaining(self.session.now()).await;
        }
        Err(CanonError::CaptureTimeout { timeout: limit })
    }
}

fn has_op(device: &DeviceInfo, code: u16) -> bool {
    device.operations_supported.contains(&OperationCode(code))
}

const fn is_capture_refusal(code: u16) -> bool {
    const GENERAL_ERROR: u16 = ResponseCode::GENERAL_ERROR.code();
    const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
    const STORE_FULL: u16 = ResponseCode::STORE_FULL.code();
    const STORE_READ_ONLY: u16 = ResponseCode::STORE_READ_ONLY.code();
    const STORE_NOT_AVAILABLE: u16 = ResponseCode::STORE_NOT_AVAILABLE.code();
    const CAPTURE_ALREADY_TERMINATED: u16 = ResponseCode::CAPTURE_ALREADY_TERMINATED.code();
    matches!(
        code,
        response::DEVICE_BUSY
            | response::EVF_NOT_READY
            | GENERAL_ERROR
            | ACCESS_DENIED
            | STORE_FULL
            | STORE_READ_ONLY
            | STORE_NOT_AVAILABLE
            | CAPTURE_ALREADY_TERMINATED
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureTarget {
    Transfer { handle: u32, format: u16 },
    Object { handle: u32, format: u16 },
}

impl CaptureTarget {
    pub(super) const fn handle(self) -> u32 {
        match self {
            Self::Transfer { handle, .. } | Self::Object { handle, .. } => handle,
        }
    }

    pub(super) const fn format(self) -> u16 {
        match self {
            Self::Transfer { format, .. } | Self::Object { format, .. } => format,
        }
    }
}

pub(super) fn extract_capture_target(events: &[CanonEvent]) -> Option<CaptureTarget> {
    let mut fallback_transfer = None;
    let mut jpeg_object = None;
    for event in events {
        match *event {
            CanonEvent::RequestObjectTransfer { handle, format, .. } => {
                let target = CaptureTarget::Transfer { handle, format };
                if format == FORMAT_EXIF_JPEG {
                    return Some(target);
                }
                if fallback_transfer.is_none() {
                    fallback_transfer = Some(target);
                }
            }
            CanonEvent::ObjectAdded {
                handle,
                format,
                size,
                ..
            } if jpeg_object.is_none()
                && format == FORMAT_EXIF_JPEG
                && usize::try_from(size).is_ok_and(|s| s <= MAX_STILL_BYTES) =>
            {
                jpeg_object = Some(CaptureTarget::Object { handle, format });
            }
            _ => {}
        }
    }
    fallback_transfer.or(jpeg_object)
}

/// Collect unique `RequestObjectTransfer` handles in first-seen order, skipping `skip_handle`.
pub(super) fn collect_transfer_handles(
    events: &[CanonEvent], skip_handle: Option<u32>,
) -> Vec<u32> {
    let mut handles = Vec::new();
    for event in events {
        if let CanonEvent::RequestObjectTransfer { handle, .. } = *event
            && skip_handle != Some(handle)
            && !handles.contains(&handle)
        {
            handles.push(handle);
        }
    }
    handles
}

async fn cancel_transfers<S: PtpSession>(session: &mut S, device: &DeviceInfo, handles: &[u32]) {
    for &handle in handles {
        cancel_transfer_if_supported(session, device, handle).await;
    }
}

async fn cancel_transfer_if_supported<S: PtpSession>(
    session: &mut S, device: &DeviceInfo, handle: u32,
) {
    if has_op(device, op::CANCEL_TRANSFER) && session.is_open() {
        let _ = session
            .transaction(op::CANCEL_TRANSFER, &[handle], None)
            .await;
    }
}

/// Decodes a `GetEventData` payload and folds property changes into `eos`.
fn apply_event_batch(eos: &mut EosState, data: &[u8]) -> EventBatch {
    let batch = parse_events(data);
    eos.apply(&batch.events);
    batch
}

/// One `GetEventData` pass, folding property changes into `eos`.
async fn poll_events<S: PtpSession>(
    session: &mut S, eos: &mut EosState,
) -> Result<EventBatch, CanonError> {
    let outcome = session.transaction(op::GET_EVENT_DATA, &[], None).await?;
    Ok(apply_event_batch(eos, &outcome.data))
}

/// Repeats `GetEventData` until the camera reports nothing (`ptp_check_eos_events`), consuming
/// the events and optionally cancelling stale `RequestObjectTransfer` handles best effort.
///
/// When `busy_budget` is `Some(budget)`, transient `DEVICE_BUSY` (`0x2019`) responses are retried
/// via [`transaction_retrying_busy`] until `budget` expires, and each pass checks the remaining
/// budget before issuing another `GetEventData`.
async fn drain_events<S: PtpSession>(
    session: &mut S, eos: &mut EosState, cancel_device: Option<&DeviceInfo>,
    busy_budget: Option<RetryBudget>,
) -> Result<(), CanonError> {
    for _ in 0..MAX_DRAIN_PASSES {
        let batch = match busy_budget {
            Some(budget) => {
                if budget.remaining(session.now()).is_zero() {
                    return Err(CanonError::CaptureTimeout {
                        timeout: budget.limit(),
                    });
                }
                let outcome =
                    transaction_retrying_busy(session, op::GET_EVENT_DATA, &[], None, budget)
                        .await?;
                apply_event_batch(eos, &outcome.data)
            }
            None => poll_events(session, eos).await?,
        };
        if let Some(device) = cancel_device {
            let handles = collect_transfer_handles(&batch.events, None);
            cancel_transfers(session, device, &handles).await;
        }
        if let Some(err) = batch.error {
            return Err(CanonError::EventDrainMalformed(err));
        }
        if batch.events.is_empty() {
            return Ok(());
        }
    }
    Err(CanonError::EventDrainExhausted {
        limit: MAX_DRAIN_PASSES,
    })
}

async fn connect_canon<S: PtpSession>(
    session: &mut S, config: &CanonConfig, reached: &mut Stage, eos: &mut EosState,
) -> Result<DeviceInfo, CanonError> {
    let device = DeviceInfo::decode(&session.get_device_info().await?)?;
    let all_supported = REQUIRED_OPERATIONS
        .iter()
        .all(|&code| has_op(&device, code));
    // `libgphoto2`'s `fixup_cached_deviceinfo` accepts Microsoft/MTP aliases once the USB
    // vendor ID has been verified. Without `config.allow_mtp_alias`, the dataset strings and
    // EOS opcodes are not independent identity evidence.
    match device.vendor_extension_id {
        PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP if !config.allow_mtp_alias => {
            return Err(CanonError::IdentityUnverified);
        }
        PTP_VENDOR_CANON | PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP if all_supported => {}
        _ => return Err(CanonError::Unsupported),
    }
    *reached = Stage::Remote;
    session.transaction(op::SET_REMOTE_MODE, &[1], None).await?;
    *reached = Stage::Event;
    session.transaction(op::SET_EVENT_MODE, &[1], None).await?;
    drain_events(session, eos, None, None).await?;
    for _ in 0..EVF_PROP_RETRIES {
        if eos.evf_output.is_some() {
            break;
        }
        sleep(config.poll_interval).await;
        drain_events(session, eos, None, None).await?;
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
        keep_first(
            &mut first,
            drain_events(session, &mut eos, None, None).await,
        );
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
    if reached >= Stage::Remote && !session.is_open() {
        keep_first(&mut first, Err(SessionError::NotOpen.into()));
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

#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::canon::error::EventStreamError;
    use crate::canon::sim::{SimCanonConfig, SimCanonSession};

    #[tokio::test]
    async fn malformed_drain_retains_prefix_state() {
        let mut session = SimCanonSession::new(SimCanonConfig::default());
        session.open().await.unwrap();
        session.push_property_changed(prop::BATTERY_LEVEL, 4);
        session.push_raw_events(&3u32.to_le_bytes());
        let mut state = EosState::default();
        assert_eq!(
            drain_events(&mut session, &mut state, None, None).await,
            Err(CanonError::EventDrainMalformed(
                EventStreamError::InvalidRecordSize { size: 3 }
            ))
        );
        assert_eq!(state.battery, Some(4));
        session.close().await.unwrap();
    }
}
