//! Backend-agnostic camera source and session seam for [`Supervisor`](super::Supervisor) and
//! CLI diagnostics.
//!
//! Each backend (Sony PTP/USB, Sony ICC, simulator, or Linux V4L2) implements
//! [`CameraSource`] and [`CameraSession`], keeping per-frame I/O monomorphized with zero boxing
//! and enforcing scoped session cleanup through [`CameraSource::run_session`].
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract
//! - `docs/architecture.md`, Sony driver contract

use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

use thiserror::Error;

use super::OpenError;
use crate::media::FramePayload;
use crate::onvif::imaging::{ImagingError, ImagingOptions, ImagingSettings, ImagingStatus};
use crate::onvif::ptz::{
    PtzCapabilities, PtzError, PtzPosition, PtzPreset, PtzSpeed, PtzStatus, PtzTranslation,
    PtzVelocity,
};
use crate::ptp::session::{SessionCategory, SessionError, code as session_code};
use crate::sony::{Battery, Capabilities, SonyError};

/// High-level capabilities advertised by an open [`CameraSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SourceCapabilities {
    /// Whether the session can produce live-view video frames.
    pub live_view: bool,
    /// Whether the session supports full-resolution still capture.
    pub still_capture: bool,
    /// Whether the session exposes battery and power telemetry.
    pub telemetry: bool,
}

/// Camera control capabilities (`PTZ` and `Imaging`) advertised by an open [`CameraSession`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ControlCapabilities {
    /// Supported ONVIF PTZ capabilities when PTZ control is available.
    pub ptz: Option<PtzCapabilities>,
    /// Supported ONVIF imaging options when imaging controls are available.
    pub imaging: Option<ImagingOptions>,
}

/// A captured full-resolution still image and its format identifier (PTP `0x3801` for EXIF/JPEG).
///
/// `Debug` prints the format code and byte length without exposing image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct StillObject {
    /// Object format identifier (`0x3801` for EXIF/JPEG).
    pub object_format: u16,
    /// Raw encoded object bytes.
    pub data: Vec<u8>,
}

impl fmt::Debug for StillObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StillObject")
            .field(
                "object_format",
                &format_args!("0x{:04x}", self.object_format),
            )
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// Typed failure from a [`CameraSource`] or [`CameraSession`].
///
/// Display messages are sanitized categories and never interpolate device serials, credentials,
/// or untrusted operating-system strings.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CameraError {
    /// The source does not support full-resolution still capture (non-fatal).
    #[error("still capture unsupported by camera source")]
    StillUnsupported,
    /// The camera refused still capture while leaving the session healthy (non-fatal).
    #[error("still capture refused during {operation} (0x{code:04x})")]
    StillRefused {
        /// Stage that refused the still capture.
        operation: &'static str,
        /// Device status or response code.
        code: u16,
    },
    /// Still capture timed out while leaving the session healthy (non-fatal).
    #[error("still capture timed out after {waited:?}")]
    StillTimeout {
        /// How long the capture waited.
        waited: Duration,
    },
    /// Still capture returned an empty or invalid frame while leaving the session healthy
    /// (non-fatal).
    #[error("still capture returned invalid frame: {0}")]
    StillInvalid(&'static str),
    /// The camera disconnected or disappeared.
    #[error("camera disconnected")]
    Disconnected,
    /// The camera stopped answering before the operation deadline.
    #[error("camera timed out")]
    Timeout,
    /// The camera is busy or held by another consumer.
    #[error("camera busy")]
    Busy,
    /// Camera access is restricted by OS permissions.
    #[error("camera permission denied")]
    Permission,
    /// The camera reported a protocol or format negotiation error (sanitized category).
    #[error("camera protocol error: {0}")]
    Protocol(&'static str),
    /// The underlying transport or capture stream failed (sanitized category).
    #[error("camera transport error: {0}")]
    Transport(&'static str),
    /// A Sony PTP/SDIO driver error.
    #[error(transparent)]
    Sony(SonyError),
}

impl CameraError {
    /// Whether this error came from a still capture that left the session healthy so the caller
    /// may continue serving live view without reconnecting.
    #[must_use]
    pub const fn is_non_fatal_still(&self) -> bool {
        matches!(
            self,
            Self::StillUnsupported
                | Self::StillRefused { .. }
                | Self::StillTimeout { .. }
                | Self::StillInvalid(_)
        )
    }

    /// Whether this error indicates the attached device refused the backend handshake (for
    /// example a non-Sony body or a Sony body outside PC Remote mode).
    #[must_use]
    pub const fn is_handshake_refusal(&self) -> bool {
        matches!(self, Self::Sony(SonyError::SdioUnsupported))
    }

    /// Static sanitized `snake_case` failure reason for structured logging.
    ///
    /// Never interpolates nested transport, protocol, or device strings.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::StillUnsupported => "still_unsupported",
            Self::StillRefused { .. } => "still_refused",
            Self::StillTimeout { .. } => "still_timeout",
            Self::StillInvalid(_) => "still_invalid",
            Self::Disconnected => "disconnected",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::Permission => "permission",
            Self::Protocol(_) => "protocol",
            Self::Transport(_) => "transport",
            Self::Sony(error) => match error {
                SonyError::Session(error) => sony_session_reason(error),
                SonyError::Codec(_) => "sony_codec",
                SonyError::SdioUnsupported => "sony_sdio_unsupported",
                SonyError::UnsupportedProtocol(_) => "sony_unsupported_protocol",
                SonyError::ProtocolRefused { .. } => "sony_protocol_refused",
                SonyError::ExtInfoUnavailable { .. } => "sony_ext_info_unavailable",
                SonyError::UnknownProperty(_) => "sony_unknown_property",
                SonyError::NotWritable(_) => "sony_not_writable",
                SonyError::ValueNotAllowed { .. } => "sony_value_not_allowed",
                SonyError::SilentStateUnconfirmed => "sony_silent_state_unconfirmed",
                SonyError::TypeMismatch { .. } => "sony_type_mismatch",
                SonyError::UnsupportedControl(_) => "sony_unsupported_control",
                SonyError::LiveViewUnsupported => "sony_live_view_unsupported",
                SonyError::CaptureUnsupported => "sony_capture_unsupported",
                SonyError::LiveViewNotReady => "sony_live_view_not_ready",
                SonyError::LiveView(_) => "sony_live_view",
                SonyError::CaptureTimeout { .. } => "sony_capture_timeout",
                SonyError::CaptureRefused { .. } => "sony_capture_refused",
            },
        }
    }
}

