//! Portable `Video4Linux2` (`V4L2`) transport core: traits, sysfs topology reader, mode/FPS
//! negotiator, high-level camera lifecycle, and Logitech Brio 4K simulator.
//!
//! Every module here is pure, `unsafe`-free Rust that compiles and reaches 100% test coverage on
//! both Linux and macOS without touching real `/dev/video*` or `/sys` hardware. The Linux-only
//! native `mmap` leaf plugs behind [`V4l2Bus`], [`V4l2Device`], and [`V4l2Stream`].
//!
//! References:
//! - [Linux V4L2 Userspace API](https://docs.kernel.org/userspace-api/media/v4l/v4l2.html)
//! - [USB Video Class (UVC) 1.5 specification](https://www.usb.org/document-library/video-class-v15-document-set)

pub mod bus;
pub mod camera;
pub(crate) mod controls;
#[cfg(target_os = "linux")]
pub mod native;
#[cfg(target_os = "linux")]
mod native_map;
pub mod negotiate;
mod select;
pub mod sim;
pub mod sysfs;
pub mod xu;

use std::io;

use thiserror::Error;

pub use bus::{
    FormatDesc, FourCc, FrameInterval, FrameSizeDesc, IdlePolicy, NegotiatedFormat,
    PixelFormatPreference, Quantization, RawV4l2Frame, StreamKind, V4L2_CAP_DEVICE_CAPS,
    V4L2_CAP_META_CAPTURE, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE, V4l2Buffer, V4l2Bus,
    V4l2Device, V4l2DeviceInfo, V4l2Stream,
};
pub use camera::{
    DEFAULT_BUFFER_COUNT, MAX_BUFFER_COUNT, MIN_BUFFER_COUNT, V4l2Camera, V4l2CameraConfig,
};
pub use controls::{V4l2ControlDesc, V4l2ControlKind, V4l2ControlTable};
pub(crate) use controls::{align_to_step, ctrl_id};
#[cfg(target_os = "linux")]
pub use native::{NativeV4l2Bus, NativeV4l2Device, NativeV4l2Stream};
pub use negotiate::{
    DEFAULT_RGB_HEIGHT, DEFAULT_RGB_WIDTH, NegotiateRequest, NegotiatedPlan, RFC2435_MAX_DIM,
    negotiate_mode, validate_frame, validate_negotiated_format,
};
pub use select::{SelectFilter, SelectedDevice, formats_match_stream, select_device};
pub use sim::{
    BRIO_4K_PRODUCT_ID, LOGITECH_VENDOR_ID, SimNodeConfig, SimV4l2Bus, SimV4l2Device, SimV4l2Stream,
};
pub use sysfs::{SysfsVideoNode, read_sysfs_node, read_sysfs_topology};
pub use xu::{
    BrioFov, IrEmitterMode, MAX_XU_PAYLOAD_LEN, UvcExtensionUnit, UvcXuRequest, V4l2HardwarePresets,
};

/// Upper bound on a single V4L2 frame payload in bytes (16 MiB).
///
/// Fits uncompressed 4K (`3840x2160`) in `YUYV` (`16_588_800` bytes), `NV12` (`12_441_600` bytes),
/// `Y16` (`16_588_800` bytes), `GREY` (`8_294_400` bytes), and compressed `MJPG` while bounding
/// allocations from untrusted or malformed kernel buffers.
pub const V4L2_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// POSIX `POLLERR` event flag indicating a device/stream error condition.
pub const V4L2_POLLERR: u16 = 0x0008;

/// POSIX `POLLHUP` event flag indicating a hung-up or unplugged device.
pub const V4L2_POLLHUP: u16 = 0x0010;

/// POSIX `POLLNVAL` event flag indicating an invalid or closed descriptor.
pub const V4L2_POLLNVAL: u16 = 0x0020;

/// POSIX `EPERM` raw OS error number.
const ERRNO_EPERM: i32 = 1;
/// POSIX `EACCES` raw OS error number.
const ERRNO_EACCES: i32 = 13;
/// POSIX `EBUSY` raw OS error number.
const ERRNO_EBUSY: i32 = 16;
/// POSIX `ENODEV` raw OS error number (identical on Linux and macOS).
const ERRNO_ENODEV: i32 = 19;
/// POSIX `ENOTTY` raw OS error number (identical on Linux and macOS).
const ERRNO_ENOTTY: i32 = 25;
/// Linux `EOPNOTSUPP` raw OS error number.
const ERRNO_EOPNOTSUPP_LINUX: i32 = 95;

