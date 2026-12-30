//! The Sony driver's error type.
//!
//! Sony diagnostics never format session-supplied text or response parameters.
//!
//! References:
//! - libgphoto2 `camlibs/ptp2/library.c`, `ptp.c` (Sony sections)
//! - `watsonmw/alphawire` `src/aw/aw-control.c`
//! - `docs/architecture.md`

use std::fmt;
use std::time::Duration;

use thiserror::Error;

use super::protocol::Protocol;
use crate::ptp::session::SessionError;
use crate::ptp::{CodecError, DevicePropCode};

/// Why a live-view object could not be turned into a JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LiveViewError {
    /// The live-view object exceeds the maximum response size.
    #[error("live-view object of '{len}' bytes exceeds limit of '{limit}'")]
    TooLarge {
        /// Actual byte length of the live-view object.
        len: usize,
        /// Maximum permitted live-view object size in bytes.
        limit: usize,
    },
    /// The object is shorter than the Sony header.
    #[error("live-view object of '{0}' bytes is shorter than its header")]
    Truncated(usize),
    /// The header places a payload block inside the header itself.
    #[error("live-view payload offset '{0}' lies inside the header")]
    OffsetInsideHeader(u32),
    /// The header places a payload block partly or wholly outside the object.
    #[error(
        "live-view payload at offset '{offset}' with size '{size}' exceeds the object of '{len}' bytes"
    )]
    OutOfBounds {
        /// Announced payload offset.
        offset: u32,
        /// Announced payload size.
        size: u32,
        /// Size of the whole object.
        len: usize,
    },
    /// The payload does not start with the JPEG start-of-image marker.
    #[error("live-view payload is not a JPEG")]
    NotJpeg,
}

/// Why a Sony operation failed.
#[derive(Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SonyError {
    /// The underlying PTP session or transport failed. Match on the inner error for typed
    /// handling; its details are not safe to log and are not exposed by `Error::source`.
    #[error("PTP session failure: {}", .0.static_category())]
    Session(SessionError),
    /// A payload from the camera could not be decoded, or a value could not be encoded.
    #[error("malformed payload: {0}")]
    Codec(#[from] CodecError),
    /// The camera does not advertise the Sony SDIO extension. It is probably not in PC Remote
    /// mode.
    #[error("camera does not advertise the Sony SDIO extension; is it in PC Remote mode?")]
    SdioUnsupported,
    /// The camera answered `SDIOGetExtDeviceInfo` with a protocol generation this driver
    /// cannot speak.
    #[error("unsupported Sony protocol version '{0}'")]
    UnsupportedProtocol(u16),
    /// The camera refused the requested protocol generation, and the older one too.
    #[error(
        "camera refused protocol '{requested:?}' ({requested_error}) and then '{fallback:?}' ({fallback_error})"
    )]
    ProtocolRefused {
        /// The generation requested first.
        requested: Protocol,
        /// Why it failed.
        requested_error: Box<SonyError>,
        /// The older generation requested second.
        fallback: Protocol,
        /// Why that failed.
        fallback_error: Box<SonyError>,
    },
    /// `SDIOGetExtDeviceInfo` kept answering empty or busy.
    #[error("extended device info unavailable after '{attempts}' attempts")]
    ExtInfoUnavailable {
        /// Attempts made.
        attempts: u32,
    },
    /// The property is not in the camera's property table.
    #[error("unknown property '{0}'")]
    UnknownProperty(DevicePropCode),
    /// The property is read-only.
    #[error("property '{0}' is read-only")]
    NotWritable(DevicePropCode),
    /// The property does not allow the requested value in the current camera mode.
    ///
    /// Returned by form-validated controls such as
    /// [`SonyCamera::set_silent_shooting`](super::SonyCamera::set_silent_shooting) (via
    /// [`SonyForm::allows_set`](super::SonyForm::allows_set)); generic
    /// [`SonyCamera::set_property`](super::SonyCamera::set_property) checks writability and
    /// datatype without inspecting form constraints (see
    /// [`PropertyTable::host_priority_value`](super::PropertyTable::host_priority_value) for
    /// handshake priority-mode checks).
    #[error("property '{code}' does not allow the requested value in the current mode")]
    ValueNotAllowed {
        /// The property.
        code: DevicePropCode,
    },
    /// The property refresh did not confirm the requested silent-shooting state.
    #[error("camera did not confirm the requested silent-shooting state")]
    SilentStateUnconfirmed,
    /// The value's datatype is not the property's.
    #[error("property '{code}' has datatype '{expected:#06x}', not '{actual:#06x}'")]
    TypeMismatch {
        /// The property.
        code: DevicePropCode,
        /// Datatype code the property has.
        expected: u16,
        /// Datatype code of the supplied value.
        actual: u16,
    },
    /// The camera does not list the control.
    #[error("unsupported control '{0}'")]
    UnsupportedControl(DevicePropCode),
    /// The camera cannot provide live view.
    #[error("camera does not support live view")]
    LiveViewUnsupported,
    /// The camera cannot capture stills remotely.
    #[error("camera does not support remote still capture")]
    CaptureUnsupported,
    /// Live view did not become ready in time.
    #[error("live view is not ready")]
    LiveViewNotReady,
    /// The live-view object was malformed.
    #[error("malformed live-view frame: {0}")]
    LiveView(#[from] LiveViewError),
    /// No captured image arrived in time.
    #[error("no captured image arrived within '{timeout:?}'")]
    CaptureTimeout {
        /// How long the wait lasted.
        timeout: Duration,
    },
    /// The camera refused still capture while leaving the shutter released (for example Movie
    /// mode or device busy).
    #[error("camera refused still capture during '{operation}' with response '{code:#06x}'")]
    CaptureRefused {
        /// Capture phase that was refused (for example `"settle_memory"` or `"press_and_hold"`).
        operation: &'static str,
        /// Raw PTP response code returned by the camera.
        code: u16,
    },
}

