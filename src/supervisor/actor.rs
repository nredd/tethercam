//! Camera session ownership, reconnect and serialized snapshot requests.
//!
//! A snapshot is the newest live-view JPEG by default: no shutter, no card write. An opt-in
//! mode captures and downloads a full-resolution still instead.
//!
//! References:
//! - `docs/architecture.md`, Sony driver contract

#[cfg(test)]
#[path = "actor_tests.rs"]
mod tests;

use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, mpsc as blocking};
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::{mpsc, watch};

use super::control::{CameraControl, ControlOp, handle_control_op};
use super::counters::{CounterSnapshot, Counters};
use super::detect::{SampledFrame, current_utc_ms};
use super::event_still::{
    EventStill, EventStillCooldown, EventStillStore, EventStillTrigger, EventStillValidationError,
    validate_event_still,
};
use super::sony_source::SonySource;
use super::source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, SessionBody, StillObject,
};
use crate::detect::{MqttEventStill, MqttSink, SampledFrameMeta};
use crate::media::{
    FramePayload, I420Frame, JpegDecoder, JpegError, STILL_MAX_PIXELS, encode_i420_jpeg,
    frame_to_i420,
};
use crate::onvif::imaging::ImagingOptions;
use crate::onvif::ptz::PtzCapabilities;
use crate::onvif::service::{SnapshotError, SnapshotSource, StatusSource};
use crate::ptp::codes::FORMAT_EXIF_JPEG;
use crate::ptp::session::{PtpSession, SessionConfig};
use crate::sony::{Battery, PowerSource, SonyConfig};

/// Sanitized transport-factory failures. Each category is safe to log; device strings, USB
/// serials and operating-system error text deliberately do not cross this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum OpenError {
    /// The interface cannot be claimed by this account.
    #[error("camera permission denied")]
    Permission,
    /// The selected body is not in remote-control mode.
    #[error("camera is not in PC Remote mode")]
    Mode,
    /// Another application owns the selected camera.
    #[error("camera is already in use")]
    Busy,
    /// The device disappeared during enumeration or opening.
    #[error("camera disconnected")]
    Disconnected,
    /// Enumeration, descriptor validation or another native setup operation failed.
    #[error("camera discovery failed")]
    Discovery,
    /// A blocking worker task handling camera I/O failed or panicked.
    #[error("camera worker failed")]
    Worker,
    /// Several candidate cameras are attached and none was selected.
    #[error(
        "more than one camera found; run `tethercam cameras` and select one in the configuration"
    )]
    Ambiguous,
    /// A one-shot command's discovery was empty on every attempt. Counts only, no identifiers.
    /// The cause is not established: an empty listing has also been seen with the camera
    /// attached.
    #[error(
        "ImageCaptureCore listed no cameras in {attempts} discovery attempts; the cause is not established (an empty listing has also been seen with the camera attached), so check the cable and PC Remote mode and run again"
    )]
    EmptyListing {
        /// Discoveries made.
        attempts: u8,
    },
}

/// A transport factory. Connecting must not open a PTP session; only the actor does that.
/// `pause` is a cancellation-safe retry timer, injectable for deterministic reconnect tests.
pub trait CameraFactory: Send {
    /// Acquired handle, also used by protocol tests.
    type Camera: Send;
    /// Session constructed around the acquired handle.
    type Session: PtpSession;
    /// Find and open the selected USB interface, or report that it is absent.
    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send;
    /// Construct an unopened session with the requested limits and monotonic clock.
    fn session(
        &self, camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session;
    /// Recover the acquired handle after the session has been closed.
    fn recover(&self, session: Self::Session) -> Self::Camera;
    /// Dispose of a closed/disconnected transport. Tests can inspect its command transcript.
    fn release(&mut self, camera: Self::Camera);
    /// Wait before another connection attempt.
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send;
    /// How long to wait after the camera refused the Sony handshake (not a Sony camera, or not in
    /// PC Remote mode), instead of the short reconnect backoff. Reopening such a device is not
    /// free on every backend. `None`, the default, keeps the ordinary backoff.
    fn refusal_delay(&self) -> Option<Duration> {
        None
    }
}

/// Safe, nonidentifying camera telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CameraStatus {
    /// Waiting for a usable camera; no stale battery reading is exposed.
    Disconnected,
    /// Connected and warmed up.
    Ready {
        /// Battery and USB power, if available.
        battery: Option<Battery>,
    },
    /// Shutdown completed, including the session close attempt.
    Stopped,
}

impl CameraStatus {
    /// `waiting`, `ready` or `stopped`.
    #[must_use]
    pub fn state(self) -> &'static str {
        match self {
            Self::Disconnected => "waiting",
            Self::Ready { .. } => "ready",
            Self::Stopped => "stopped",
        }
    }

    /// Remaining battery charge, when a ready camera reports one.
    #[must_use]
    pub fn battery_percent(self) -> Option<u8> {
        self.battery().and_then(|battery| battery.percent)
    }

    /// `battery`, `usb`, `no_battery` or `unknown`, when a ready camera reports a battery.
    #[must_use]
    pub fn power(self) -> Option<&'static str> {
        self.battery().map(|battery| match battery.source {
            PowerSource::Battery => "battery",
            PowerSource::Usb => "usb",
            PowerSource::NoBattery => "no_battery",
            PowerSource::Unknown => "unknown",
        })
    }

    fn battery(self) -> Option<Battery> {
        match self {
            Self::Ready { battery } => battery,
            Self::Disconnected | Self::Stopped => None,
        }
    }

    /// A JSON document for the status endpoint: `camera` is `waiting`, `ready` or `stopped`; a
    /// ready camera that reports a battery adds `battery_percent` and `power` (`battery`, `usb`,
    /// `no_battery` or `unknown`). Nothing here identifies the device.
    #[must_use]
    pub fn to_json(self) -> String {
        let mut out = String::with_capacity(64);
        out.push('{');
        self.write_json_members(&mut out);
        out.push('}');
        out
    }

    fn write_json_members(self, out: &mut String) {
        let _ = write!(out, "\"camera\":\"{}\"", self.state());
        if let Some(percent) = self.battery_percent() {
            let _ = write!(out, ",\"battery_percent\":{percent}");
        }
        if let Some(power) = self.power() {
            let _ = write!(out, ",\"power\":\"{power}\"");
        }
    }
}

/// Actor configuration errors.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SupervisorError {
    /// Zero or unbounded frame intervals would spin or overflow timers.
    #[error("frame interval must be positive and at most one second")]
    FrameInterval,
}

/// Oldest live-view frame a snapshot may serve without fetching a fresh one. Streaming refreshes
/// the slot every frame interval (at most one second), so this only lapses while nobody streams.
const SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(2);