/// Map a driver `CaptureRefused` status to a non-fatal [`CameraError::StillRefused`], keeping
/// fatal PTP session responses (`0x2003` / `0x2004`) as [`CameraError::Protocol`].
#[must_use]
pub(crate) const fn map_capture_refused(operation: &'static str, code: u16) -> CameraError {
    match code {
        session_code::SESSION_NOT_OPEN | session_code::INVALID_TRANSACTION_ID => {
            CameraError::Protocol("fatal session response")
        }
        code => CameraError::StillRefused { operation, code },
    }
}

impl From<SonyError> for CameraError {
    fn from(error: SonyError) -> Self {
        match error {
            SonyError::CaptureUnsupported => Self::StillUnsupported,
            SonyError::CaptureRefused { operation, code } => map_capture_refused(operation, code),
            SonyError::CaptureTimeout { timeout } => Self::StillTimeout { waited: timeout },
            other => Self::Sony(other),
        }
    }
}

/// Map a [`SessionError`] to a sanitized [`CameraError`].
#[must_use]
pub(crate) fn map_session_error(err: &SessionError) -> CameraError {
    match err.classify() {
        SessionCategory::Disconnected => CameraError::Disconnected,
        SessionCategory::Timeout => CameraError::Timeout,
        SessionCategory::Busy => CameraError::Busy,
        SessionCategory::Stall | SessionCategory::Transport => {
            CameraError::Transport("PTP transport error")
        }
        #[cfg(feature = "macos-icc")]
        SessionCategory::Icc(_) => CameraError::Transport("ICC session error"),
        SessionCategory::Response | SessionCategory::Framing | SessionCategory::State => {
            CameraError::Protocol("PTP protocol or session error")
        }
    }
}

/// Static sanitized `snake_case` failure reason for a [`SessionError`].
const fn sony_session_reason(error: &SessionError) -> &'static str {
    match error.classify() {
        SessionCategory::Disconnected => "sony_session_disconnected",
        SessionCategory::Timeout => "sony_session_timeout",
        SessionCategory::Stall => "sony_session_stall",
        SessionCategory::Transport => "sony_session_transport",
        SessionCategory::Busy => "sony_session_busy",
        SessionCategory::Response => "sony_session_response",
        SessionCategory::Framing => "sony_session_framing",
        SessionCategory::State => "sony_session_state",
        #[cfg(feature = "macos-icc")]
        SessionCategory::Icc(_) => "sony_session_icc",
    }
}

