//! Error types for the Canon EOS PTP driver, event-stream parser, and live-view validator.
//!
//! Canon diagnostics never format session-supplied text or response parameters.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS sections)

use std::fmt;
use std::time::Duration;

use thiserror::Error;

use crate::ptp::CodecError;
use crate::ptp::session::SessionError;
use crate::transport::TransportError;

/// Why a Canon EOS live-view payload was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LiveViewError {
    /// The JPEG or complete segmented response exceeds its byte limit.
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
    /// Fewer than 8 bytes remained for the next `(length, type)` segment header.
    #[error("live-view segment header truncated: '{remaining}' bytes remaining")]
    SegmentHeaderTruncated {
        /// Bytes remaining at the end of the payload.
        remaining: usize,
    },
    /// A segment length is smaller than its own 8-byte header.
    #[error("live-view segment length '{len}' is smaller than its 8-byte header")]
    InvalidSegmentLength {
        /// Declared segment length, including the header.
        len: u32,
    },
    /// A segment length exceeds the bytes remaining in the payload.
    #[error("live-view segment length '{len}' exceeds the '{remaining}' bytes remaining")]
    SegmentOverrun {
        /// Declared segment length, including the header.
        len: u32,
        /// Bytes remaining from the start of the segment.
        remaining: usize,
    },
    /// The payload held no JPEG segment (type `1` or `11`).
    #[error("live-view payload contains no JPEG segment")]
    NoJpegSegment,
}

/// Why a Canon EOS `GetEventData` (`0x9116`) byte stream could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum EventStreamError {
    /// Fewer than four bytes remained for the next record size header.
    #[error("event stream truncated in record header: '{available}' bytes remaining")]
    TruncatedHeader {
        /// Bytes remaining at the end of the buffer.
        available: usize,
    },
    /// A record size is smaller than the 8-byte `(size, event_code)` header.
    #[error("invalid event record size '{size}' (minimum record size is 8)")]
    InvalidRecordSize {
        /// Declared record size in bytes.
        size: u32,
    },
    /// A record declared a size larger than [`MAX_EVENT_RECORD_BYTES`](super::MAX_EVENT_RECORD_BYTES).
    #[error("event record of '{size}' bytes exceeds limit of '{limit}'")]
    RecordTooLarge {
        /// Declared record size in bytes.
        size: u32,
        /// Maximum permitted record size in bytes.
        limit: usize,
    },
    /// The buffer ended before the declared record finished.
    #[error("event record truncated: declared '{declared}' bytes, '{available}' available")]
    TruncatedRecord {
        /// Declared record size in bytes.
        declared: u32,
        /// Bytes available from the start of the record.
        available: usize,
    },
    /// The stream exceeded [`MAX_EVENT_RECORDS`](super::MAX_EVENT_RECORDS) records.
    #[error("event stream exceeded maximum of '{limit}' records")]
    TooManyRecords {
        /// Maximum permitted records per `GetEventData` response.
        limit: usize,
    },
}

/// Why a Canon EOS PTP operation failed.
#[derive(Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CanonError {
    /// The underlying PTP session or transport failed. Match on the inner error for typed
    /// handling; its details are not safe to log and are not exposed by `Error::source`.
    #[error("PTP session failure: {}", session_category(.0))]
    Session(SessionError),
    /// A standard PTP dataset could not be decoded.
    #[error("malformed PTP dataset: {0}")]
    Codec(#[from] CodecError),
    /// The camera does not advertise the Canon PTP extension and required EOS operations.
    #[error("camera does not advertise the Canon extension and required EOS operations")]
    Unsupported,
    /// The Microsoft/MTP namespace does not identify a Canon body, even with EOS opcodes present.
    #[error("cannot verify Canon identity from a Microsoft/MTP extension")]
    IdentityUnverified,
    /// An internally drained event stream was malformed.
    #[error("malformed drained event stream: {0}")]
    EventDrainMalformed(EventStreamError),
    /// The internal event drain reached its pass limit without an empty response.
    #[error("event drain did not finish within '{limit}' passes")]
    EventDrainExhausted {
        /// Maximum number of event responses read in one drain.
        limit: usize,
    },
    /// Live view did not become ready within the configured budget.
    #[error("live view is not ready")]
    LiveViewNotReady,
    /// The live-view frame returned by `GetViewFinderData` was not a valid bounded JPEG.
    #[error("invalid live-view frame: {0}")]
    InvalidFrame(#[from] LiveViewError),
    /// The camera refused still capture with a non-fatal PTP response.
    #[error("still capture refused during '{operation}' with response '{code:#06x}'")]
    CaptureRefused {
        /// Capture phase where the camera refused.
        operation: &'static str,
        /// Raw PTP response code.
        code: u16,
    },
    /// Still capture did not yield a captured object within `capture_timeout`.
    #[error("still capture timed out after '{timeout:?}'")]
    CaptureTimeout {
        /// Configured still-capture wait budget.
        timeout: Duration,
    },
    /// A downloaded still image failed bounded validation.
    #[error("invalid still payload: {reason}")]
    InvalidStill {
        /// Static description of the still-payload rejection.
        reason: &'static str,
    },
}

impl fmt::Debug for CanonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CanonError({self})")
    }
}

impl From<SessionError> for CanonError {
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
    use crate::ptp::{ContainerError, ContainerKind};
    use std::time::Duration;

    #[test]
    fn session_diagnostics_are_static_categories_but_keep_typed_errors() {
        const SENTINEL: &str = "PRIVATE-CANON-SERIAL-SENTINEL";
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
            let err = CanonError::from(inner.clone());
            let display = format!("PTP session failure: {category}");
            let debug = format!("CanonError({display})");
            assert_eq!(err.to_string(), display);
            assert_eq!(format!("{err:?}"), debug);
            assert_eq!(format!("{err:#?}"), debug);
            assert!(std::error::Error::source(&err).is_none());
            assert!(matches!(err, CanonError::Session(retained) if retained == inner));
        }
    }
}