/// Longest a live-view snapshot caller waits for its reply. A healthy request is one frame (a
/// transaction, or at worst the driver's 2.5 s frame retry), so a stuck camera must not hold an
/// HTTP worker for minutes. Expiry abandons only the reply, never the actor's work.
const LIVE_SNAPSHOT_BUDGET: Duration = Duration::from_secs(10);

/// Longest a full-resolution still caller waits: capture wait plus the driver's five-minute
/// download timeout, with slack.
const STILL_SNAPSHOT_BUDGET: Duration = Duration::from_secs(360);

/// Initial backoff after entering live-view fallback in `Still` stream mode before a relevant
/// camera property change may trigger a re-probe.
const STILL_REPROBE_INITIAL_BACKOFF: Duration = Duration::from_secs(5);

/// Maximum exponential backoff between failed still-stream re-probes within one session.
const STILL_REPROBE_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Initial reconnect delay before the first retry after a miss or failure.
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Maximum exponential backoff for absent-camera polling, post-ready failures, and the
/// handshake-refusal fallback cap.
const RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

/// Maximum exponential backoff between consecutive pre-ready session failures on an attached
/// camera. Absent-camera polling stays capped at 5 s.
const PRE_READY_MAX_DELAY: Duration = Duration::from_secs(60);

struct ReconnectBackoff {
    retry_delay: Duration,
    pre_ready_delay: Duration,
}

impl ReconnectBackoff {
    fn new() -> Self {
        Self {
            retry_delay: INITIAL_RETRY_DELAY,
            pre_ready_delay: INITIAL_RETRY_DELAY,
        }
    }

    fn on_session_end(
        &mut self, was_ready: bool, error: Option<&CameraError>, refusal_delay: Option<Duration>,
    ) -> Duration {
        if was_ready {
            self.retry_delay = INITIAL_RETRY_DELAY;
            self.pre_ready_delay = INITIAL_RETRY_DELAY;
        }
        match error {
            Some(err) if err.is_handshake_refusal() => {
                let prev = advance(&mut self.retry_delay, RETRY_MAX_DELAY);
                let fallback = prev.max(self.pre_ready_delay.min(RETRY_MAX_DELAY));
                refusal_delay.unwrap_or(fallback)
            }
            Some(_) if !was_ready => advance(&mut self.pre_ready_delay, PRE_READY_MAX_DELAY),
            _ => advance(&mut self.retry_delay, RETRY_MAX_DELAY),
        }
    }

    fn on_connect_miss(&mut self, error: Option<&OpenError>) -> Duration {
        if matches!(error, None | Some(OpenError::Disconnected)) {
            self.pre_ready_delay = INITIAL_RETRY_DELAY;
        }
        advance(&mut self.retry_delay, RETRY_MAX_DELAY)
    }
}

fn advance(slot: &mut Duration, max: Duration) -> Duration {
    let pause = *slot;
    *slot = (*slot * 2).min(max);
    pause
}

/// Baseline JPEG quality used when encoding an ONVIF snapshot from a raw pixel [`FramePayload`].
const SNAPSHOT_JPEG_QUALITY: u8 = 85;

/// Published frame dimensions and active H.264 encoder backends for the active stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PublishedFormat {
    /// Raw incoming camera frame dimensions, checked against cached frames on
    /// `/onvif/snapshot/main`.
    pub(super) source_dims: (u32, u32),
    /// Output stream dimensions advertised in RTSP SDP and ONVIF profiles.
    pub(super) output_dims: (u32, u32),
    /// Active H.264 encoder backend name (`"software"` or `"vaapi"`) for the main stream (or the
    /// sub-stream when main H.264 is disabled), or `None` when no H.264 encoder is active.
    pub(super) encoder: Option<&'static str>,
    /// Active H.264 encoder backend name (`"software"` or `"vaapi"`) for the sub-stream, or
    /// `None` when the sub-stream is disabled.
    pub(super) sub_encoder: Option<&'static str>,
}

/// Latest camera frame bound to the monotonic [`Supervisor`] session generation that produced it.
#[derive(Clone)]
pub(super) struct SessionFrame {
    pub(super) session_gen: u64,
    pub(super) payload: FramePayload,
}

/// Wrap raw JPEG bytes into a [`FramePayload::Jpeg`], validating header dimensions up to
/// [`STILL_MAX_PIXELS`]. Unreadable, empty, or oversized bytes stay wrapped with `(0, 0)`
/// dimensions so downstream decode and validation report the exact typed error.
pub(super) fn jpeg_payload_from_bytes(bytes: Arc<[u8]>) -> FramePayload {
    match JpegDecoder::with_max_pixels(STILL_MAX_PIXELS)
        .dimensions_within(&bytes)
        .and_then(|(width, height)| {
            FramePayload::jpeg(Arc::clone(&bytes), width, height).map_err(JpegError::from)
        }) {
        Ok(payload) => payload,
        Err(_) => FramePayload::Jpeg {
            bytes,
            width: 0,
            height: 0,
        },
    }
}

struct SampleSlotState {
    active_session: Option<u64>,
    frame_seq: u64,
}

/// Shared latest-frame sampling slot so either the camera actor (live-view / idle frames) or the
/// media pipeline (downscaled still-stream JPEGs) can publish [`SampledFrame`] entries with
/// monotonic per-session sequence numbers and strict `session_gen` isolation.
#[derive(Clone)]
pub(super) struct SampleSlot {
    tx: watch::Sender<Option<SampledFrame>>,
    state: Arc<Mutex<SampleSlotState>>,
    clock: fn() -> Instant,
}

impl SampleSlot {
    fn new(tx: watch::Sender<Option<SampledFrame>>, clock: fn() -> Instant) -> Self {
        Self {
            tx,
            state: Arc::new(Mutex::new(SampleSlotState {
                active_session: None,
                frame_seq: 0,
            })),
            clock,
        }
    }

    pub(super) fn begin_session(&self, session_gen: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active_session = Some(session_gen);
        state.frame_seq = 0;
    }

    fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active_session = None;
        self.tx.send_if_modified(|slot| slot.take().is_some());
    }

    /// Publish `payload` only if `session_gen` still matches the active camera session.
    ///
    /// Returns `false` and drops the frame if the session has already disconnected or reconnected,
    /// preventing an in-flight `spawn_blocking` still job from injecting stale frames across
    /// session boundaries.
    pub(super) fn publish_for_session(&self, session_gen: u64, payload: FramePayload) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active_session != Some(session_gen) {
            return false;
        }
        state.frame_seq = state.frame_seq.saturating_add(1);
        let meta = SampledFrameMeta {
            session_gen,
            frame_seq: state.frame_seq,
            captured_mono: (self.clock)(),
            captured_utc_ms: current_utc_ms(),
        };
        self.tx.send_replace(Some(SampledFrame { payload, meta }));
        true
    }
}

