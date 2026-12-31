//! Fujifilm X-series PTP operation, property, object-handle, event, and response codes.
//!
//! Operation and response codes are plain `u16` because
//! [`PtpSession`](crate::ptp::session::PtpSession) takes raw codes. Property codes are
//! [`DevicePropCode`].
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h` (`PTP_VENDOR_FUJI`, `PTP_OC_*`, Fujifilm `0xD2xx` DPCs)
//! - `libgphoto2` `camlibs/ptp2/library.c` & `config.c` (Fujifilm X-series USB tether mode,
//!   live-view handle `0x80000001`, `InitiateCapture` + SDRAM transfer)

use crate::ptp::DevicePropCode;

/// FUJIFILM Corporation USB vendor identifier (`0x04CB`).
pub const VENDOR_ID: u16 = 0x04CB;

/// Fujifilm's PTP vendor extension namespace (`PTP_VENDOR_FUJI = 0x0000000E`), distinct from
/// its USB vendor ID.
pub(super) const PTP_VENDOR_FUJI: u32 = 0x0000_000E;

/// Standard PTP operation codes used by the Fujifilm X-series tethered protocol.
pub mod op {
    use crate::ptp::OperationCode;

    /// `GetObjectInfo` (`0x1008`): fetches metadata for an object handle (including SDRAM stills).
    pub const GET_OBJECT_INFO: u16 = OperationCode::GET_OBJECT_INFO.code();
    /// `GetObject` (`0x1009`): fetches a still object or (on some bodies) live-view frame.
    pub const GET_OBJECT: u16 = OperationCode::GET_OBJECT.code();
    /// `GetThumb` (`0x100A`): fetches one live-view JPEG frame from [`handle::LIVE_VIEW`](super::handle::LIVE_VIEW).
    pub const GET_THUMB: u16 = OperationCode::GET_THUMB.code();
    /// `InitiateCapture` (`0x100E`): triggers still capture into camera SDRAM or storage.
    pub const INITIATE_CAPTURE: u16 = OperationCode::INITIATE_CAPTURE.code();
    /// `GetDevicePropDesc` (`0x1014`): reads a property descriptor (`DataType`, current, form).
    pub const GET_DEVICE_PROP_DESC: u16 = OperationCode::GET_DEVICE_PROP_DESC.code();
    /// `GetDevicePropValue` (`0x1015`): reads a property's current raw value.
    pub const GET_DEVICE_PROP_VALUE: u16 = OperationCode::GET_DEVICE_PROP_VALUE.code();
    /// `SetDevicePropValue` (`0x1016`): writes a property's value.
    pub const SET_DEVICE_PROP_VALUE: u16 = OperationCode::SET_DEVICE_PROP_VALUE.code();
}

/// Fujifilm vendor and standard PTP device property codes.
pub mod prop {
    use super::DevicePropCode;

    /// Standard PTP `BatteryLevel` (`0x5001`), usually `UINT8` percentage (`0..=100`).
    pub const BATTERY_LEVEL: DevicePropCode = DevicePropCode::BATTERY_LEVEL;
    /// Fujifilm X-series capture / SDRAM state property (`0xD212`).
    pub const CAPTURE_STATE: DevicePropCode = DevicePropCode(0xD212);
    /// Fujifilm X-series PC Tether / USB mode property (`0xD215`).
    pub const USB_MODE: DevicePropCode = DevicePropCode(0xD215);
    /// Fujifilm X-series tethered live-view / routing mode property (`0xD21C`).
    pub const TETHER_MODE: DevicePropCode = DevicePropCode(0xD21C);
}

/// Virtual and special object handles used by Fujifilm X-series PTP.
pub mod handle {
    /// Virtual preview object handle (`0x80000001`, `libgphoto2` `preview_object`) used to fetch
    /// live-view JPEG frames via `GetThumb` (`0x100A`) or `GetObject` (`0x1009`).
    pub const LIVE_VIEW: u32 = 0x8000_0001;
}

/// Values for [`prop::USB_MODE`] (`0xD215`).
pub mod usb_mode {
    /// Camera-controlled / default USB state (`0`).
    pub const CAMERA: u32 = 0;
    /// PC Tether shooting mode enabled (`1`).
    pub const PC_TETHER: u32 = 1;
}

/// Values for [`prop::TETHER_MODE`] (`0xD21C`).
pub mod tether_mode {
    /// Tethered live-view / PC routing disabled (`0`).
    pub const OFF: u32 = 0;
    /// Tethered PC live-view and capture routing active (`1`).
    pub const PC_LIVE_VIEW: u32 = 1;
}

/// Interpreted values for [`prop::CAPTURE_STATE`] (`0xD212`).
pub mod capture_state {
    /// Camera capture / SDRAM buffer idle (`0`).
    pub const IDLE: u32 = 0;
    /// Capture or write in progress (`1..0x8000`).
    pub const BUSY: u32 = 1;
    /// Threshold from which an object is ready in SDRAM (`>= 0x8000`).
    pub const IMAGE_READY: u32 = 0x8000;
}

/// Standard PTP event codes observed during Fujifilm tethered shooting.
pub mod event {
    use crate::ptp::EventCode;

    /// `ObjectAdded` (`0x4002`): parameter 0 is the new SDRAM or card object handle.
    pub const OBJECT_ADDED: u16 = EventCode::OBJECT_ADDED.code();
    /// `DevicePropChanged` (`0x4006`): parameter 0 is the changed [`DevicePropCode`](crate::ptp::DevicePropCode).
    pub const DEVICE_PROP_CHANGED: u16 = EventCode::DEVICE_PROP_CHANGED.code();
    /// `RequestObjectTransfer` (`0x4009`): parameter 0 is the object handle ready for host transfer.
    pub const REQUEST_OBJECT_TRANSFER: u16 = EventCode::REQUEST_OBJECT_TRANSFER.code();
    /// `CaptureComplete` (`0x400D`): capture operation completed.
    pub const CAPTURE_COMPLETE: u16 = EventCode::CAPTURE_COMPLETE.code();
}

/// Standard PTP response codes handled specially by the Fujifilm driver.
pub mod response {
    use crate::ptp::ResponseCode;

    /// `OperationNotSupported` (`0x2005`): triggers `GetThumb` -> `GetObject` fallback in `Auto`
    /// live-view mode.
    pub const OPERATION_NOT_SUPPORTED: u16 = ResponseCode::OPERATION_NOT_SUPPORTED.code();
    /// `InvalidObjectHandle` (`0x2009`): live-view preview handle not populated yet.
    pub const INVALID_OBJECT_HANDLE: u16 = ResponseCode::INVALID_OBJECT_HANDLE.code();
    /// `DevicePropNotSupported` (`0x200A`): optional property absent on this body/firmware.
    pub const DEVICE_PROP_NOT_SUPPORTED: u16 = ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code();
    /// `NoThumbnailPresent` (`0x2010`): `GetThumb` live-view frame not ready yet during warm-up.
    pub const NO_THUMBNAIL_PRESENT: u16 = ResponseCode::NO_THUMBNAIL_PRESENT.code();
    /// `DeviceBusy` (`0x2019`): camera is busy; retry within the operation budget.
    pub const DEVICE_BUSY: u16 = ResponseCode::DEVICE_BUSY.code();
}
