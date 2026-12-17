//! Error types for the Fujifilm PTP driver, property/event parsers, and live-view validator.
//!
//! Fujifilm diagnostics never format session-supplied text or response parameters.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Fujifilm sections)

use std::fmt;
use std::time::Duration;

use thiserror::Error;

use crate::ptp::session::SessionError;
use crate::ptp::{CodecError, ContainerError};
use crate::transport::TransportError;

/// Why a Fujifilm live-view payload was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LiveViewError {
    /// The JPEG or complete response exceeds its byte limit.
    #[error("live-view frame of '{len}' bytes exceeds limit of '{limit}'")]
    TooLarge {
        /// Actual byte length of the frame.
        len: usize,
        /// Configured maximum frame size in bytes.
        limit: usize,
    },
    /// The frame is shorter than the 4-byte minimum (`SOI` + `EOI`).
    #[error("live-view frame of '{0}' bytes is too short to be a JPEG")]
    Truncated(usize),
    /// The frame does not begin with the JPEG start-of-image marker (`0xFF 0xD8`).
    #[error("live-view payload is missing the JPEG SOI marker")]
    MissingSoi,
    /// The frame does not end with the JPEG end-of-image marker (`0xFF 0xD9`).
    #[error("live-view payload is missing the JPEG EOI marker")]
    MissingEoi,
}

/// Why a Fujifilm property payload could not be parsed as a scalar value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum PropParseError {
    /// The property value payload was empty.
    #[error("property value payload is empty")]
    Empty,
    /// The property value byte length or datatype is not a supported 8/16/32-bit scalar.
    #[error("unsupported scalar property byte length '{len}'")]
    UnsupportedLength {
        /// Actual payload byte length.
        len: usize,
    },
    /// A `DevicePropDesc` dataset could not be decoded.
    #[error("malformed PTP property descriptor: {0}")]
    Codec(#[from] CodecError),
}

/// Why a raw Fujifilm PTP event-container stream could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EventParseError {
    /// A container header or payload was malformed.
    #[error("malformed PTP event container: {0}")]
    Container(#[from] ContainerError),
    /// A container in the event buffer had a kind other than `Event`.
    #[error("unexpected PTP container kind in event stream")]
    UnexpectedKind,
    /// The event payload was not a whole number of 32-bit parameter words or exceeded five
    /// parameters.
    #[error("invalid PTP event parameter length '{len}'")]
    InvalidParamLength {
        /// Payload byte length.
        len: usize,
    },
    /// The buffer exceeded [`MAX_EVENT_RECORDS`](super::MAX_EVENT_RECORDS) event containers.
    #[error("event stream exceeded maximum of '{limit}' records")]
    TooManyRecords {
        /// Maximum permitted event containers per parse call.
        limit: usize,
    },
}

/// Why a Fujifilm PTP operation failed.
#[derive(Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum FujifilmError {
    /// The underlying PTP session or transport failed. Match on the inner error for typed
    /// handling; its details are not safe to log and are not exposed by `Error::source`.
    #[error("PTP session failure: {}", session_category(.0))]
    Session(SessionError),
    /// A standard PTP dataset could not be decoded.
    #[error("malformed PTP dataset: {0}")]
    Codec(#[from] CodecError),
    /// A property value or descriptor could not be decoded as a scalar.
    #[error("malformed property payload: {0}")]
    PropParse(#[from] PropParseError),
    /// The camera does not advertise the Fujifilm extension and required PTP operations.
    #[error("camera does not advertise the Fujifilm extension and required PTP operations")]
    Unsupported,
    /// The Microsoft/MTP namespace does not identify a Fujifilm body without USB VID `0x04CB`.
    #[error("cannot verify Fujifilm identity from a Microsoft/MTP extension")]
    IdentityUnverified,
    /// Live view did not become ready within the configured budget.
    #[error("live view is not ready")]
    LiveViewNotReady,
    /// The live-view frame returned by `GetThumb` / `GetObject` was not a valid bounded JPEG.
    #[error("invalid live-view frame: {0}")]
    InvalidFrame(#[from] LiveViewError),
    /// The camera does not advertise `InitiateCapture` (`0x100E`).
    #[error("camera does not support tethered still capture")]
    CaptureUnsupported,
    /// The camera refused capture with a non-fatal PTP response code.
    #[error("camera refused still capture during '{operation}' with code '{code:#06x}'")]
    CaptureRefused {
        /// Phase in which the camera refused capture.
        operation: &'static str,
        /// PTP response code returned by the camera.
        code: u16,
    },
    /// Still capture or SDRAM object availability timed out after the configured budget.
    #[error("still capture timed out after '{timeout:?}'")]
    CaptureTimeout {
        /// Configured capture budget.
        timeout: Duration,
    },
}

impl fmt::Debug for FujifilmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FujifilmError({self})")
    }
}