/// Snapshot handoff from the async camera actor to the caller's blocking HTTP thread.
///
/// Carrying [`FramePayload`] across the channel lets the actor validate dimensions and return via
/// an `Arc` clone without copying pixels or JPEG-encoding raw frames on the Tokio executor; raw
/// JPEG encoding runs in [`Control::request_snapshot`] on the caller's blocking thread.
enum SnapshotPayload {
    Encoded(Vec<u8>),
    Live(FramePayload),
}

impl SnapshotPayload {
    fn into_jpeg(self) -> Result<Vec<u8>, SnapshotError> {
        match self {
            Self::Encoded(jpeg) => Ok(jpeg),
            Self::Live(FramePayload::Jpeg { bytes, .. }) => Ok(bytes.to_vec()),
            Self::Live(raw) => encode_raw_snapshot(&raw),
        }
    }
}

type SnapshotReply = blocking::SyncSender<Result<SnapshotPayload, SnapshotError>>;

/// A typed selector for one independently updated demand epoch.
pub(super) struct DemandSlot {
    select: fn(&mut [u64; 3]) -> &mut u64,
}

impl DemandSlot {
    pub(super) const fn new(select: fn(&mut [u64; 3]) -> &mut u64) -> Self {
        Self { select }
    }

    pub(super) fn set(&self, demand: &watch::Sender<[u64; 3]>, epoch: u64) {
        demand.send_modify(|state| *(self.select)(state) = epoch);
    }
}

/// Handles shared with the network and media tasks. Debug never exposes image bytes.
#[derive(Clone)]
pub struct Control {
    pub(super) demand: watch::Sender<[u64; 3]>,
    pub(super) frames: watch::Receiver<Option<SessionFrame>>,
    snapshots: mpsc::Sender<SnapshotReply>,
    controls: mpsc::Sender<(u64, ControlOp)>,
    pub(super) stop: watch::Sender<bool>,
    status: watch::Receiver<CameraStatus>,
    still_snapshots: Arc<AtomicBool>,
    still_stream_enabled: Arc<AtomicBool>,
    still_stream_fallback: Arc<AtomicBool>,
    /// Source and output frame sizes the streams and ONVIF profiles are currently described with,
    /// once published.
    pub(super) format: Arc<RwLock<Option<PublishedFormat>>>,
    caps: Arc<RwLock<ControlCapabilities>>,
    allowed_profiles: Arc<RwLock<Option<Vec<String>>>>,
    pub(super) samples: Arc<OnceLock<SampleSlot>>,
    pub(super) event_still: Arc<OnceLock<EventStillStore>>,
    pub(super) counters: Arc<Counters>,
}

impl fmt::Debug for Control {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Control")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Control {
    /// Request an orderly stop. The current camera transaction and any shutter release finish.
    pub fn shutdown(&self) {
        self.stop.send_replace(true);
    }

    /// Most recent battery/power state, without device identity.
    #[must_use]
    pub fn status(&self) -> CameraStatus {
        *self.status.borrow()
    }

    /// Run counters since the process started. Counts only.
    #[must_use]
    pub fn counters(&self) -> CounterSnapshot {
        self.counters.snapshot()
    }

    /// Whether opt-in `streams.capture_mode = "still"` is currently falling back to live view
    /// (for example in Movie mode or on a body without `StillCapture`).
    #[must_use]
    pub fn still_stream_fallback(&self) -> bool {
        self.still_stream_fallback.load(Ordering::Relaxed)
    }

    /// Return an ONVIF [`CameraControl`] adapter for `PTZService` and `ImagingService`.
    #[must_use]
    pub fn camera_control(&self) -> CameraControl {
        CameraControl::new(self.clone())
    }

    pub(super) fn try_send_control(&self, op: ControlOp) -> Result<(), ()> {
        let generation = self.control_generation().ok_or(())?;
        self.send_control_for_generation(generation, op)
    }

    pub(super) fn control_generation(&self) -> Option<u64> {
        self.frames.borrow().as_ref().map(|frame| frame.session_gen)
    }

    pub(super) fn send_control_for_generation(
        &self, generation: u64, op: ControlOp,
    ) -> Result<(), ()> {
        self.controls.try_send((generation, op)).map_err(|_| ())
    }

    pub(super) fn ptz_capabilities(&self) -> Option<PtzCapabilities> {
        self.caps.read().unwrap_or_else(PoisonError::into_inner).ptz
    }

    pub(super) fn imaging_options(&self) -> Option<ImagingOptions> {
        self.caps
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .imaging
            .clone()
    }

    pub(super) fn set_allowed_profiles(&self, profiles: Vec<String>) {
        *self
            .allowed_profiles
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(profiles);
    }

    pub(super) fn is_profile_allowed(&self, profile_token: &str) -> bool {
        self.allowed_profiles
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|token| token == profile_token))
    }

    /// Record or update raw source dimensions (checked by `/onvif/snapshot/main`), output stream
    /// dimensions (advertised in RTSP SDP and ONVIF profiles), and active H.264 encoder backends.
    pub(super) fn publish_stream_format(
        &self, source_dims: (u32, u32), output_dims: (u32, u32), encoder: Option<&'static str>,
        sub_encoder: Option<&'static str>,
    ) {
        *self.format.write().unwrap_or_else(PoisonError::into_inner) = Some(PublishedFormat {
            source_dims,
            output_dims,
            encoder,
            sub_encoder,
        });
    }

    #[cfg(test)]
    pub(super) fn publish_format(&self, width: u32, height: u32) {
        self.publish_stream_format((width, height), (width, height), None, None);
    }

    #[cfg(test)]
    pub(super) fn published_format(&self) -> Option<(u32, u32)> {
        self.format
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|f| f.output_dims)
    }

    #[cfg(test)]
    pub(super) fn published_source_format(&self) -> Option<(u32, u32)> {
        self.format
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|f| f.source_dims)
    }

    pub(super) fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    pub(super) fn sample_slot(&self) -> Option<SampleSlot> {
        self.samples.get().cloned()
    }

    pub(super) fn event_still_store(&self) -> Option<EventStillStore> {
        self.event_still.get().cloned()
    }
}

impl SnapshotSource for Control {
    fn snapshot(&self, _profile_token: &str) -> Result<Vec<u8>, SnapshotError> {
        let result = self.request_snapshot(self.snapshot_budget());
        if result.is_ok() {
            self.counters.snapshot_served();
        } else {
            self.counters.snapshot_refused();
        }
        result
    }
}