/// A typed error reported by the V4L2 transport layer.
///
/// Neither `Display` nor `Debug` ever carries raw device serials, sensitive filesystem paths,
/// or untrusted pixel bytes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum V4l2Error {
    /// An operating-system I/O failure categorized by [`io::ErrorKind`].
    #[error("V4L2 I/O error: {0}")]
    Io(io::ErrorKind),
    /// The current user lacks permission to open the V4L2 video node.
    #[error("permission denied opening V4L2 video device")]
    PermissionDenied,
    /// Another program already holds the V4L2 device.
    #[error("V4L2 video device is in use by another program")]
    Busy,
    /// The V4L2 device was unplugged or hung up (`ENODEV`, `POLLERR`, `POLLHUP`, `POLLNVAL`).
    #[error("V4L2 camera disconnected")]
    Disconnected,
    /// No matching V4L2 video capture node was found.
    #[error("no matching V4L2 video capture device found")]
    NoDevice,
    /// More than one matching V4L2 capture candidate was found.
    #[error(
        "more than one V4L2 capture device matched ({count}); narrow selection in configuration"
    )]
    Ambiguous {
        /// Number of distinct matching candidates.
        count: usize,
    },
    /// The V4L2 device does not advertise any format supported by `tethercam`.
    #[error("V4L2 device advertises no supported pixel format")]
    NoSupportedFormat,
    /// An explicitly requested or driver-returned pixel format is not supported.
    #[error("V4L2 pixel format '{fourcc}' is not supported")]
    UnsupportedFormat {
        /// The unsupported `FourCC` code.
        fourcc: FourCc,
    },
    /// The device does not support an optional V4L2 ioctl such as `VIDIOC_S_PARM`.
    #[error("V4L2 device does not support the requested operation")]
    Unsupported,
    /// A captured frame failed structural or length validation.
    #[error("invalid V4L2 frame: {0}")]
    InvalidFrame(&'static str),
    /// A captured frame exceeded [`V4L2_MAX_FRAME_BYTES`].
    #[error("V4L2 frame of {len} bytes exceeds {max}-byte limit")]
    FrameTooLarge {
        /// Actual byte length reported for the frame.
        len: usize,
        /// Configured upper bound in bytes.
        max: usize,
    },
    /// A caller-supplied selection or negotiation parameter was invalid.
    #[error("invalid V4L2 selector: {0}")]
    InvalidSelector(&'static str),
    /// A streaming operation was attempted while the stream was stopped.
    #[error("V4L2 stream is not active")]
    NotStreaming,
    /// A blocking worker task handling V4L2 I/O failed or panicked.
    #[error("V4L2 blocking worker task failed")]
    Worker,
}

impl V4l2Error {
    /// Map a known Linux/V4L2 errno value to a specific [`V4l2Error`], returning `None` for
    /// generic OS errors.
    const fn from_known_os_error(code: i32) -> Option<Self> {
        match code {
            ERRNO_ENODEV => Some(Self::Disconnected),
            ERRNO_EPERM | ERRNO_EACCES => Some(Self::PermissionDenied),
            ERRNO_EBUSY => Some(Self::Busy),
            ERRNO_ENOTTY | ERRNO_EOPNOTSUPP_LINUX => Some(Self::Unsupported),
            _ => None,
        }
    }

    /// Map a raw POSIX/Linux errno value to a [`V4l2Error`].
    #[must_use]
    pub const fn from_os_error(code: i32) -> Self {
        match Self::from_known_os_error(code) {
            Some(err) => err,
            None => Self::Io(io::ErrorKind::Other),
        }
    }

    /// Map an [`io::Error`] to a [`V4l2Error`] without preserving untrusted error strings.
    #[must_use]
    pub fn from_io(err: &io::Error) -> Self {
        if let Some(known) = err.raw_os_error().and_then(Self::from_known_os_error) {
            return known;
        }
        match err.kind() {
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::ResourceBusy => Self::Busy,
            io::ErrorKind::Unsupported => Self::Unsupported,
            io::ErrorKind::NotConnected | io::ErrorKind::BrokenPipe => Self::Disconnected,
            other => Self::Io(other),
        }
    }

    /// Map `poll(2)` `revents` flags to [`V4l2Error::Disconnected`] when an error or hangup
    /// occurred (`POLLERR`, `POLLHUP`, or `POLLNVAL`).
    #[must_use]
    pub const fn from_poll_revents(revents: u16) -> Option<Self> {
        if (revents & (V4L2_POLLERR | V4L2_POLLHUP | V4L2_POLLNVAL)) != 0 {
            Some(Self::Disconnected)
        } else {
            None
        }
    }
}

/// Unwrap a `tokio::task::spawn_blocking` join outcome, mapping any task abort or panic
/// (`JoinError`) to [`V4l2Error::Worker`].
pub(crate) fn finish_blocking<T>(
    joined: Result<Result<T, V4l2Error>, tokio::task::JoinError>,
) -> Result<T, V4l2Error> {
    match joined {
        Ok(result) => result,
        Err(_) => Err(V4l2Error::Worker),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_os_error_maps_known_errnos() {
        assert_eq!(
            V4l2Error::from_os_error(ERRNO_ENODEV),
            V4l2Error::Disconnected
        );
        assert_eq!(
            V4l2Error::from_os_error(ERRNO_EPERM),
            V4l2Error::PermissionDenied
        );
        assert_eq!(
            V4l2Error::from_os_error(ERRNO_EACCES),
            V4l2Error::PermissionDenied
        );
        assert_eq!(V4l2Error::from_os_error(ERRNO_EBUSY), V4l2Error::Busy);
        assert_eq!(
            V4l2Error::from_os_error(ERRNO_ENOTTY),
            V4l2Error::Unsupported
        );
        assert_eq!(
            V4l2Error::from_os_error(ERRNO_EOPNOTSUPP_LINUX),
            V4l2Error::Unsupported
        );
        assert_eq!(
            V4l2Error::from_os_error(5),
            V4l2Error::Io(io::ErrorKind::Other)
        );
    }

    #[test]
    fn from_io_maps_raw_os_and_error_kinds() {
        assert_eq!(
            V4l2Error::from_io(&io::Error::from_raw_os_error(ERRNO_ENODEV)),
            V4l2Error::Disconnected
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::from_raw_os_error(ERRNO_ENOTTY)),
            V4l2Error::Unsupported
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::from_raw_os_error(ERRNO_EOPNOTSUPP_LINUX)),
            V4l2Error::Unsupported
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::from_raw_os_error(ERRNO_EACCES)),
            V4l2Error::PermissionDenied
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::PermissionDenied, "secret")),
            V4l2Error::PermissionDenied
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::ResourceBusy, "busy")),
            V4l2Error::Busy
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::Unsupported, "enotsup")),
            V4l2Error::Unsupported
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::NotConnected, "gone")),
            V4l2Error::Disconnected
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::BrokenPipe, "pipe")),
            V4l2Error::Disconnected
        );
        assert_eq!(
            V4l2Error::from_io(&io::Error::new(io::ErrorKind::TimedOut, "secret-path")),
            V4l2Error::Io(io::ErrorKind::TimedOut)
        );
        let msg = V4l2Error::from_io(&io::Error::new(
            io::ErrorKind::TimedOut,
            "/secret/serial/path",
        ))
        .to_string();
        assert!(!msg.contains("secret"), "{msg}");
    }

    #[test]
    fn from_poll_revents_detects_disconnect_flags() {
        assert_eq!(V4l2Error::from_poll_revents(0), None);
        assert_eq!(V4l2Error::from_poll_revents(0x0001), None);
        assert_eq!(
            V4l2Error::from_poll_revents(V4L2_POLLERR),
            Some(V4l2Error::Disconnected)
        );
        assert_eq!(
            V4l2Error::from_poll_revents(V4L2_POLLHUP),
            Some(V4l2Error::Disconnected)
        );
        assert_eq!(
            V4l2Error::from_poll_revents(V4L2_POLLNVAL),
            Some(V4l2Error::Disconnected)
        );
    }

    #[test]
    fn error_display_covers_all_variants() {
        let cases = [
            V4l2Error::Io(io::ErrorKind::NotFound),
            V4l2Error::PermissionDenied,
            V4l2Error::Busy,
            V4l2Error::Disconnected,
            V4l2Error::NoDevice,
            V4l2Error::Ambiguous { count: 2 },
            V4l2Error::NoSupportedFormat,
            V4l2Error::UnsupportedFormat {
                fourcc: FourCc::NV12,
            },
            V4l2Error::Unsupported,
            V4l2Error::InvalidFrame("empty"),
            V4l2Error::FrameTooLarge { len: 20, max: 16 },
            V4l2Error::InvalidSelector("fps must be positive"),
            V4l2Error::NotStreaming,
            V4l2Error::Worker,
        ];
        for err in cases {
            assert_ne!(err.to_string(), "");
        }
    }
}