impl From<SessionError> for FujifilmError {
    fn from(err: SessionError) -> Self {
        Self::Session(err)
    }
}

/// Allowlist static categories without invoking any session or transport formatter.
fn session_category(err: &SessionError) -> &'static str {
    match err {
        SessionError::Transport(TransportError::Stall) => "endpoint stalled",
        SessionError::Transport(TransportError::Timeout) => "transport timed out",
        SessionError::Transport(TransportError::Disconnected) => "camera disconnected",
        SessionError::Transport(TransportError::Other(_)) => "transport error",
        SessionError::Container(_) => "malformed container",
        SessionError::Response { .. } => "camera refused operation",
        SessionError::UnexpectedContainer { .. } => "unexpected container",
        SessionError::TransactionMismatch { .. } => "transaction mismatch",
        SessionError::BoundedReceiveUnsupported => "bounded receive unsupported",
        SessionError::UnsupportedLength => "unsupported container length",
        SessionError::DeadlineExceeded(_) => "transaction deadline exceeded",
        SessionError::DataTooLarge { .. } => "data phase too large",
        SessionError::TooManyEmptyReads => "too many empty reads",
        SessionError::NotOpen => "session not open",
        SessionError::AlreadyOpen => "session already open",
        SessionError::Unrecoverable(_) => "transport recovery failed",
        #[cfg(feature = "macos-icc")]
        SessionError::Icc(_) => "ImageCaptureCore session error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::ContainerKind;

    #[test]
    fn session_diagnostics_are_static_categories_but_keep_typed_errors() {
        const SENTINEL: &str = "PRIVATE-FUJI-SERIAL-SENTINEL";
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
            let err = FujifilmError::from(inner.clone());
            let display = format!("PTP session failure: {category}");
            let debug = format!("FujifilmError({display})");
            assert_eq!(err.to_string(), display);
            assert_eq!(format!("{err:?}"), debug);
            assert_eq!(format!("{err:#?}"), debug);
            assert!(std::error::Error::source(&err).is_none());
            assert!(matches!(err, FujifilmError::Session(retained) if retained == inner));
        }
    }

    #[test]
    fn error_variants_format_cleanly() {
        let errors: Vec<String> = vec![
            LiveViewError::TooLarge { len: 10, limit: 4 }.to_string(),
            LiveViewError::Truncated(2).to_string(),
            LiveViewError::MissingSoi.to_string(),
            LiveViewError::MissingEoi.to_string(),
            PropParseError::Empty.to_string(),
            PropParseError::UnsupportedLength { len: 3 }.to_string(),
            PropParseError::from(CodecError::Truncated {
                needed: 2,
                available: 1,
            })
            .to_string(),
            EventParseError::from(ContainerError::TruncatedHeader(0)).to_string(),
            EventParseError::UnexpectedKind.to_string(),
            EventParseError::InvalidParamLength { len: 3 }.to_string(),
            EventParseError::TooManyRecords { limit: 1024 }.to_string(),
            FujifilmError::from(CodecError::Truncated {
                needed: 2,
                available: 1,
            })
            .to_string(),
            FujifilmError::from(PropParseError::Empty).to_string(),
            FujifilmError::Unsupported.to_string(),
            FujifilmError::IdentityUnverified.to_string(),
            FujifilmError::LiveViewNotReady.to_string(),
            FujifilmError::from(LiveViewError::MissingSoi).to_string(),
            FujifilmError::CaptureUnsupported.to_string(),
            FujifilmError::CaptureRefused {
                operation: "initiate_capture",
                code: 0x200C,
            }
            .to_string(),
            FujifilmError::CaptureTimeout {
                timeout: Duration::from_secs(1),
            }
            .to_string(),
        ];
        assert!(errors.iter().all(|msg| !msg.is_empty()));
    }
}