/// Initial buffer capacity for `StatusSource::status_json`, sized above a full status payload to
/// avoid reallocation.
const STATUS_JSON_INITIAL_CAPACITY: usize = 1024;

impl StatusSource for Control {
    fn status_json(&self) -> String {
        let mut out = String::with_capacity(STATUS_JSON_INITIAL_CAPACITY);
        out.push('{');
        self.status().write_json_members(&mut out);
        out.push(',');
        let counts = self.counters();
        counts.write_json_members_before_run_id(&mut out);
        if let Some(store) = self.event_still.get() {
            store.write_status_json_member(&mut out);
        }
        if self.still_stream_enabled.load(Ordering::Relaxed) {
            out.push_str(if self.still_stream_fallback() {
                ",\"capture_mode\":\"still\",\"still_stream_fallback\":true"
            } else {
                ",\"capture_mode\":\"still\",\"still_stream_fallback\":false"
            });
        }
        if let Some(format) = *self.format.read().unwrap_or_else(PoisonError::into_inner) {
            if let Some(encoder) = format.encoder {
                out.push_str(",\"encoder\":\"");
                out.push_str(encoder);
                out.push('"');
            }
            if let Some(sub_encoder) = format.sub_encoder {
                out.push_str(",\"sub_encoder\":\"");
                out.push_str(sub_encoder);
                out.push('"');
            }
            let _ = write!(
                out,
                ",\"output_width\":{},\"output_height\":{}",
                format.output_dims.0, format.output_dims.1
            );
        }
        counts.write_run_id_member(&mut out);
        out.push('}');
        out
    }
}

impl Control {
    /// Reply budget for the configured snapshot mode, see [`LIVE_SNAPSHOT_BUDGET`].
    fn snapshot_budget(&self) -> Duration {
        if self.still_snapshots.load(Ordering::Relaxed) {
            STILL_SNAPSHOT_BUDGET
        } else {
            LIVE_SNAPSHOT_BUDGET
        }
    }

    fn request_snapshot(&self, timeout: Duration) -> Result<Vec<u8>, SnapshotError> {
        // The slot is empty exactly while no camera session is serving; fail now, not after
        // the reply budget.
        if self.frames.borrow().is_none() {
            return Err(SnapshotError);
        }
        let (tx, rx) = blocking::sync_channel(1);
        self.snapshots.try_send(tx).map_err(|_| SnapshotError)?;
        // This is only a caller reply budget, not a camera deadline. Expiry abandons the
        // reply, never shutter release, a transaction or the driver's long still download.
        rx.recv_timeout(timeout)
            .map_err(|_| SnapshotError)?
            .and_then(SnapshotPayload::into_jpeg)
    }
}

/// Check PTP's EXIF/JPEG object type and SOI without decoding full sensor-sized images.
fn snapshot_image(image: StillObject) -> Result<Vec<u8>, SnapshotError> {
    if image.object_format != FORMAT_EXIF_JPEG || !image.data.starts_with(&[0xff, 0xd8]) {
        tracing::warn!(event = "snapshot_format_rejected");
        return Err(SnapshotError);
    }
    Ok(image.data)
}

/// Check JPEG header dimensions against [`STILL_MAX_PIXELS`], treating unreadable headers as
/// `Ok(None)` so callers preserve existing non-size error semantics.
fn jpeg_dimensions_within_cap(bytes: &[u8]) -> Result<Option<(u32, u32)>, SnapshotError> {
    match JpegDecoder::with_max_pixels(STILL_MAX_PIXELS).dimensions_within(bytes) {
        Ok(actual) => Ok(Some(actual)),
        Err(JpegError::TooLarge { .. }) => Err(SnapshotError),
        Err(JpegError::Malformed(_) | JpegError::Frame(_)) => Ok(None),
    }
}

/// Validate a direct idle live-view snapshot payload against [`STILL_MAX_PIXELS`].
fn validate_direct_snapshot(frame: FramePayload) -> Result<FramePayload, SnapshotError> {
    if let FramePayload::Jpeg { bytes, .. } = &frame
        && jpeg_dimensions_within_cap(bytes).is_err()
    {
        tracing::warn!(event = "snapshot_size_mismatch");
        return Err(SnapshotError);
    }
    Ok(frame)
}

/// Convert a raw pixel [`FramePayload`] (`Yuyv`, `Nv12`, `Grey8`, `Y16`) into a baseline `4:2:0`
/// JPEG for `/onvif/snapshot/main`.
fn encode_raw_snapshot(payload: &FramePayload) -> Result<Vec<u8>, SnapshotError> {
    let mut decoder = JpegDecoder::new();
    let mut i420 = I420Frame::default();
    let mut out = Vec::new();
    frame_to_i420(payload, &mut decoder, &mut i420)
        .and_then(|()| encode_i420_jpeg(&i420, SNAPSHOT_JPEG_QUALITY, &mut out))
        .map(|()| out)
        .map_err(|_| SnapshotError)
}

struct EventStillActor {
    store: EventStillStore,
    triggers: mpsc::Receiver<EventStillTrigger>,
    cooldown: EventStillCooldown,
    mqtt: Option<MqttSink>,
}

async fn recv_event_still(actor: &mut Option<EventStillActor>) -> Option<EventStillTrigger> {
    match actor {
        Some(actor) => actor.triggers.recv().await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Copy)]
enum SnapshotPolicy {
    /// Refresh from live view if the cached frame is older than `SNAPSHOT_MAX_AGE`.
    RefreshStaleLiveView,
    /// Serve the cached full-resolution still without overwriting it with live view.
    ServeCachedStill,
    /// When idle during an active still stream, return a fresh live-view frame directly on
    /// staleness without overwriting the cached high-resolution still or `last_frame`.
    RefreshIdleLiveViewDirect,
}

#[derive(Clone, Copy, Debug)]
enum StillStreamState {
    Active {
        backoff: Duration,
    },
    Fallback {
        next_reprobe: tokio::time::Instant,
        backoff: Duration,
        property_changed: bool,
    },
}

impl StillStreamState {
    const fn note_telemetry(&mut self, can_capture_still: bool, still_reprobe: bool) {
        if let Self::Fallback {
            property_changed, ..
        } = self
            && can_capture_still
            && still_reprobe
        {
            *property_changed = true;
        }
    }
}