/// Sanitized summary of an opened [`CameraSession`] for `probe` and `doctor` diagnostics.
///
/// Never carries device serials, host identifiers, or raw image bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSummary {
    /// Static protocol identifier (for example `"V200"`, `"V300"`, or `"V4L2"`).
    pub protocol_label: &'static str,
    /// High-level capabilities reported by the session.
    pub capabilities: SourceCapabilities,
    /// Battery and power telemetry, when supported and available.
    pub battery: Option<Battery>,
    /// Optional sanitized negotiated capture format (for example `"1920x1080 MJPG @ 30fps"`).
    pub negotiated_format: Option<String>,
}

/// An open, single-owner camera session driven by [`Supervisor`](super::Supervisor) or CLI
/// diagnostics.
pub trait CameraSession: Send {
    /// Capabilities advertised by this session.
    fn capabilities(&self) -> SourceCapabilities;

    /// Most recent battery and power telemetry, if this source reports it.
    fn telemetry(&self) -> Option<Battery> {
        None
    }

    /// Wait until the session is ready to produce frames and telemetry.
    ///
    /// Sources ready immediately on open inherit the default no-op.
    fn wait_ready(&mut self) -> impl Future<Output = Result<(), CameraError>> + Send {
        std::future::ready(Ok(()))
    }

    /// Fetch the next live-view frame payload (JPEG or raw pixels).
    fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send;

    /// Park or drain the session while no stream subscriber is active.
    ///
    /// Returning `Ok(())` indicates one-shot idle parking completed for the current idle period
    /// (for example stopping a capture stream until demand resumes). Staying pending keeps
    /// draining or waiting until cancelled by demand, snapshot, telemetry, or shutdown; returning
    /// `Err(_)` ends the session and triggers reconnect.
    fn park_idle(&mut self) -> impl Future<Output = Result<(), CameraError>> + Send {
        std::future::pending()
    }

    /// Capture one full-resolution still image.
    ///
    /// Sources without still capture inherit [`CameraError::StillUnsupported`].
    fn capture_still(&mut self) -> impl Future<Output = Result<StillObject, CameraError>> + Send {
        std::future::ready(Err(CameraError::StillUnsupported))
    }

    /// Poll asynchronous device events and refresh telemetry.
    ///
    /// Returns `true` when a device state change warrants re-probing full-resolution still
    /// capture after a live-view fallback.
    fn poll_events(&mut self) -> impl Future<Output = Result<bool, CameraError>> + Send {
        std::future::ready(Ok(false))
    }

    /// Sanitized diagnostic summary for `probe` and `doctor`.
    fn probe_summary(&self) -> ProbeSummary;

    /// Optional Sony-specific capability details for legacy `probe` and `doctor` output.
    fn sony_capabilities(&self) -> Option<Capabilities> {
        None
    }

    /// Control capabilities (`PTZ` and `Imaging`) advertised by this session.
    ///
    /// Backends without camera control inherit [`ControlCapabilities::default`] (both disabled).
    fn control_capabilities(&self) -> ControlCapabilities {
        ControlCapabilities::default()
    }

