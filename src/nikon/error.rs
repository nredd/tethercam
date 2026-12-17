//! Error types for the Nikon PTP driver, event-stream parser, and live-view validator.
//!
//! Nikon diagnostics never format session-supplied text or response parameters.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Nikon sections)

use std::fmt;

use thiserror::Error;

use crate::ptp::CodecError;
use crate::ptp::session::SessionError;
use crate::transport::TransportError;

/// Why a Nikon live-view payload was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LiveViewError {
    /// The JPEG or complete response exceeds its byte limit.
    #[error("live-view frame of '{len}' bytes exceeds limit of '{limit}'")]
    TooLarge {
        /// Actual byte length of the frame or response.
        len: usize,
        /// Configured maximum size in bytes.
        limit: usize,
    },
    /// The payload is shorter than the 4-byte minimum (`SOI` + `EOI`).
    #[error("live-view frame of '{0}' bytes is too short to be a JPEG")]
    Truncated(usize),
    /// The Nikon header before the JPEG `SOI` marker exceeds [`MAX_LIVE_VIEW_HEADER_BYTES`](super::MAX_LIVE_VIEW_HEADER_BYTES).
    #[error("live-view header of '{offset}' bytes exceeds limit of '{limit}'")]
    HeaderTooLarge {
        /// Byte offset where `SOI` was found.
        offset: usize,
        /// Maximum permitted Nikon live-view header size in bytes.
        limit: usize,
    },
    /// No JPEG start-of-image marker (`0xFF 0xD8`) was found.
    #[error("live-view payload is missing the JPEG SOI marker")]
    MissingSoi,
    /// The JPEG payload does not end with the end-of-image marker (`0xFF 0xD9`).
    #[error("live-view payload is missing the JPEG EOI marker")]
    MissingEoi,
}

/// Why a Nikon `GetEvent` (`0x90C7`) byte stream could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EventStreamError {
    /// Exactly one trailing byte remained instead of a 2-byte event count.
    #[error("event stream truncated in count header: '{available}' bytes remaining")]
    TruncatedCount {
        /// Bytes available at the start of the buffer.
        available: usize,
    },
    /// Fewer than 6 bytes remained for a declared `(code: u16, param: u32)` record.
    #[error("event record '{index}' truncated: '{available}' bytes remaining")]
    TruncatedRecord {
        /// Zero-based index of the truncated record.
        index: usize,
        /// Bytes remaining when reading the record.
        available: usize,
    },
    /// The declared event count exceeded [`MAX_EVENT_RECORDS`](super::MAX_EVENT_RECORDS).
    #[error("event stream declared '{declared}' records, exceeding limit of '{limit}'")]
    TooManyRecords {
        /// Declared `u16` event count.
        declared: u16,
        /// Maximum permitted records per `GetEvent` response.
        limit: usize,
    },
}

/// Why a Nikon PTP operation failed.
#[derive(Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum NikonError {
    /// The underlying PTP session or transport failed. Match on the inner error for typed
    /// handling; its details are not safe to log and are not exposed by `Error::source`.
    #[error("PTP session failure: {}", session_category(.0))]
    Session(SessionError),
    /// A standard PTP dataset or property value could not be decoded.
    #[error("malformed PTP dataset: {0}")]
    Codec(#[from] CodecError),
    /// The camera does not advertise the Nikon PTP extension and required live-view/event
    /// operations.
    #[error("camera does not advertise the Nikon extension and required operations")]
    Unsupported,
    /// The Microsoft/MTP namespace does not identify a Nikon body without USB VID evidence.
    #[error("cannot verify Nikon identity from a Microsoft/MTP extension")]
    IdentityUnverified,
    /// The camera prohibited live view (`LiveViewProhibit` `0xD1A4` non-zero, `InvalidStatus`,
    /// or `ChangeCameraModeFailed`).
    #[error("live view prohibited by camera state (condition '{condition:#010x}')")]
    LiveViewProhibited {
        /// Raw `LiveViewProhibitCondition` (`0xD1A4`) bitmask, or `0` when reported via a
        /// response code alone.
        condition: u32,
    },
    /// Live view did not become ready within the configured budget.
    #[error("live view is not ready")]
    LiveViewNotReady,
    /// The live-view frame returned by `GetLiveViewImg` was not a valid bounded JPEG.
    #[error("invalid live-view frame: {0}")]
    InvalidFrame(#[from] LiveViewError),
    /// The camera does not advertise Nikon SDRAM still capture (`0x90C0`) and `GetObject`
    /// (`0x1009`).
    #[error("camera does not advertise Nikon SDRAM still capture")]
    CaptureUnsupported,
    /// The camera refused still capture with a non-fatal status or focus error.
    #[error("still capture refused during '{operation}' with response '{code:#06x}'")]
    CaptureRefused {
        /// Capture phase where the camera refused.
        operation: &'static str,
        /// Raw PTP response code.
        code: u16,
    },
    /// Still capture did not finish or yield an SDRAM object within `capture_timeout`.
    #[error("still capture timed out")]
    CaptureTimeout,
    /// An internal `GetEvent` poll during capture returned a malformed record stream.
    #[error("malformed event stream: {0}")]
    EventStreamMalformed(#[from] EventStreamError),
    /// A downloaded still image failed bounded validation.
    #[error("invalid still payload: {reason}")]
    InvalidStill {
        /// Static description of the still-payload rejection.
        reason: &'static str,
    },
}

impl fmt::Debug for NikonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NikonError({self})")
    }
}

impl From<SessionError> for NikonError {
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
    use std::time::Duration;

    use super::*;
    use crate::ptp::{ContainerError, ContainerKind};

    #[test]
    fn session_diagnostics_are_static_categories_but_keep_typed_errors() {
        const SENTINEL: &str = "PRIVATE-NIKON-SERIAL-SENTINEL";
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
            let err = NikonError::from(inner.clone());
            let display = format!("PTP session failure: {category}");
            let debug = format!("NikonError({display})");
            assert_eq!(err.to_string(), display);
            assert_eq!(format!("{err:?}"), debug);
            assert_eq!(format!("{err:#?}"), debug);
            assert!(std::error::Error::source(&err).is_none());
            assert!(matches!(err, NikonError::Session(retained) if retained == inner));
        }
    }
}