struct SupervisorState {
    clock: fn() -> Instant,
    frame_interval: Duration,
    idle_sample_interval: Duration,
    pub(super) session_gen: u64,
    still_snapshots: Arc<AtomicBool>,
    still_stream_interval: Option<Duration>,
    still_stream_enabled: Arc<AtomicBool>,
    still_stream_fallback: Arc<AtomicBool>,
    format: Arc<RwLock<Option<PublishedFormat>>>,
    control_caps: Arc<RwLock<ControlCapabilities>>,
    control_samples: Arc<OnceLock<SampleSlot>>,
    event_still: Arc<OnceLock<EventStillStore>>,
    event_still_actor: Option<EventStillActor>,
    counters: Arc<Counters>,
    demand: watch::Receiver<[u64; 3]>,
    snapshots: mpsc::Receiver<SnapshotReply>,
    pub(super) controls: mpsc::Receiver<(u64, ControlOp)>,
    frames: watch::Sender<Option<SessionFrame>>,
    samples: Option<SampleSlot>,
    status: watch::Sender<CameraStatus>,
    stop: watch::Receiver<bool>,
}

struct RunSession<'a> {
    state: &'a mut SupervisorState,
    was_ready: &'a mut bool,
}

impl<S: CameraSession> SessionBody<S, ()> for RunSession<'_> {
    async fn run(self, session: &mut S) -> Result<(), CameraError> {
        let result = async {
            session.wait_ready().await?;
            if *self.state.stop.borrow() {
                return Ok(());
            }
            let first = session.next_frame().await?;
            self.state
                .publish_control_capabilities(session.control_capabilities());
            self.state.session_gen = self.state.session_gen.saturating_add(1);
            if let Some(samples) = &self.state.samples {
                samples.begin_session(self.state.session_gen);
            }
            self.state
                .still_stream_fallback
                .store(false, Ordering::Relaxed);
            self.state.publish_payload(first, true);
            self.state.status.send_replace(CameraStatus::Ready {
                battery: session.telemetry(),
            });
            *self.was_ready = true;
            self.state.counters.session_ready();
            tracing::info!(event = "camera_ready");
            self.state.connected(session).await
        }
        .await;
        if *self.state.stop.borrow() {
            self.state.release_event_still_mqtt();
        }
        result
    }
}

/// The sole owner of camera I/O. Run to completion; do not abort its task or drop its future.
pub struct Supervisor<S: CameraSource> {
    source: S,
    state: SupervisorState,
}

impl<F: CameraFactory> Supervisor<SonySource<F>> {
    /// Construct bounded actor channels over a Sony [`CameraFactory`]. Nothing is opened until
    /// [`Self::run`].
    ///
    /// # Errors
    /// Rejects a zero or greater-than-one-second frame interval.
    pub fn new(
        factory: F, sony: SonyConfig, session: SessionConfig, frame_interval: Duration,
    ) -> Result<(Self, Control), SupervisorError> {
        Self::from_source(
            SonySource::with_configs(factory, sony, session),
            frame_interval,
        )
    }
}

impl<S: CameraSource> Supervisor<S> {
    /// Construct bounded actor channels over any [`CameraSource`]. Nothing is opened until
    /// [`Self::run`].
    ///
    /// # Errors
    /// Rejects a zero or greater-than-one-second frame interval.
    pub fn from_source(
        source: S, frame_interval: Duration,
    ) -> Result<(Self, Control), SupervisorError> {
        if frame_interval.is_zero() || frame_interval > Duration::from_secs(1) {
            return Err(SupervisorError::FrameInterval);
        }
        let (demand, demand_rx) = watch::channel([0; 3]);
        let (stop, stop_rx) = watch::channel(false);
        let (frames, frames_rx) = watch::channel(None);
        let (status, status_rx) = watch::channel(CameraStatus::Disconnected);
        let (snapshots, snapshots_rx) = mpsc::channel(4);
        let (controls, controls_rx) = mpsc::channel(8);
        let still_flag = Arc::new(AtomicBool::new(false));
        let still_stream_enabled = Arc::new(AtomicBool::new(false));
        let still_stream_fallback = Arc::new(AtomicBool::new(false));
        let format = Arc::new(RwLock::new(None));
        let control_caps = Arc::new(RwLock::new(ControlCapabilities::default()));
        let allowed_profiles = Arc::new(RwLock::new(None));
        let control_samples = Arc::new(OnceLock::new());
        let event_still = Arc::new(OnceLock::new());
        let counters = Arc::new(Counters::new());
        Ok((
            Self {
                source,
                state: SupervisorState {
                    clock: Instant::now,
                    frame_interval,
                    idle_sample_interval: Duration::ZERO,
                    session_gen: 0,
                    still_snapshots: Arc::clone(&still_flag),
                    still_stream_interval: None,
                    still_stream_enabled: Arc::clone(&still_stream_enabled),
                    still_stream_fallback: Arc::clone(&still_stream_fallback),
                    format: Arc::clone(&format),
                    control_caps: Arc::clone(&control_caps),
                    control_samples: Arc::clone(&control_samples),
                    event_still: Arc::clone(&event_still),
                    event_still_actor: None,
                    counters: Arc::clone(&counters),
                    demand: demand_rx,
                    snapshots: snapshots_rx,
                    controls: controls_rx,
                    frames,
                    samples: None,
                    status,
                    stop: stop_rx,
                },
            },
            Control {
                demand,
                stop,
                frames: frames_rx,
                status: status_rx,
                snapshots,
                controls,
                still_snapshots: still_flag,
                still_stream_enabled,
                still_stream_fallback,
                format,
                caps: control_caps,
                allowed_profiles,
                samples: control_samples,
                event_still,
                counters,
            },
        ))
    }

