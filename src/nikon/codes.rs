//! Nikon vendor PTP operation, property, event, and response codes.
//!
//! Operation and response codes are plain `u16` because [`PtpSession`](crate::ptp::session::PtpSession)
//! takes raw codes. Property codes are [`DevicePropCode`], matching standard PTP and Nikon's
//! `GetEvent` (`0x90C7`) 16-bit event codes.
//!
//! Note on upstream `libgphoto2` opcode assignments:
//! - `0x90C0`: `PTP_OC_NIKON_InitiateCaptureRecInSdram`
//! - `0x90C1`: `PTP_OC_NIKON_AfDrive`
//! - `0x90C2`: `PTP_OC_NIKON_ChangeCameraMode` (also `SetControlMode`)
//! - `0x90C3`: `PTP_OC_NIKON_DelImageSDRAM`
//! - `0x90C7`: `PTP_OC_NIKON_GetEvent`
//! - `0x90C8`: `PTP_OC_NIKON_DeviceReady`
//! - `0x9201`: `PTP_OC_NIKON_StartLiveView`
//! - `0x9202`: `PTP_OC_NIKON_EndLiveView`
//! - `0x9203`: `PTP_OC_NIKON_GetLiveViewImg`
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h`, Nikon sections (`PTP_OC_NIKON_*`, `PTP_DPC_NIKON_*`,
//!   `PTP_EC_Nikon_*`, `PTP_RC_NIKON_*`)

use crate::ptp::DevicePropCode;

/// Nikon Corporation USB vendor identifier (`0x04B0`).
pub const VENDOR_ID: u16 = 0x04B0;

/// Nikon's PTP vendor extension namespace, distinct from its USB vendor ID.
pub(super) const PTP_VENDOR_NIKON: u32 = 0x0000_000A;

/// Microsoft vendor extension namespace reported by some Nikon bodies in MTP mode.
pub(super) const PTP_VENDOR_MICROSOFT: u32 = 0x0000_0006;

/// Generic MTP vendor extension namespace reported by some Nikon bodies.
pub(super) const PTP_VENDOR_MTP: u32 = 0xFFFF_FFFF;

/// Fallback pseudo-object handle (`0xFFFF0001`) used for SDRAM still captures when an
/// `ObjectAddedInSDRAM` (`0xC101`) or `CaptureCompleteRecInSdram` (`0xC102`) event does not
/// carry a non-zero object handle.
pub const SDRAM_OBJECT_HANDLE: u32 = 0xFFFF_0001;

/// Operation codes of the Nikon PTP vendor extension and standard PTP helpers.
pub mod op {
    use crate::ptp::OperationCode;

    /// Standard `GetObjectInfo` (`0x1008`): fetches an `ObjectInfo` dataset for a handle.
    pub const GET_OBJECT_INFO: u16 = OperationCode::GET_OBJECT_INFO.code();
    /// Standard `GetObject` (`0x1009`): downloads a captured object (including SDRAM handles).
    pub const GET_OBJECT: u16 = OperationCode::GET_OBJECT.code();
    /// Standard `DeleteObject` (`0x100B`): fallback object deletion when `DelImageSDRAM` is
    /// not advertised.
    pub const DELETE_OBJECT: u16 = OperationCode::DELETE_OBJECT.code();
    /// Standard `GetDevicePropValue` (`0x1015`): reads a property's current wire value.
    pub const GET_DEVICE_PROP_VALUE: u16 = OperationCode::GET_DEVICE_PROP_VALUE.code();
    /// Standard `SetDevicePropValue` (`0x1016`): writes a property's wire value.
    pub const SET_DEVICE_PROP_VALUE: u16 = OperationCode::SET_DEVICE_PROP_VALUE.code();
    /// Nikon `InitiateCaptureRecInSdram` (`0x90C0`): captures a still into camera SDRAM.
    pub const INITIATE_CAPTURE_REC_IN_SDRAM: u16 = 0x90C0;
    /// Nikon `AfDrive` (`0x90C1`): triggers an autofocus drive cycle.
    pub const AF_DRIVE: u16 = 0x90C1;
    /// Nikon `ChangeCameraMode` (`0x90C2`): `1` enables host/PC control mode, `0` restores
    /// local camera controls.
    pub const CHANGE_CAMERA_MODE: u16 = 0x90C2;
    /// Nikon `DelImageSDRAM` (`0x90C3`): deletes a captured still object from SDRAM.
    pub const DELETE_IMAGE_SDRAM: u16 = 0x90C3;
    /// Nikon `GetEvent` (`0x90C7`): polls queued `(u16 code, u32 param)` event records.
    pub const GET_EVENT: u16 = 0x90C7;
    /// Nikon `DeviceReady` (`0x90C8`): polls whether the camera finished an async operation.
    pub const DEVICE_READY: u16 = 0x90C8;
    /// Nikon `StartLiveView` (`0x9201`): enables tethered live view output.
    pub const START_LIVE_VIEW: u16 = 0x9201;
    /// Nikon `EndLiveView` (`0x9202`): disables tethered live view output.
    pub const END_LIVE_VIEW: u16 = 0x9202;
    /// Nikon `GetLiveViewImg` (`0x9203`): fetches one live-view frame (header + JPEG).
    pub const GET_LIVE_VIEW_IMG: u16 = 0x9203;
    /// Nikon `InitiateCaptureRecInMedia` (`0x9207`): captures a still directly to card media.
    pub const INITIATE_CAPTURE_REC_IN_MEDIA: u16 = 0x9207;
}

/// Nikon and standard device property codes tracked or queried by the driver.
pub mod prop {
    use super::DevicePropCode;

    /// Standard PTP `BatteryLevel` (`0x5001`, `u8` percentage `0..=100`).
    pub const BATTERY_LEVEL: DevicePropCode = DevicePropCode::BATTERY_LEVEL;
    /// Nikon `RecordingMedia` (`0xD10B`, `u8`): `0` card, `1` SDRAM, `2` card + SDRAM.
    pub const RECORDING_MEDIA: DevicePropCode = DevicePropCode(0xD10B);
    /// Nikon `LiveViewStatus` (`0xD1A2`, `u8`): `0` off, `1` active.
    pub const LIVE_VIEW_STATUS: DevicePropCode = DevicePropCode(0xD1A2);
    /// Nikon `LiveViewProhibitCondition` (`0xD1A4`, `u32` bitfield): `0` allowed, non-zero
    /// indicates why live view is currently prohibited.
    pub const LIVE_VIEW_PROHIBIT: DevicePropCode = DevicePropCode(0xD1A4);
    /// Nikon `ApplicationMode` (`0xD1F0`, `u8`): selects camera application mode.
    pub const APPLICATION_MODE: DevicePropCode = DevicePropCode(0xD1F0);
}

/// Values for [`prop::RECORDING_MEDIA`] (`0xD10B`).
pub mod recording_media {
    /// Record stills to the camera's memory card (`0`).
    pub const CARD: u8 = 0;
    /// Record stills to camera SDRAM for host retrieval (`1`).
    pub const SDRAM: u8 = 1;
    /// Record stills to both the card and camera SDRAM (`2`).
    pub const CARD_AND_SDRAM: u8 = 2;
}

/// Nikon `GetEvent` (`0x90C7`) and standard 16-bit PTP event codes.
pub mod event {
    use crate::ptp::EventCode;

    /// Standard `ObjectAdded` (`0x4002`): parameter is the object handle.
    pub const OBJECT_ADDED: u16 = EventCode::OBJECT_ADDED.code();
    /// Standard `DevicePropChanged` (`0x4006`): parameter is the `DevicePropCode`.
    pub const DEVICE_PROP_CHANGED: u16 = EventCode::DEVICE_PROP_CHANGED.code();
    /// Standard `CaptureComplete` (`0x400D`): parameter is the capture transaction ID.
    pub const CAPTURE_COMPLETE: u16 = EventCode::CAPTURE_COMPLETE.code();
    /// Nikon `ObjectAddedInSDRAM` (`0xC101`): parameter is the SDRAM object handle.
    pub const OBJECT_ADDED_IN_SDRAM: u16 = 0xC101;
    /// Nikon `CaptureCompleteRecInSdram` (`0xC102`): SDRAM capture finished.
    pub const CAPTURE_COMPLETE_REC_IN_SDRAM: u16 = 0xC102;
    /// Nikon `AdvancedTransfer` (`0xC103`): Nikon transfer status notification.
    pub const ADVANCED_TRANSFER: u16 = 0xC103;
}

/// Nikon and standard PTP response codes handled specially by the driver.
pub mod response {
    use crate::ptp::ResponseCode;

    /// Standard `DeviceBusy` (`0x2019`): retry within the operation budget.
    pub const DEVICE_BUSY: u16 = ResponseCode::DEVICE_BUSY.code();
    /// Nikon `HardwareError` (`0xA001`): camera hardware reported an error.
    pub const HARDWARE_ERROR: u16 = 0xA001;
    /// Nikon `OutOfFocus` (`0xA002`): shutter/capture refused because autofocus missed.
    pub const OUT_OF_FOCUS: u16 = 0xA002;
    /// Nikon `ChangeCameraModeFailed` (`0xA003`): host control mode switch refused.
    pub const CHANGE_CAMERA_MODE_FAILED: u16 = 0xA003;
    /// Nikon `InvalidStatus` (`0xA004`): camera state prohibits the requested command.
    pub const INVALID_STATUS: u16 = 0xA004;
    /// Nikon `NotLiveView` (`0xA00B`): `GetLiveViewImg` called while live view is inactive or
    /// warming up.
    pub const NOT_LIVE_VIEW: u16 = 0xA00B;
}