    /// Query supported ONVIF imaging options from the camera.
    fn imaging_options(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingOptions, ImagingError>, CameraError>> + Send
    {
        std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
            field: "ImagingOptions",
        })))
    }

    /// Read current ONVIF imaging settings from the camera.
    fn imaging_settings(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingSettings, ImagingError>, CameraError>> + Send
    {
        std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
            field: "ImagingSettings",
        })))
    }

    /// Apply a validated ONVIF imaging settings update to the camera.
    fn set_imaging_settings(
        &mut self, _settings: &ImagingSettings, _force_persistence: bool,
    ) -> impl Future<Output = Result<Result<(), ImagingError>, CameraError>> + Send {
        std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
            field: "ImagingSettings",
        })))
    }

    /// Query current ONVIF imaging status (such as autofocus movement state).
    fn imaging_status(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingStatus, ImagingError>, CameraError>> + Send {
        std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
            field: "Status",
        })))
    }

    /// Query current ONVIF PTZ status.
    fn ptz_status(
        &mut self,
    ) -> impl Future<Output = Result<Result<PtzStatus, PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Execute an ONVIF PTZ absolute move.
    fn ptz_absolute_move(
        &mut self, _position: PtzPosition, _speed: Option<PtzSpeed>,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Execute an ONVIF PTZ relative move.
    fn ptz_relative_move(
        &mut self, _translation: PtzTranslation, _speed: Option<PtzSpeed>,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Execute an ONVIF PTZ continuous move.
    fn ptz_continuous_move(
        &mut self, _velocity: PtzVelocity, _timeout: Option<Duration>,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Stop active ONVIF PTZ movement.
    fn ptz_stop(
        &mut self, _pan_tilt: bool, _zoom: bool,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// List stored PTZ presets.
    fn ptz_presets(
        &mut self,
    ) -> impl Future<Output = Result<Result<Vec<PtzPreset>, PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Store or update a PTZ preset at the current position and return its token.
    fn ptz_set_preset(
        &mut self, _name: Option<&str>, _token: Option<&str>,
    ) -> impl Future<Output = Result<Result<String, PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Move to the stored PTZ preset identified by `preset_token`.
    fn ptz_goto_preset(
        &mut self, _preset_token: &str, _speed: Option<PtzSpeed>,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }

    /// Delete the stored PTZ preset identified by `preset_token`.
    fn ptz_remove_preset(
        &mut self, _preset_token: &str,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(Err(PtzError::Unsupported)))
    }
}

/// Asynchronous body executed inside [`CameraSource::run_session`].
///
/// Guarantees a `Send` future on stable Rust without boxing per session.
pub trait SessionBody<S: CameraSession, R>: Send {
    /// Execute against the open `session`.
    fn run(self, session: &mut S) -> impl Future<Output = Result<R, CameraError>> + Send;
}

/// A camera backend factory owning discovery, scoped session lifecycle, handle disposal, and
/// reconnect pacing.
pub trait CameraSource: Send {
    /// Acquired device or transport handle before a session is opened.
    type Camera: Send;
    /// Active camera session executing inside [`Self::run_session`].
    type Session: CameraSession + Send;

    /// Find and open the selected camera handle, or return `Ok(None)` when absent.
    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send;

    /// Open a session on `camera`, run `body`, and close the session on every exit path before
    /// returning the recovered handle. The body's error wins over a close error.
    fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, clock: fn() -> Instant, body: B,
    ) -> impl Future<Output = (Self::Camera, Result<R, CameraError>)> + Send;

    /// Dispose of a closed or disconnected camera handle.
    fn release(&mut self, camera: Self::Camera) -> impl Future<Output = ()> + Send;

    /// Wait before the next connection attempt (injectable for deterministic reconnect tests).
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send;

    /// Optional override delay after a handshake refusal (for example a non-Sony device or a
    /// Sony body outside PC Remote mode). `None` keeps the ordinary backoff.
    fn refusal_delay(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportError;

    struct DefaultSession;

    impl CameraSession for DefaultSession {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities {
                live_view: true,
                still_capture: false,
                telemetry: false,
            }
        }

        fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
            std::future::ready(Err(CameraError::Disconnected))
        }

        fn probe_summary(&self) -> ProbeSummary {
            ProbeSummary {
                protocol_label: "default",
                capabilities: self.capabilities(),
                battery: None,
                negotiated_format: None,
            }
        }
    }

    #[tokio::test]
    async fn camera_session_control_defaults_fail_closed() {
        let mut session = DefaultSession;
        assert!(session.capabilities().live_view);
        assert!(session.next_frame().await.is_err());
        assert_eq!(session.probe_summary().protocol_label, "default");
        assert_eq!(
            session.control_capabilities(),
            ControlCapabilities::default()
        );
        assert!(session.imaging_options().await.unwrap().is_err());
        assert!(session.imaging_settings().await.unwrap().is_err());
        assert!(
            session
                .set_imaging_settings(&ImagingSettings::default(), false)
                .await
                .unwrap()
                .is_err()
        );
        assert!(session.imaging_status().await.unwrap().is_err());
        assert_eq!(
            session.ptz_status().await.unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session
                .ptz_absolute_move(PtzPosition::default(), None)
                .await
                .unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await
                .unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session
                .ptz_continuous_move(PtzVelocity::default(), None)
                .await
                .unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session.ptz_stop(true, true).await.unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session.ptz_presets().await.unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session.ptz_set_preset(None, None).await.unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session.ptz_goto_preset("p1", None).await.unwrap(),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session.ptz_remove_preset("p1").await.unwrap(),
            Err(PtzError::Unsupported)
        );
    }

    #[test]
    fn map_capture_refused_and_sony_from_keep_fatal_session_codes_fatal() {
        for fatal in [
            session_code::SESSION_NOT_OPEN,
            session_code::INVALID_TRANSACTION_ID,
        ] {
            assert!(matches!(
                CameraError::from(SonyError::CaptureRefused {
                    operation: "press_and_hold",
                    code: fatal,
                }),
                CameraError::Protocol("fatal session response")
            ));
        }
        assert!(matches!(
            CameraError::from(SonyError::CaptureRefused {
                operation: "press_and_hold",
                code: 0x200F,
            }),
            CameraError::StillRefused {
                operation: "press_and_hold",
                code: 0x200F,
            }
        ));
    }

    #[test]
    fn camera_error_reason_maps_source_variants_without_leaking_payloads() {
        let cases = [
            (CameraError::StillUnsupported, "still_unsupported"),
            (
                CameraError::StillRefused {
                    operation: "sentinel-op",
                    code: 0x2019,
                },
                "still_refused",
            ),
            (
                CameraError::StillTimeout {
                    waited: Duration::from_secs(1),
                },
                "still_timeout",
            ),
            (
                CameraError::StillInvalid("sentinel-invalid"),
                "still_invalid",
            ),
            (CameraError::Disconnected, "disconnected"),
            (CameraError::Timeout, "timeout"),
            (CameraError::Busy, "busy"),
            (CameraError::Permission, "permission"),
            (
                CameraError::Protocol("sentinel-untrusted-protocol"),
                "protocol",
            ),
            (
                CameraError::Transport("sentinel-untrusted-transport"),
                "transport",
            ),
        ];
        for (error, expected) in cases {
            let reason = error.reason();
            assert_eq!(reason, expected);
            assert!(!reason.contains("sentinel"), "{reason}");
        }
    }

    #[test]
    fn camera_error_reason_maps_sony_variants_without_leaking_payloads() {
        use crate::ptp::session::SessionError;
        use crate::ptp::{CodecError, DevicePropCode};
        use crate::sony::{LiveViewError, Protocol};

        let prop = DevicePropCode(0x5005);
        let cases = [
            (
                SonyError::Session(SessionError::UnsupportedLength),
                "sony_session_framing",
            ),
            (SonyError::Codec(CodecError::InvalidUtf16), "sony_codec"),
            (SonyError::SdioUnsupported, "sony_sdio_unsupported"),
            (
                SonyError::UnsupportedProtocol(999),
                "sony_unsupported_protocol",
            ),
            (
                SonyError::ProtocolRefused {
                    requested: Protocol::V300,
                    requested_error: Box::new(SonyError::SdioUnsupported),
                    fallback: Protocol::V200,
                    fallback_error: Box::new(SonyError::LiveViewNotReady),
                },
                "sony_protocol_refused",
            ),
            (
                SonyError::ExtInfoUnavailable { attempts: 3 },
                "sony_ext_info_unavailable",
            ),
            (SonyError::UnknownProperty(prop), "sony_unknown_property"),
            (SonyError::NotWritable(prop), "sony_not_writable"),
            (
                SonyError::ValueNotAllowed { code: prop },
                "sony_value_not_allowed",
            ),
            (
                SonyError::SilentStateUnconfirmed,
                "sony_silent_state_unconfirmed",
            ),
            (
                SonyError::TypeMismatch {
                    code: prop,
                    expected: 1,
                    actual: 2,
                },
                "sony_type_mismatch",
            ),
            (
                SonyError::UnsupportedControl(prop),
                "sony_unsupported_control",
            ),
            (SonyError::LiveViewUnsupported, "sony_live_view_unsupported"),
            (SonyError::CaptureUnsupported, "sony_capture_unsupported"),
            (SonyError::LiveViewNotReady, "sony_live_view_not_ready"),
            (
                SonyError::LiveView(LiveViewError::NotJpeg),
                "sony_live_view",
            ),
            (
                SonyError::CaptureTimeout {
                    timeout: Duration::from_secs(2),
                },
                "sony_capture_timeout",
            ),
            (
                SonyError::CaptureRefused {
                    operation: "sentinel-op",
                    code: 0x200f,
                },
                "sony_capture_refused",
            ),
        ];
        for (error, expected) in cases {
            let reason = CameraError::Sony(error).reason();
            assert_eq!(reason, expected);
            assert!(!reason.contains("sentinel"), "{reason}");
        }
    }

    fn session_error_cases() -> Vec<(SessionError, &'static str)> {
        use crate::ptp::{ContainerError, ContainerKind};

        vec![
            (
                SessionError::Transport(TransportError::Disconnected),
                "sony_session_disconnected",
            ),
            (
                SessionError::Unrecoverable(TransportError::Disconnected),
                "sony_session_disconnected",
            ),
            (
                SessionError::Transport(TransportError::Timeout),
                "sony_session_timeout",
            ),
            (
                SessionError::Unrecoverable(TransportError::Timeout),
                "sony_session_timeout",
            ),
            (
                SessionError::DeadlineExceeded(Duration::ZERO),
                "sony_session_timeout",
            ),
            (SessionError::TooManyEmptyReads, "sony_session_timeout"),
            (
                SessionError::Transport(TransportError::Stall),
                "sony_session_stall",
            ),
            (
                SessionError::Unrecoverable(TransportError::Stall),
                "sony_session_stall",
            ),
            (
                SessionError::Transport(TransportError::Other("sentinel-transport".into())),
                "sony_session_transport",
            ),
            (
                SessionError::Unrecoverable(TransportError::Other("sentinel-recovery".into())),
                "sony_session_transport",
            ),
            (
                SessionError::Response {
                    code: session_code::DEVICE_BUSY,
                    params: Vec::new(),
                },
                "sony_session_busy",
            ),
            (
                SessionError::Response {
                    code: session_code::GENERAL_ERROR,
                    params: Vec::new(),
                },
                "sony_session_response",
            ),
            (
                SessionError::Container(ContainerError::TruncatedHeader(4)),
                "sony_session_framing",
            ),
            (
                SessionError::UnexpectedContainer {
                    expected: "response",
                    actual: ContainerKind::Data,
                },
                "sony_session_framing",
            ),
            (
                SessionError::TransactionMismatch {
                    expected: 1,
                    actual: 2,
                },
                "sony_session_framing",
            ),
            (SessionError::UnsupportedLength, "sony_session_framing"),
            (
                SessionError::DataTooLarge {
                    announced: 10,
                    limit: 5,
                },
                "sony_session_framing",
            ),
            (
                SessionError::BoundedReceiveUnsupported,
                "sony_session_state",
            ),
            (SessionError::NotOpen, "sony_session_state"),
            (SessionError::AlreadyOpen, "sony_session_state"),
            #[cfg(feature = "macos-icc")]
            (
                SessionError::Icc(crate::transport::icc::IccError::Permission),
                "sony_session_icc",
            ),
        ]
    }

    #[test]
    fn sony_session_reason_and_map_session_error_cover_every_variant() {
        for (error, expected_reason) in session_error_cases() {
            let reason = CameraError::Sony(SonyError::Session(error.clone())).reason();
            assert_eq!(reason, expected_reason);
            assert!(!reason.contains("sentinel"), "{reason}");

            let mapped = map_session_error(&error);
            match expected_reason {
                "sony_session_disconnected" => {
                    assert!(matches!(mapped, CameraError::Disconnected), "{error:?}");
                }
                "sony_session_timeout" => {
                    assert!(matches!(mapped, CameraError::Timeout), "{error:?}");
                }
                "sony_session_busy" => {
                    assert!(matches!(mapped, CameraError::Busy), "{error:?}");
                }
                "sony_session_stall" | "sony_session_transport" => {
                    assert!(
                        matches!(mapped, CameraError::Transport("PTP transport error")),
                        "{error:?}"
                    );
                }
                #[cfg(feature = "macos-icc")]
                "sony_session_icc" => {
                    assert!(
                        matches!(mapped, CameraError::Transport("ICC session error")),
                        "{error:?}"
                    );
                }
                _ => {
                    assert!(
                        matches!(
                            mapped,
                            CameraError::Protocol("PTP protocol or session error")
                        ),
                        "{error:?}"
                    );
                }
            }
        }
    }
}