    /// Inject the session's monotonic transaction clock; wait budgets still gate only starts.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> Instant) -> Self {
        self.state.clock = clock;
        self
    }

    /// Serve snapshots as full-resolution stills (shutter release, card write, live view paused
    /// for the download) instead of the newest live-view frame. A still that fails without
    /// leaving the shutter pressed (unsupported, no image in time, or a RAW-only / malformed
    /// object) logs `snapshot_still_fallback`, increments `snapshots_fallback`, and falls back
    /// to the live-view snapshot path while leaving the session up; any other still failure
    /// ends the session.
    #[must_use]
    pub fn with_still_snapshots(self, enabled: bool) -> Self {
        self.state.still_snapshots.store(enabled, Ordering::Relaxed);
        self
    }

    /// Capture stream frames as full-resolution stills at `interval` after each completed
    /// capture while RTSP demand is active, falling back cleanly to live view when still capture
    /// is unsupported or refused (for example in Movie mode). Never actuates the shutter while
    /// idle (`demand_active == false`).
    #[must_use]
    pub(crate) fn with_still_stream(mut self, interval: Duration) -> Self {
        self.state.still_stream_interval = Some(interval);
        self.state
            .still_stream_enabled
            .store(true, Ordering::Relaxed);
        self
    }

    /// Attach a latest-frame sampling slot for local object detection and optional low-rate idle
    /// live-view polling (`Duration::ZERO` preserves demand-driven idle behavior).
    #[must_use]
    pub(crate) fn with_sampling(
        mut self, samples: watch::Sender<Option<SampledFrame>>, idle_sample_interval: Duration,
    ) -> Self {
        let slot = SampleSlot::new(samples, self.state.clock);
        let _ = self.state.control_samples.set(slot.clone());
        self.state.samples = Some(slot);
        self.state.idle_sample_interval = idle_sample_interval;
        self
    }

    /// Enable event-triggered full-resolution still capture fed by the detection worker.
    #[must_use]
    pub(crate) fn with_event_still(
        mut self, triggers: mpsc::Receiver<EventStillTrigger>, cooldown: Duration,
        mqtt: Option<MqttSink>,
    ) -> Self {
        let store = EventStillStore::new();
        let _ = self.state.event_still.set(store.clone());
        self.state.event_still_actor = Some(EventStillActor {
            store,
            triggers,
            cooldown: EventStillCooldown::new(cooldown),
            mqtt,
        });
        self
    }

    /// Wait for a camera and reconnect with capped exponential backoff until shutdown.
    /// Camera operations are deliberately outside `select!`: no in-flight session future is dropped.
    pub async fn run(self) -> S {
        let Self {
            mut source,
            mut state,
        } = self;
        let mut backoff = ReconnectBackoff::new();
        while !*state.stop.borrow() && state.stop.has_changed().is_ok() {
            // A request that passed the snapshot/session slot check just before the last
            // session ended lands here, after that session's rejection.
            state.reject_snapshots();
            state.reject_controls();
            let connected = source.connect().await;
            if let Err(error) = &connected {
                tracing::warn!(event = "camera_open_failed", reason = %error);
            }
            let pause = match connected {
                Ok(Some(camera)) => {
                    let (camera, pause) = if *state.stop.borrow() {
                        (camera, INITIAL_RETRY_DELAY)
                    } else {
                        let mut was_ready = false;
                        let (camera, result) = source
                            .run_session(
                                camera,
                                state.clock,
                                RunSession {
                                    state: &mut state,
                                    was_ready: &mut was_ready,
                                },
                            )
                            .await;
                        if let Err(error) = &result {
                            state.counters.session_restarted();
                            tracing::warn!(event = "camera_disconnected", reason = error.reason());
                        }
                        let pause = backoff.on_session_end(
                            was_ready,
                            result.as_ref().err(),
                            source.refusal_delay(),
                        );
                        (camera, pause)
                    };
                    if *state.stop.borrow() {
                        state.release_event_still_mqtt();
                    }
                    source.release(camera).await;
                    pause
                }
                other => {
                    state.counters.connect_missed();
                    backoff.on_connect_miss(other.err().as_ref())
                }
            };
            state.on_session_end();
            if *state.stop.borrow() {
                break;
            }
            tokio::select! {
                _ = state.stop.changed() => break,
                () = source.pause(pause) => {},
            }
        }
        state.finish();
        source
    }
}

impl SupervisorState {
    /// Fail queued snapshots; their requester saw a live camera that is now gone or stopping.
    fn reject_snapshots(&mut self) {
        while let Ok(reply) = self.snapshots.try_recv() {
            let _ = reply.send(Err(SnapshotError));
        }
    }

    fn reject_controls(&mut self) {
        while let Ok((_, op)) = self.controls.try_recv() {
            op.reject();
        }
    }

    pub(super) fn publish_control_capabilities(&self, caps: ControlCapabilities) {
        *self
            .control_caps
            .write()
            .unwrap_or_else(PoisonError::into_inner) = caps;
    }

    fn on_session_end(&mut self) {
        self.frames.send_replace(None);
        if let Some(samples) = &self.samples {
            samples.clear();
        }
        self.still_stream_fallback.store(false, Ordering::Relaxed);
        // Keep the last published ControlCapabilities across transient disconnects (mirroring
        // DeviceModel) until the next ready session overwrites it, so disconnected control calls
        // report temporarily unavailable instead of flipping to 404.
        self.reject_snapshots();
        self.reject_controls();
        self.status.send_replace(CameraStatus::Disconnected);
    }

    fn finish(&mut self) {
        self.event_still_actor = None;
        self.snapshots.close();
        self.controls.close();
        self.reject_snapshots();
        self.reject_controls();
        self.status.send_replace(CameraStatus::Stopped);
    }

    fn release_event_still_mqtt(&mut self) {
        if let Some(actor) = &mut self.event_still_actor {
            actor.mqtt = None;
        }
    }

    pub(super) async fn connected<S: CameraSession>(
        &mut self, session: &mut S,
    ) -> Result<(), CameraError> {
        let mut next_frame = tokio::time::Instant::now();
        let mut last_frame = next_frame;
        let mut next_idle_sample = next_frame + self.idle_sample_interval;
        let mut telemetry = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut idle_parked = false;
        let mut still_state = StillStreamState::Active {
            backoff: STILL_REPROBE_INITIAL_BACKOFF,
        };
        loop {
            if *self.stop.borrow() {
                return Ok(());
            }
            let active = self.demand.borrow().iter().any(|epoch| *epoch != 0);
            let idle_due = !active && !self.idle_sample_interval.is_zero();
            let still_stream_active = self.still_stream_interval.is_some()
                && matches!(still_state, StillStreamState::Active { .. });
            let snapshot_policy = if still_stream_active {
                if active {
                    SnapshotPolicy::ServeCachedStill
                } else {
                    SnapshotPolicy::RefreshIdleLiveViewDirect
                }
            } else {
                SnapshotPolicy::RefreshStaleLiveView
            };
            tokio::select! {
                biased;
                _ = self.stop.changed() => {
                    return Ok(());
                }
                reply = self.snapshots.recv() => {
                    let Some(reply) = reply else { return Ok(()); };
                    self.serve_snapshot(
                        session,
                        &reply,
                        &mut last_frame,
                        &mut next_idle_sample,
                        &mut idle_parked,
                        snapshot_policy,
                    )
                    .await?;
                },
                op = self.controls.recv() => {
                    let Some((generation, op)) = op else { return Ok(()); };
                    self.dispatch_control(session, generation, op).await?;
                },
                trigger = recv_event_still(&mut self.event_still_actor) => {
                    self.dispatch_event_still(session, trigger).await?;
                },
                _ = self.demand.changed() => {
                    if self.demand.borrow().iter().any(|epoch| *epoch != 0) {
                        idle_parked = false;
                    }
                },
                () = tokio::time::sleep_until(telemetry) => {
                    telemetry = self.refresh_telemetry(session, &mut still_state).await?;
                },
                () = tokio::time::sleep_until(next_frame), if active => {
                    idle_parked = false;
                    next_frame = self
                        .fetch_active_frame(session, &mut still_state, &mut last_frame)
                        .await?;
                    next_idle_sample = last_frame + self.idle_sample_interval;
                },
                () = tokio::time::sleep_until(next_idle_sample), if idle_due => {
                    idle_parked = false;
                    // Zero-idle-shutter rule: idle CV sampling always polls live view, never stills.
                    if still_stream_active {
                        let frame = session.next_frame().await?;
                        self.record_sample_only(&frame, &mut next_idle_sample);
                    } else {
                        self.refresh(session, &mut last_frame, true).await?;
                        next_idle_sample = last_frame + self.idle_sample_interval;
                    }
                },
                idle = async { session.park_idle().await }, if !active && !idle_parked => {
                    idle?;
                    idle_parked = true;
                },
            }
        }
    }