impl fmt::Debug for SonyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SonyError({self})")
    }
}

impl From<SessionError> for SonyError {
    fn from(err: SessionError) -> Self {
        Self::Session(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::{ContainerError, ContainerKind};
    use crate::transport::TransportError;

    #[test]
    fn live_view_too_large_formats_length_and_limit() {
        let err = LiveViewError::TooLarge { len: 9, limit: 8 };
        assert_eq!(
            err.to_string(),
            "live-view object of '9' bytes exceeds limit of '8'"
        );
        assert_eq!(
            SonyError::from(err).to_string(),
            "malformed live-view frame: live-view object of '9' bytes exceeds limit of '8'"
        );
    }

    #[test]
    fn session_diagnostics_are_static_categories_but_keep_typed_errors() {
        const SENTINEL: &str = "PRIVATE-SONY-SERIAL-SENTINEL";
        let cases = [
            (TransportError::Stall.into(), "endpoint stalled"),
            (TransportError::Timeout.into(), "transport timed out"),
            (TransportError::Disconnected.into(), "camera disconnected"),
            (
                TransportError::Other(SENTINEL.into()).into(),
                "transport error",
            ),
            (
                SessionError::Unrecoverable(TransportError::Other(SENTINEL.into())),
                "transport recovery failed",
            ),
            (
                ContainerError::TruncatedHeader(0).into(),
                "malformed container",
            ),
            (
                SessionError::Response {
                    code: 0x2019,
                    params: vec![987_654_321],
                },
                "camera refused operation",
            ),
            (
                SessionError::UnexpectedContainer {
                    expected: SENTINEL,
                    actual: ContainerKind::Data,
                },
                "unexpected container",
            ),
            (
                SessionError::TransactionMismatch {
                    expected: 0,
                    actual: 1,
                },
                "transaction mismatch",
            ),
            (
                SessionError::UnsupportedLength,
                "unsupported container length",
            ),
            (
                SessionError::DeadlineExceeded(Duration::ZERO),
                "transaction deadline exceeded",
            ),
            (
                SessionError::DataTooLarge {
                    announced: 2,
                    limit: 1,
                },
                "data phase too large",
            ),
            (
                SessionError::BoundedReceiveUnsupported,
                "bounded receive unsupported",
            ),
            (SessionError::TooManyEmptyReads, "too many empty reads"),
            (SessionError::NotOpen, "session not open"),
            (SessionError::AlreadyOpen, "session already open"),
            #[cfg(feature = "macos-icc")]
            (
                crate::transport::icc::IccError::Permission.into(),
                "ImageCaptureCore session error",
            ),
        ];
        for (inner, category) in cases {
            let err = SonyError::from(inner.clone());
            let display = format!("PTP session failure: {category}");
            let debug = format!("SonyError({display})");
            assert_eq!(err.to_string(), display);
            assert_eq!(format!("{err:?}"), debug);
            assert_eq!(format!("{err:#?}"), debug);
            assert!(std::error::Error::source(&err).is_none());
            assert!(matches!(err, SonyError::Session(retained) if retained == inner));
        }

        let inner_other = SessionError::from(TransportError::Other(SENTINEL.into()));
        let refused = SonyError::ProtocolRefused {
            requested: Protocol::V300,
            requested_error: Box::new(SonyError::from(inner_other)),
            fallback: Protocol::V200,
            fallback_error: Box::new(SonyError::from(SessionError::Response {
                code: 0x2019,
                params: vec![987_654_321],
            })),
        };
        let expected = concat!(
            "camera refused protocol 'V300' (PTP session failure: transport error) ",
            "and then 'V200' (PTP session failure: camera refused operation)",
        );
        let expected_debug = format!("SonyError({expected})");
        assert_eq!(refused.to_string(), expected);
        assert_eq!(format!("{refused:?}"), expected_debug);
        assert_eq!(format!("{refused:#?}"), expected_debug);
        assert!(!refused.to_string().contains(SENTINEL));
        assert!(!format!("{refused:?}").contains(SENTINEL));
        assert!(std::error::Error::source(&refused).is_none());
    }
}
