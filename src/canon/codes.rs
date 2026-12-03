//! Canon EOS vendor PTP operation, property, event, release, and response codes.
//!
//! Operation and response codes are plain `u16` because [`PtpSession`](crate::ptp::session::PtpSession)
//! takes raw codes. Property codes are [`DevicePropCode`] and `GetEventData` record types are
//! `u32` matching Canon's little-endian event-stream framing.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h`, Canon EOS sections (`PTP_OC_CANON_EOS_*`,
//!   `PTP_DPC_CANON_EOS_*`, `PTP_EC_CANON_EOS_*`, `PTP_RC_CANON_EOS_*`)

use crate::ptp::DevicePropCode;

/// Canon Inc. USB vendor identifier (`0x04A9`).
pub const VENDOR_ID: u16 = 0x04A9;

/// Operation codes of the Canon EOS PTP vendor extension and standard PTP helpers.
pub mod op {
    /// Standard `GetObjectInfo` (`0x1008`).
    pub const GET_OBJECT_INFO: u16 = 0x1008;
    /// Standard `GetObject` (`0x1009`).
    pub const GET_OBJECT: u16 = 0x1009;
    /// Canon EOS `GetPartialObjectEx` (`0x9107`).
    pub const GET_PARTIAL_OBJECT_EX: u16 = 0x9107;
    /// Canon EOS `SetDevicePropValueEx` (`0x9110`): sets a property using a length-prefixed
    /// little-endian data phase `[size: u32, prop_code: u32, value: u32]`.
    pub const SET_DEVICE_PROP_VALUE_EX: u16 = 0x9110;
    /// Canon EOS `SetRemoteMode` (`0x9114`): parameter `1` enables PC remote mode.
    pub const SET_REMOTE_MODE: u16 = 0x9114;
    /// Canon EOS `SetEventMode` (`0x9115`): parameter `1` enables polled event queuing.
    pub const SET_EVENT_MODE: u16 = 0x9115;
    /// Canon EOS `GetEventData` (`0x9116`): drains queued length-prefixed vendor event records.
    pub const GET_EVENT_DATA: u16 = 0x9116;
    /// Canon EOS `RemoteReleaseOn` (`0x9128`): presses the shutter (`1` = half, `2` = full).
    pub const REMOTE_RELEASE_ON: u16 = 0x9128;
    /// Canon EOS `RemoteReleaseOff` (`0x9129`): releases the shutter (`2` = full, `1` = half).
    pub const REMOTE_RELEASE_OFF: u16 = 0x9129;
    /// Canon EOS `GetViewFinderData` (`0x9153`): fetches one live-view JPEG frame.
    pub const GET_VIEWFINDER_DATA: u16 = 0x9153;
}

/// Canon EOS vendor device property codes.
pub mod prop {
    use super::DevicePropCode;

    /// Battery level property (`0xD111`).
    pub const BATTERY_LEVEL: DevicePropCode = DevicePropCode(0xD111);
    /// Electronic viewfinder output device bitmask (`0xD1B0`).
    pub const EVF_OUTPUT_DEVICE: DevicePropCode = DevicePropCode(0xD1B0);
    /// Electronic viewfinder enable mode (`0xD1B3`): `0` off, `1` on.
    pub const EVF_MODE: DevicePropCode = DevicePropCode(0xD1B3);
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

/// Shutter stage values for [`op::REMOTE_RELEASE_ON`] and [`op::REMOTE_RELEASE_OFF`].
pub mod release {
    /// Half-press (S1, autofocus / metering).
    pub const HALF_PRESS: u32 = 1;
    /// Full-press (S2, shutter actuation).
    pub const FULL_PRESS: u32 = 2;
}

/// Canon EOS `GetEventData` (`0x9116`) 32-bit record event codes.
pub mod event {
    /// `ObjectAddedEx` (`0xC181`): a newly captured object is ready to download.
    pub const OBJECT_ADDED_EX: u32 = 0xC181;
    /// `PropValueChanged` (`0xC189`): a Canon EOS property changed to a new value.
    pub const PROP_VALUE_CHANGED: u32 = 0xC189;
    /// `ObjectAddedEx64` (`0xC1A7`): 64-bit-size variant of `ObjectAddedEx` on newer EOS bodies.
    pub const OBJECT_ADDED_EX64: u32 = 0xC1A7;
}

/// Canon EOS and standard PTP response codes handled specially by the driver.
pub mod response {
    /// Standard `DeviceBusy` (`0x2019`): camera is busy; retry within the operation budget.
    pub const DEVICE_BUSY: u16 = 0x2019;
    /// Canon EOS `NotReady` (`0xA102`): live-view frame is not ready yet during EVF warm-up.
    pub const EVF_NOT_READY: u16 = 0xA102;
}