    async fn serve_snapshot<S: CameraSession>(
        &mut self, session: &mut S, reply: &SnapshotReply, last_frame: &mut tokio::time::Instant,
        next_idle_sample: &mut tokio::time::Instant, idle_parked: &mut bool,
        policy: SnapshotPolicy,
    ) -> Result<(), CameraError> {
        let outcome = self
            .snapshot(session, last_frame, next_idle_sample, idle_parked, policy)
            .await
            .inspect_err(|_| {
                let _ = reply.send(Err(SnapshotError));
            })?;
        let _ = reply.send(outcome);
        Ok(())
    }

    async fn dispatch_control<S: CameraSession>(
        &self, session: &mut S, generation: u64, op: ControlOp,
    ) -> Result<(), CameraError> {
        if generation == self.session_gen {
            handle_control_op(session, &self.control_caps, op).await
        } else {
            op.reject();
            Ok(())
        }
    }

    async fn dispatch_event_still<S: CameraSession>(
        &mut self, session: &mut S, trigger: Option<EventStillTrigger>,
    ) -> Result<(), CameraError> {
        if let (Some(trigger), Some(actor)) = (trigger, self.event_still_actor.as_mut()) {
            handle_event_still(
                session,
                actor,
                self.session_gen,
                self.clock,
                &self.counters,
                trigger,
            )
            .await
        } else {
            self.event_still_actor = None;
            Ok(())
        }
    }

    async fn refresh_telemetry<S: CameraSession>(
        &mut self, session: &mut S, still_state: &mut StillStreamState,
    ) -> Result<tokio::time::Instant, CameraError> {
        let still_reprobe = session.poll_events().await?;
        self.publish_control_capabilities(session.control_capabilities());
        still_state.note_telemetry(session.capabilities().still_capture, still_reprobe);
        self.status.send_replace(CameraStatus::Ready {
            battery: session.telemetry(),
        });
        Ok(tokio::time::Instant::now() + Duration::from_secs(5))
    }

    async fn fetch_active_frame<S: CameraSession>(
        &mut self, session: &mut S, still_state: &mut StillStreamState,
        last_frame: &mut tokio::time::Instant,
    ) -> Result<tokio::time::Instant, CameraError> {
        let Some(interval) = self.still_stream_interval else {
            let tick_start = tokio::time::Instant::now();
            self.refresh(session, last_frame, true).await?;
            return Ok(tick_start + self.frame_interval);
        };
        if let StillStreamState::Fallback {
            next_reprobe,
            backoff,
            property_changed: true,
        } = *still_state
            && tokio::time::Instant::now() >= next_reprobe
        {
            *still_state = StillStreamState::Active { backoff };
        }
        match *still_state {
            StillStreamState::Active { backoff } => {
                self.fetch_still_stream_frame(session, interval, backoff, still_state, last_frame)
                    .await
            }
            StillStreamState::Fallback { .. } => {
                let tick_start = tokio::time::Instant::now();
                self.refresh(session, last_frame, false)
                    .await
                    .map(|()| tick_start + self.frame_interval)
            }
        }
    }

