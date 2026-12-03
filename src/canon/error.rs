//! Error types for the Canon EOS PTP driver, event-stream parser, and live-view validator.
//!
//! No error variant carries raw credentials, serial numbers, or untrusted image/event bytes.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS sections)

use std::time::Duration;

use thiserror::Error;

use crate::ptp::CodecError;
use crate::ptp::session::SessionError;

/// Why a Canon EOS live-view payload was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LiveViewError {
    /// The frame exceeds [`MAX_LIVE_VIEW_BYTES`](super::MAX_LIVE_VIEW_BYTES).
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

/// Why a Canon EOS `GetEventData` (`0x9116`) byte stream could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EventStreamError {
    /// Fewer than four bytes remained for the next record size header.
    #[error("event stream truncated in record header: '{available}' bytes remaining")]
    TruncatedHeader {
        /// Bytes remaining at the end of the buffer.
        available: usize,
    },
    /// A non-zero record size is smaller than the 8-byte `(size, event_code)` header.
    #[error("invalid event record size '{size}' (minimum non-zero record size is 8)")]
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
    /// A recognized event record's payload was shorter than required.
    #[error(
        "event '{event_code:#010x}' payload truncated: needed '{needed}' bytes, '{available}' available"
    )]
    TruncatedPayload {
        /// Raw 32-bit Canon EOS event code.
        event_code: u32,
        /// Minimum payload bytes required.
        needed: usize,
        /// Actual payload bytes present.
        available: usize,
    },
    /// A `PropValueChanged` record carried a property code outside `u16`.
    #[error("invalid Canon property code '{0:#010x}'")]
    InvalidPropertyCode(u32),
    /// The stream exceeded [`MAX_EVENT_RECORDS`](super::MAX_EVENT_RECORDS) records.
    #[error("event stream exceeded maximum of '{limit}' records")]
    TooManyRecords {
        /// Maximum permitted records per `GetEventData` response.
        limit: usize,
    },
}

/// Why a Canon EOS PTP operation failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CanonError {
    /// The underlying PTP session or transport failed.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// A standard PTP dataset could not be decoded.
    #[error("malformed PTP dataset: {0}")]
    Codec(#[from] CodecError),
    /// A Canon EOS `GetEventData` record stream could not be decoded.
    #[error("malformed Canon event stream: {0}")]
    EventStream(#[from] EventStreamError),
    /// The camera does not advertise the required Canon EOS vendor operations.
    #[error("camera does not advertise required Canon EOS PTP operations")]
    Unsupported,
    /// Live view did not become ready within the configured budget.
    #[error("live view is not ready")]
    LiveViewNotReady,
    /// The live-view frame returned by `GetViewFinderData` was not a valid bounded JPEG.
    #[error("invalid live-view frame: {0}")]
    InvalidFrame(#[from] LiveViewError),
    /// The camera does not advertise Canon EOS remote still-capture operations.
    #[error("camera does not support Canon EOS remote still capture")]
    CaptureUnsupported,
    /// The camera refused still capture while leaving the shutter released (for example Movie
    /// mode or device busy).
    #[error("camera refused still capture during '{operation}' with response '{code:#06x}'")]
    CaptureRefused {
        /// Capture phase that was refused (for example `"remote_release_on"`).
        operation: &'static str,
        /// Raw PTP response code returned by the camera.
        code: u16,
    },
    /// No captured object event arrived within the configured capture timeout.
    #[error("no captured object arrived within '{waited:?}'")]
    CaptureTimeout {
        /// How long the capture wait lasted.
        waited: Duration,
    },
}
