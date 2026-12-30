//! The Sony driver's error type.
//!
//! References:
//! - libgphoto2 `camlibs/ptp2/library.c`, `ptp.c` (Sony sections)
//! - `watsonmw/alphawire` `src/aw/aw-control.c`
//! - `docs/architecture.md`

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
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SonyError {
    /// The PTP session or transport failed.
    #[error(transparent)]
    Session(#[from] SessionError),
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