    async fn fetch_still_stream_frame<S: CameraSession>(
        &mut self, session: &mut S, interval: Duration, backoff: Duration,
        still_state: &mut StillStreamState, last_frame: &mut tokio::time::Instant,
    ) -> Result<tokio::time::Instant, CameraError> {
        let captured = if session.capabilities().still_capture {
            match session.capture_still().await {
                Ok(image) => match validate_event_still(image).and_then(|(jpeg, width, height)| {
                    FramePayload::jpeg(jpeg, width, height)
                        .map_err(|_| EventStillValidationError::MalformedHeader)
                }) {
                    Ok(payload) => Some(payload),
                    Err(error) => {
                        tracing::warn!(event = "still_stream_invalid_image", reason = %error);
                        None
                    }
                },
                Err(error) if error.is_non_fatal_still() => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        if let Some(payload) = captured {
            self.publish_payload(payload, false);
            *last_frame = tokio::time::Instant::now();
            self.still_stream_fallback.store(false, Ordering::Relaxed);
            *still_state = StillStreamState::Active {
                backoff: STILL_REPROBE_INITIAL_BACKOFF,
            };
            // Schedule the next still after this capture completes to avoid back-to-back stacking.
            return Ok(*last_frame + interval);
        }
        tracing::warn!(event = "still_stream_fallback_live_view");
        self.still_stream_fallback.store(true, Ordering::Relaxed);
        let next_backoff = (backoff * 2).min(STILL_REPROBE_MAX_BACKOFF);
        let tick_start = tokio::time::Instant::now();
        self.refresh(session, last_frame, false).await.map(|()| {
            *still_state = StillStreamState::Fallback {
                next_reprobe: *last_frame + backoff,
                backoff: next_backoff,
                property_changed: false,
            };
            tick_start + self.frame_interval
        })
    }

    /// Fetch one live-view frame into the slot and note when.
    async fn refresh<S: CameraSession>(
        &mut self, session: &mut S, last_frame: &mut tokio::time::Instant, publish_sample: bool,
    ) -> Result<(), CameraError> {
        let frame = session.next_frame().await?;
        self.publish_payload(frame, publish_sample);
        *last_frame = tokio::time::Instant::now();
        Ok(())
    }

    // Non-generic so llvm-cov merges both `self.samples` Option arms across CameraSession impls.
    fn record_sample_only(
        &mut self, frame: &FramePayload, next_idle_sample: &mut tokio::time::Instant,
    ) {
        self.counters.frame_fetched();
        if let Some(samples) = &self.samples {
            let _ = samples.publish_for_session(self.session_gen, frame.clone());
        }
        *next_idle_sample = tokio::time::Instant::now() + self.idle_sample_interval;
    }

    fn publish_payload(&mut self, payload: FramePayload, publish_sample: bool) {
        self.counters.frame_fetched();
        self.frames.send_replace(Some(SessionFrame {
            session_gen: self.session_gen,
            payload: payload.clone(),
        }));
        if publish_sample && let Some(samples) = &self.samples {
            let _ = samples.publish_for_session(self.session_gen, payload);
        }
    }

    fn latest_frame(&self) -> Result<SnapshotPayload, SnapshotError> {
        let slot = self.frames.borrow();
        let Some(entry) = slot.as_ref() else {
            return Err(SnapshotError);
        };
        // Never serve a snapshot whose dimensions disagree with the currently published source
        // format (or exceed the 100 MP header pixel cap): during a live resolution change, reject
        // until the pipeline publishes the new format. An unreadable JPEG header is not a size.
        let published = *self.format.read().unwrap_or_else(PoisonError::into_inner);
        let mismatch = match &entry.payload {
            FramePayload::Jpeg { bytes, .. } => match jpeg_dimensions_within_cap(bytes) {
                Ok(Some(actual)) => {
                    published.is_some_and(|published| actual != published.source_dims)
                }
                Ok(None) => false,
                Err(SnapshotError) => true,
            },
            raw => published.is_some_and(|published| raw.dimensions() != published.source_dims),
        };
        if mismatch {
            tracing::warn!(event = "snapshot_size_mismatch");
            return Err(SnapshotError);
        }
        Ok(SnapshotPayload::Live(entry.payload.clone()))
    }

    /// Serve a snapshot from the slot, or fetch a fresh live-view frame when stale according to
    /// `policy`.
    async fn live_snapshot<S: CameraSession>(
        &mut self, session: &mut S, last_frame: &mut tokio::time::Instant,
        next_idle_sample: &mut tokio::time::Instant, idle_parked: &mut bool,
        policy: SnapshotPolicy,
    ) -> Result<Result<SnapshotPayload, SnapshotError>, CameraError> {
        if last_frame.elapsed() > SNAPSHOT_MAX_AGE {
            match policy {
                SnapshotPolicy::RefreshStaleLiveView => {
                    *idle_parked = false;
                    self.refresh(session, last_frame, true).await?;
                    *next_idle_sample = *last_frame + self.idle_sample_interval;
                }
                SnapshotPolicy::RefreshIdleLiveViewDirect => {
                    *idle_parked = false;
                    let frame = session.next_frame().await?;
                    let frame = match validate_direct_snapshot(frame) {
                        Ok(frame) => frame,
                        Err(err) => return Ok(Err(err)),
                    };
                    self.record_sample_only(&frame, next_idle_sample);
                    return Ok(Ok(SnapshotPayload::Live(frame)));
                }
                SnapshotPolicy::ServeCachedStill => {}
            }
        }
        Ok(self.latest_frame())
    }

    /// Answer one snapshot request according to the configured mode, falling back to live view
    /// when a full-resolution still fails non-fatally.
    async fn snapshot<S: CameraSession>(
        &mut self, session: &mut S, last_frame: &mut tokio::time::Instant,
        next_idle_sample: &mut tokio::time::Instant, idle_parked: &mut bool,
        policy: SnapshotPolicy,
    ) -> Result<Result<SnapshotPayload, SnapshotError>, CameraError> {
        if !self.still_snapshots.load(Ordering::Relaxed) {
            return self
                .live_snapshot(session, last_frame, next_idle_sample, idle_parked, policy)
                .await;
        }
        match Self::still(session).await? {
            Ok(jpeg) => Ok(Ok(jpeg)),
            Err(SnapshotError) if *self.stop.borrow() => Ok(Err(SnapshotError)),
            Err(SnapshotError) => {
                tracing::warn!(event = "snapshot_still_fallback");
                self.counters.snapshot_fallback();
                self.live_snapshot(session, last_frame, next_idle_sample, idle_parked, policy)
                    .await
            }
        }
    }

    /// Capture one still. Only failures that provably left the shutter released keep the
    /// session: no remote capture support (nothing was pressed), a non-fatal refusal or busy
    /// response whose shutter release succeeded, and no image before the wait budget (the release
    /// already succeeded, e.g. an AF miss or Movie mode). Every other error ends the session and
    /// its close cleans up. A RAW or malformed object after a clean capture also returns
    /// `Ok(Err(SnapshotError))` so [`Self::snapshot`] can fall back to live view.
    async fn still<S: CameraSession>(
        session: &mut S,
    ) -> Result<Result<SnapshotPayload, SnapshotError>, CameraError> {
        match session.capture_still().await {
            Ok(image) => Ok(snapshot_image(image).map(SnapshotPayload::Encoded)),
            Err(error) if error.is_non_fatal_still() => {
                tracing::warn!(event = "snapshot_still_failed");
                Ok(Err(SnapshotError))
            }
            Err(error) => Err(error),
        }
    }
}

async fn handle_event_still<S: CameraSession>(
    session: &mut S, actor: &mut EventStillActor, session_gen: u64, clock: fn() -> Instant,
    counters: &Counters, trigger: EventStillTrigger,
) -> Result<(), CameraError> {
    if trigger.session_gen != session_gen {
        counters.event_still_skipped();
        tracing::debug!(event = "event_still_skipped_stale");
        return Ok(());
    }
    let now = clock();
    if actor.cooldown.is_cooling_down(now) {
        counters.event_still_skipped();
        tracing::debug!(event = "event_still_skipped_cooldown");
        return Ok(());
    }
    actor.cooldown.record_attempt(now);
    let guard = actor.store.begin_capture();
    match session.capture_still().await {
        Ok(image) => match validate_event_still(image) {
            Ok((jpeg, width, height)) => {
                let captured_utc_ms = current_utc_ms();
                let bytes = jpeg.len();
                guard.finish_success(EventStill {
                    event_id: trigger.event_id.clone(),
                    class: trigger.class,
                    confidence: trigger.confidence,
                    captured_utc_ms,
                    width,
                    height,
                    jpeg,
                });
                counters.event_still_captured();
                tracing::info!(event = "event_still_captured", width, height, bytes);
                if let Some(mqtt) = &actor.mqtt
                    && !mqtt.try_publish_still(MqttEventStill {
                        event_id: trigger.event_id,
                        class: trigger.class,
                        confidence: trigger.confidence,
                        captured_utc_ms,
                        width,
                        height,
                        bytes,
                        snapshot_path: crate::onvif::media::EVENT_SNAPSHOT_PATH.to_owned(),
                    })
                {
                    counters.event_dropped();
                }
                Ok(())
            }
            Err(error) => {
                drop(guard);
                counters.event_still_failed();
                tracing::warn!(event = "event_still_rejected", reason = error.reason());
                Ok(())
            }
        },
        Err(error) => {
            drop(guard);
            counters.event_still_failed();
            tracing::warn!(event = "event_still_failed");
            if error.is_non_fatal_still() {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}
