//! Canon EOS vendor PTP operation, property, event, and response codes.
//!
//! Operation and response codes are plain `u16` because [`PtpSession`](crate::ptp::session::PtpSession)
//! takes raw codes. Property codes are [`DevicePropCode`] and `GetEventData` record types are
//! `u32` matching Canon's little-endian event-stream framing.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h`, Canon EOS sections (`PTP_OC_CANON_EOS_*`,
//!   `PTP_DPC_CANON_EOS_*`, `PTP_EC_CANON_EOS_*`)

use crate::ptp::DevicePropCode;

/// Canon Inc. USB vendor identifier (`0x04A9`).
pub const VENDOR_ID: u16 = 0x04A9;

/// Canon's PTP vendor extension namespace, distinct from its USB vendor ID.
pub(super) const PTP_VENDOR_CANON: u32 = 0x0000_000B;

/// Microsoft vendor extension namespace reported by some Canon EOS bodies in MTP mode.
pub(super) const PTP_VENDOR_MICROSOFT: u32 = 0x0000_0006;

/// Generic MTP vendor extension namespace reported by some Canon EOS bodies.
pub(super) const PTP_VENDOR_MTP: u32 = 0xFFFF_FFFF;

/// Operation codes of the Canon EOS PTP vendor extension and standard PTP helpers.
pub mod op {
    /// Standard `GetObject` (`0x1009`): downloads a captured still object by handle.
    pub const GET_OBJECT: u16 = crate::ptp::OperationCode::GET_OBJECT.code();
    /// Canon EOS `RemoteRelease` (`0x910F`): legacy single-command shutter release.
    pub const REMOTE_RELEASE: u16 = 0x910F;
    /// Canon EOS `SetDevicePropValueEx` (`0x9110`): sets a property using a length-prefixed
    /// little-endian data phase `[size: u32, prop_code: u32, value: u32]`.
    pub const SET_DEVICE_PROP_VALUE_EX: u16 = 0x9110;
    /// Canon EOS `SetRemoteMode` (`0x9114`): parameter `1` enables PC remote mode.
    pub const SET_REMOTE_MODE: u16 = 0x9114;
    /// Canon EOS `SetEventMode` (`0x9115`): parameter `1` enables polled event queuing.
    pub const SET_EVENT_MODE: u16 = 0x9115;
    /// Canon EOS `GetEventData` (`0x9116`): drains queued length-prefixed vendor event records.
    pub const GET_EVENT_DATA: u16 = 0x9116;
    /// Canon EOS `TransferComplete` (`0x9117`): confirms host receipt of an object queued via
    /// `RequestObjectTransfer` (`0xC186`).
    pub const TRANSFER_COMPLETE: u16 = 0x9117;
    /// Canon EOS `CancelTransfer` (`0x9118`): cancels a pending `RequestObjectTransfer`
    /// (`0xC186`) so camera memory does not wedge after a failed transfer.
    pub const CANCEL_TRANSFER: u16 = 0x9118;
    /// Canon EOS `RemoteReleaseOn` (`0x9128`): presses a shutter stage (`1` half, `2` full).
    pub const REMOTE_RELEASE_ON: u16 = 0x9128;
    /// Canon EOS `RemoteReleaseOff` (`0x9129`): releases a shutter stage (`1` half, `2` full).
    pub const REMOTE_RELEASE_OFF: u16 = 0x9129;
    /// Canon EOS `GetViewFinderData` (`0x9153`): fetches one live-view JPEG frame.
    pub const GET_VIEWFINDER_DATA: u16 = 0x9153;
}

/// Shutter button stage parameters for [`op::REMOTE_RELEASE_ON`] (`0x9128`) and
/// [`op::REMOTE_RELEASE_OFF`] (`0x9129`).
pub mod release_button {
    /// Half-press (`1`): engages metering and autofocus.
    pub const HALF_PRESS: u32 = 1;
    /// Full-press (`2`): actuates the shutter.
    pub const FULL_PRESS: u32 = 2;
}

/// Canon EOS vendor device property codes.
pub mod prop {
    use super::DevicePropCode;

    /// Battery power property (`0xD111`, `u16`), an enumeration rather than a percentage: see
    /// [`battery`](super::battery).
    pub const BATTERY_LEVEL: DevicePropCode = DevicePropCode(0xD111);
    /// Electronic viewfinder output device bitmask (`0xD1B0`, `u32`).
    pub const EVF_OUTPUT_DEVICE: DevicePropCode = DevicePropCode(0xD1B0);
    /// Electronic viewfinder enable mode (`0xD1B1`, `u16`): `0` off, `1` on. Not
    /// `EOS_EVFSharpness` (`0xD1B3`).
    pub const EVF_MODE: DevicePropCode = DevicePropCode(0xD1B1);
}

/// Values of the [`prop::BATTERY_LEVEL`] (`0xD111`) enumeration, per `libgphoto2`'s
/// `_get_Canon_EOS_BatteryLevel`. Other values are unknown.
pub mod battery {
    /// Low battery (`0`).
    pub const LOW: u16 = 0;
    /// About 50 % (`1`).
    pub const HALF: u16 = 1;
    /// About 100 % (`2`).
    pub const FULL: u16 = 2;
    /// About 75 % (`4`).
    pub const THREE_QUARTERS: u16 = 4;
    /// About 25 % (`5`).
    pub const QUARTER: u16 = 5;
}

/// Values for [`prop::EVF_OUTPUT_DEVICE`] (`0xD1B0`).
pub mod evf_output {
    /// Live-view output disabled (`0x0000`).
    pub const OFF: u32 = 0x0000;
    /// Live-view output routed to the camera's rear LCD (`0x0001`).
    pub const TFT: u32 = 0x0001;
    /// Live-view output routed to the tethered host PC (`0x0002`).
    pub const PC: u32 = 0x0002;
}

/// Canon EOS `GetEventData` (`0x9116`) 32-bit record event codes.
pub mod event {
    /// `ObjectAddedEx` (`0xC181`): a new object exists on the camera.
    pub const OBJECT_ADDED_EX: u32 = 0xC181;
    /// `RequestObjectTransfer` (`0xC186`): the camera asks the host to pull an object (for
    /// example a still captured to host memory).
    pub const REQUEST_OBJECT_TRANSFER: u32 = 0xC186;
    /// `PropValueChanged` (`0xC189`): a Canon EOS property changed to a new value.
    pub const PROP_VALUE_CHANGED: u32 = 0xC189;
    /// `ObjectAddedEx64` (`0xC1A7`): upstream event name; only the evidenced 32-bit size is decoded.
    pub const OBJECT_ADDED_EX64: u32 = 0xC1A7;
}

/// Canon EOS and standard PTP response codes handled specially by the driver.
pub mod response {
    /// Standard `DeviceBusy` (`0x2019`): camera is busy; retry within the operation budget.
    pub const DEVICE_BUSY: u16 = 0x2019;
    /// Canon EOS `NotReady` (`0xA102`): live-view frame is not ready yet during EVF warm-up.
    pub const EVF_NOT_READY: u16 = 0xA102;
}
