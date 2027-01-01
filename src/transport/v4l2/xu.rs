//! Portable UVC Extension Unit (XU) descriptor parsing and hardware preset application.
//!
//! Provides total TLV parsing of Linux sysfs USB `descriptors` blobs for `UVC_VC_EXTENSION_UNIT`
//! (`0x24`/`0x06`) records, typed presets for Logitech Brio 4K field of view, HDR
//! (`V4L2_CID_BACKLIGHT_COMPENSATION` or `MSXU_CONTROL_VIDEO_HDR`), and infrared emitter mode
//! (`MSXU_CONTROL_IR_TORCH` or `MSXU_CONTROL_FACE_AUTHENTICATION`), and a non-generic
//! allowlisted applicator over `XuControlTarget`.
//!
//! No arbitrary raw `UVCIOC_CTRL_QUERY` ioctl surface is exposed outside this allowlisted logic.
//!
//! References:
//! - [USB Video Class (UVC) 1.5 specification](https://www.usb.org/document-library/video-class-v15-document-set)
//! - [Microsoft UVC 1.5 Camera Control Extension Unit (`MS_CAMERA_CONTROL_XU`)](https://learn.microsoft.com/en-us/windows-hardware/drivers/stream/uvc-extensions-1-5)
//! - [Linux `uvcvideo` `UVCIOC_CTRL_QUERY`](https://docs.kernel.org/userspace-api/media/drivers/uvcvideo.html)

use super::V4l2Error;
use super::bus::{V4l2Device, V4l2DeviceInfo};
use super::controls::{V4l2ControlTable, ctrl_id};

/// USB vendor ID of Logitech (`046d`).
pub const LOGITECH_VENDOR_ID: u16 = 0x046d;

/// USB product ID of Logitech Brio 4K (`085e`).
pub const BRIO_4K_PRODUCT_ID: u16 = 0x085e;

/// Alternate USB product ID of Logitech Brio 4K (`086b`).
pub(crate) const BRIO_4K_ALT_PRODUCT_ID: u16 = 0x086b;

/// Maximum payload length in bytes permitted for a single `UVCIOC_CTRL_QUERY` request.
pub const MAX_XU_PAYLOAD_LEN: usize = 64;

/// Maximum byte length accepted when parsing a USB configuration descriptor blob from sysfs.
#[cfg(any(target_os = "linux", test))]
pub(crate) const MAX_USB_DESCRIPTOR_BYTES: usize = 65_536;

/// Maximum number of UVC extension units accepted from a single USB descriptor blob.
#[cfg(any(target_os = "linux", test))]
const MAX_EXTENSION_UNITS: usize = 64;

/// USB standard configuration descriptor type (`USB_DT_CONFIGURATION`).
#[cfg(any(target_os = "linux", test))]
const USB_DT_CONFIGURATION: u8 = 0x02;

/// USB standard interface descriptor type (`USB_DT_INTERFACE`).
#[cfg(any(target_os = "linux", test))]
const USB_DT_INTERFACE: u8 = 0x04;

/// USB standard interface association descriptor type (`USB_DT_INTERFACE_ASSOCIATION`).
#[cfg(any(target_os = "linux", test))]
const USB_DT_INTERFACE_ASSOCIATION: u8 = 0x0B;

/// USB video interface class code (`CC_VIDEO`).
#[cfg(any(target_os = "linux", test))]
const USB_CLASS_VIDEO: u8 = 0x0e;

/// UVC `VideoControl` interface subclass code (`SC_VIDEOCONTROL`).
#[cfg(any(target_os = "linux", test))]
const UVC_SC_VIDEOCONTROL: u8 = 0x01;

/// USB class-specific interface descriptor type (`CS_INTERFACE`).
#[cfg(any(target_os = "linux", test))]
const USB_DT_CS_INTERFACE: u8 = 0x24;

/// UVC `VideoControl` extension unit descriptor subtype (`UVC_VC_EXTENSION_UNIT`).
#[cfg(any(target_os = "linux", test))]
const UVC_VC_EXTENSION_UNIT: u8 = 0x06;

/// UVC `GET_INFO` bit indicating `GET_CUR` is supported by the control.
const UVC_GET_INFO_GET_CUR: u8 = 0x01;

/// UVC `GET_INFO` bit indicating `SET_CUR` is supported by the control.
const UVC_GET_INFO_SET_CUR: u8 = 0x02;

/// Logitech Brio video-pipe extension unit GUID (`49e40215-f434-47fe-b158-0e885023e51b`, wire LE).
pub(crate) const LOGITECH_BRIO_VIDEO_PIPE_GUID: [u8; 16] = [
    0x15, 0x02, 0xe4, 0x49, 0x34, 0xf4, 0xfe, 0x47, 0xb1, 0x58, 0x0e, 0x88, 0x50, 0x23, 0xe5, 0x1b,
];

/// Logitech Brio diagonal field-of-view control selector on [`LOGITECH_BRIO_VIDEO_PIPE_GUID`].
pub(crate) const BRIO_FOV_SELECTOR: u8 = 0x05;

/// Microsoft Camera Control XU GUID (`0f3f95dc-2632-4c4e-92c9-a04782f43bc8`, wire LE).
pub(crate) const MS_CAMERA_CONTROL_XU_GUID: [u8; 16] = [
    0xdc, 0x95, 0x3f, 0x0f, 0x32, 0x26, 0x4e, 0x4c, 0x92, 0xc9, 0xa0, 0x47, 0x82, 0xf4, 0x3b, 0xc8,
];

/// `MSXU_CONTROL_FACE_AUTHENTICATION` control selector on [`MS_CAMERA_CONTROL_XU_GUID`].
pub(crate) const MSXU_FACE_AUTH_SELECTOR: u8 = 0x06;

/// `MSXU_CONTROL_IR_TORCH` control selector on [`MS_CAMERA_CONTROL_XU_GUID`].
pub(crate) const MSXU_IR_TORCH_SELECTOR: u8 = 0x0a;

/// `MSXU_CONTROL_VIDEO_HDR` control selector on [`MS_CAMERA_CONTROL_XU_GUID`].
pub(crate) const MSXU_VIDEO_HDR_SELECTOR: u8 = 0x0d;

/// `MSXU_CONTROL_VIDEO_HDR` mode flag for HDR off.
const MSXU_HDR_OFF: u32 = 0x01;

/// `MSXU_CONTROL_VIDEO_HDR` mode flag for HDR on.
const MSXU_HDR_ON: u32 = 0x02;

/// `MSXU_CONTROL_IR_TORCH` mode flag for torch off.
const IR_TORCH_OFF: u32 = 0x01;

/// `MSXU_CONTROL_IR_TORCH` mode flag for always-on illumination.
const IR_TORCH_ALWAYS_ON: u32 = 0x02;

/// `MSXU_CONTROL_IR_TORCH` mode flag for alternating illumination.
const IR_TORCH_ALTERNATING: u32 = 0x04;

/// `MSXU_CONTROL_FACE_AUTHENTICATION` `D0` flag (off/normal illumination).
const FACE_AUTH_D0_OFF: u8 = 0x01;

/// `MSXU_CONTROL_FACE_AUTHENTICATION` `D1` flag (IR/alternative frame illumination).
const FACE_AUTH_D1_ON: u8 = 0x02;

/// `MSXU_CONTROL_FACE_AUTHENTICATION` `D2` flag (background subtraction).
const FACE_AUTH_D2_ALT: u8 = 0x04;

/// Maximum entry count in `MSXU_CONTROL_FACE_AUTHENTICATION` fitting inside [`MAX_XU_PAYLOAD_LEN`].
const MAX_FACE_AUTH_ENTRIES: usize = 7;

/// UVC Extension Unit request code passed to `UVCIOC_CTRL_QUERY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UvcXuRequest {
    /// `UVC_SET_CUR` (`0x01`).
    SetCur,
    /// `UVC_GET_CUR` (`0x81`).
    GetCur,
    /// `UVC_GET_MIN` (`0x82`).
    GetMin,
    /// `UVC_GET_MAX` (`0x83`).
    GetMax,
    /// `UVC_GET_RES` (`0x84`).
    GetRes,
    /// `UVC_GET_LEN` (`0x85`).
    GetLen,
    /// `UVC_GET_INFO` (`0x86`).
    GetInfo,
    /// `UVC_GET_DEF` (`0x87`).
    GetDef,
}

impl UvcXuRequest {
    /// Wire request code from the UVC 1.5 specification.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::SetCur => 0x01,
            Self::GetCur => 0x81,
            Self::GetMin => 0x82,
            Self::GetMax => 0x83,
            Self::GetRes => 0x84,
            Self::GetLen => 0x85,
            Self::GetInfo => 0x86,
            Self::GetDef => 0x87,
        }
    }
}

/// Parsed UVC `VideoControl` extension unit descriptor (`bDescriptorType = 0x24`,
/// `bDescriptorSubtype = 0x06`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvcExtensionUnit {
    /// Non-zero UVC unit ID (`bUnitID`).
    pub unit_id: u8,
    /// 16-byte extension unit GUID in USB little-endian wire order (`guidExtensionCode`).
    pub guid: [u8; 16],
    /// Number of controls advertised by this unit (`bNumControls`).
    pub num_controls: u8,
    /// Raw control availability bitmap (`bmControls`).
    pub controls_bitmap: Vec<u8>,
}

impl UvcExtensionUnit {
    /// Whether the 1-based control `selector` is advertised in `bmControls`.
    ///
    /// Per UVC 1.5 Table 3-15, `bNumControls` (`self.num_controls`) is the count of set bits in
    /// `bmControls`, not the maximum 1-based selector index (sparse bitmaps are valid).
    #[must_use]
    pub fn supports_selector(&self, selector: u8) -> bool {
        if selector == 0 {
            return false;
        }
        let bit_index = usize::from(selector - 1);
        let byte_index = bit_index / 8;
        let bit_mask = 1_u8 << (bit_index % 8);
        self.controls_bitmap
            .get(byte_index)
            .is_some_and(|byte| (byte & bit_mask) != 0)
    }
}

/// Logitech Brio 4K diagonal field-of-view preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrioFov {
    /// Narrow 65-degree diagonal field of view (wire byte `0x02`).
    Narrow65,
    /// Medium 78-degree diagonal field of view (wire byte `0x01`).
    Medium78,
    /// Wide 90-degree diagonal field of view (wire byte `0x00`).
    Wide90,
}

impl BrioFov {
    /// Construct a [`BrioFov`] from diagonal degrees (`65`, `78`, or `90`).
    #[must_use]
    pub const fn from_degrees(degrees: u16) -> Option<Self> {
        match degrees {
            65 => Some(Self::Narrow65),
            78 => Some(Self::Medium78),
            90 => Some(Self::Wide90),
            _ => None,
        }
    }

    /// Diagonal field of view in degrees (`65`, `78`, or `90`).
    #[must_use]
    pub const fn degrees(self) -> u16 {
        match self {
            Self::Narrow65 => 65,
            Self::Medium78 => 78,
            Self::Wide90 => 90,
        }
    }

    /// Logitech Brio XU wire byte written to selector `0x05` (`90 -> 0x00`, `78 -> 0x01`,
    /// `65 -> 0x02`).
    #[must_use]
    pub const fn wire_byte(self) -> u8 {
        match self {
            Self::Wide90 => 0x00,
            Self::Medium78 => 0x01,
            Self::Narrow65 => 0x02,
        }
    }
}

/// Desired infrared illuminator / emitter mode for UVC IR streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IrEmitterMode {
    /// Restore the device default illumination mode (`GET_DEF`).
    Auto,
    /// Force IR illumination on (`ALWAYS_ON` / `D1`, else `ALTERNATING` / `D2`).
    On,
    /// Request IR illumination off (`OFF` / `D0`), only when advertised in `GET_MAX`.
    Off,
}

/// Optional UVC/V4L2 hardware presets applied during [`super::V4l2Camera`] stream startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct V4l2HardwarePresets {
    /// Optional Logitech Brio 4K diagonal field-of-view preset.
    pub fov: Option<BrioFov>,
    /// Optional HDR toggle (`BACKLIGHT_COMPENSATION` on Brio 4K, else `MSXU_CONTROL_VIDEO_HDR`).
    pub hdr: Option<bool>,
    /// Optional IR illuminator mode (`MSXU_CONTROL_IR_TORCH`, else `MSXU_CONTROL_FACE_AUTHENTICATION`).
    pub ir_emitter: Option<IrEmitterMode>,
}

impl V4l2HardwarePresets {
    /// Whether no hardware presets are configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.fov.is_none() && self.hdr.is_none() && self.ir_emitter.is_none()
    }
}

/// Whether `info` identifies a Logitech Brio 4K (`046d:085e` or `046d:086b`).
#[must_use]
pub(crate) const fn is_brio_4k(info: &V4l2DeviceInfo) -> bool {
    matches!(info.vendor_id, Some(LOGITECH_VENDOR_ID))
        && matches!(
            info.product_id,
            Some(BRIO_4K_PRODUCT_ID | BRIO_4K_ALT_PRODUCT_ID)
        )
}

/// Parse one `UVC_VC_EXTENSION_UNIT` descriptor slice (`bDescriptorType = 0x24`,
/// `bDescriptorSubtype = 0x06`).
#[cfg(any(target_os = "linux", test))]
fn parse_xu_descriptor(desc: &[u8]) -> Result<UvcExtensionUnit, V4l2Error> {
    let [
        _len,
        _dtype,
        _subtype,
        unit_id,
        g0,
        g1,
        g2,
        g3,
        g4,
        g5,
        g6,
        g7,
        g8,
        g9,
        g10,
        g11,
        g12,
        g13,
        g14,
        g15,
        num_controls,
        nr_in_pins,
        ref tail @ ..,
    ] = *desc
    else {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit descriptor too short",
        ));
    };
    if unit_id == 0 {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit ID must be non-zero",
        ));
    }
    let Some((_in_pins, after_pins)) = tail.split_at_checked(usize::from(nr_in_pins)) else {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit input pins truncated",
        ));
    };
    let Some((&ctrl_size, after_size)) = after_pins.split_first() else {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit control size missing",
        ));
    };
    let Some((bitmap, rest)) = after_size.split_at_checked(usize::from(ctrl_size)) else {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit control bitmap truncated",
        ));
    };
    if rest.is_empty() {
        return Err(V4l2Error::InvalidFrame(
            "UVC extension unit string index missing",
        ));
    }
    Ok(UvcExtensionUnit {
        unit_id,
        guid: [
            g0, g1, g2, g3, g4, g5, g6, g7, g8, g9, g10, g11, g12, g13, g14, g15,
        ],
        num_controls,
        controls_bitmap: bitmap.to_vec(),
    })
}

/// Concrete `(bConfigurationValue, bInterfaceNumber)` scope used to isolate UVC Extension Units
/// belonging to one V4L2 video interface (and its Interface Association Descriptor).
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsbInterfaceScope {
    /// USB configuration value (`bConfigurationValue`).
    pub(crate) config: u8,
    /// USB interface number (`bInterfaceNumber`).
    pub(crate) interface: u8,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy)]
struct IadRange {
    first: u8,
    count: u8,
}

#[cfg(any(target_os = "linux", test))]
impl IadRange {
    fn contains(self, iface: u8) -> bool {
        (u16::from(self.first)..u16::from(self.first) + u16::from(self.count))
            .contains(&u16::from(iface))
    }
}

/// Total TLV parser extracting UVC `VideoControl` extension units from raw USB descriptors,
/// scoped to `scope` (`bConfigurationValue`, `bInterfaceNumber`, including interfaces sharing the
/// same Interface Association Descriptor).
///
/// Fails closed when no matching configuration descriptor precedes the `VideoControl` interface,
/// enforces [`MAX_USB_DESCRIPTOR_BYTES`] and [`MAX_EXTENSION_UNITS`], never panics on arbitrary
/// byte slices, and returns [`V4l2Error::InvalidFrame`] on oversized blobs, truncated TLVs,
/// `< 9`-byte configuration descriptors, too many XUs, or malformed XU records; malformed/short
/// IAD or interface descriptors reset active scope instead of activating parsing.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_usb_extension_units_for(
    descriptors: &[u8], scope: UsbInterfaceScope,
) -> Result<Vec<UvcExtensionUnit>, V4l2Error> {
    if descriptors.len() > MAX_USB_DESCRIPTOR_BYTES {
        return Err(V4l2Error::InvalidFrame(
            "USB descriptors exceed maximum size",
        ));
    }
    let mut units = Vec::new();
    let mut current_config: Option<u8> = None;
    let mut active_iad: Option<IadRange> = None;
    let mut in_video_control = false;
    let mut cursor = descriptors;
    while let Some(&len_byte) = cursor.first() {
        let desc_len = usize::from(len_byte);
        let Some((desc, rest)) = cursor.split_at_checked(desc_len) else {
            return Err(V4l2Error::InvalidFrame("truncated USB descriptor"));
        };
        let [_len, desc_type, ref sub @ ..] = *desc else {
            return Err(V4l2Error::InvalidFrame(
                "USB descriptor shorter than header",
            ));
        };
        if desc_type == USB_DT_CONFIGURATION {
            let [_, _, _, cfg, _, _, _, ..] = *sub else {
                return Err(V4l2Error::InvalidFrame(
                    "truncated USB configuration descriptor",
                ));
            };
            current_config = Some(cfg);
            active_iad = None;
            in_video_control = false;
        } else if desc_type == USB_DT_INTERFACE_ASSOCIATION {
            in_video_control = false;
            active_iad = match *sub {
                [first, count, _, _, _, _, ..] => Some(IadRange { first, count }),
                _ => None,
            };
        } else if desc_type == USB_DT_INTERFACE {
            if let [iface_num, _, _, class, subclass, _, _] = *sub {
                active_iad = active_iad.filter(|iad| iad.contains(iface_num));
                let is_vc = class == USB_CLASS_VIDEO && subclass == UVC_SC_VIDEOCONTROL;
                let in_scope = current_config == Some(scope.config)
                    && (iface_num == scope.interface
                        || active_iad.is_some_and(|iad| iad.contains(scope.interface)));
                in_video_control = is_vc && in_scope;
            } else {
                active_iad = None;
                in_video_control = false;
            }
        } else if in_video_control
            && desc_type == USB_DT_CS_INTERFACE
            && sub.first() == Some(&UVC_VC_EXTENSION_UNIT)
        {
            if units.len() >= MAX_EXTENSION_UNITS {
                return Err(V4l2Error::InvalidFrame("too many UVC extension units"));
            }
            units.push(parse_xu_descriptor(desc)?);
        }
        cursor = rest;
    }
    Ok(units)
}

/// Non-generic crate-internal target used by [`apply_hardware_presets`] so `llvm-cov` measures
/// one monomorphization without instantiation-group splitting.
pub(crate) trait XuControlTarget {
    /// Execute a UVC Extension Unit query on `unit` and `selector`.
    fn query_xu(
        &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
    ) -> Result<(), V4l2Error>;

    /// Write a standard V4L2 control value.
    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error>;
}

impl<D: V4l2Device> XuControlTarget for D {
    fn query_xu(
        &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
    ) -> Result<(), V4l2Error> {
        V4l2Device::query_xu(self, unit, selector, request, data)
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        V4l2Device::set_control(self, id, value)
    }
}

/// Locate the first extension unit matching `guid` that advertises 1-based `selector`.
fn find_xu<'a>(
    units: &'a [UvcExtensionUnit], guid: &[u8; 16], selector: u8,
) -> Option<&'a UvcExtensionUnit> {
    units
        .iter()
        .find(|unit| unit.guid == *guid && unit.supports_selector(selector))
}

/// Issue one XU query, propagating only [`V4l2Error::Disconnected`] and warning on any other error.
fn xu_query(
    target: &mut dyn XuControlTarget, unit: u8, selector: u8, request: UvcXuRequest,
    data: &mut [u8], control: &'static str,
) -> Result<bool, V4l2Error> {
    match target.query_xu(unit, selector, request, data) {
        Ok(()) => Ok(true),
        Err(V4l2Error::Disconnected) => Err(V4l2Error::Disconnected),
        Err(err) => {
            tracing::warn!(
                event = "v4l2_xu_query_failed",
                control,
                unit,
                selector,
                request = ?request,
                error = %err
            );
            Ok(false)
        }
    }
}

/// Read `UVC_GET_LEN` as a `usize` (`u16` little-endian wire payload).
fn xu_get_len(
    target: &mut dyn XuControlTarget, unit: u8, selector: u8, control: &'static str,
) -> Result<Option<usize>, V4l2Error> {
    let mut buf = [0_u8; 2];
    if !xu_query(
        target,
        unit,
        selector,
        UvcXuRequest::GetLen,
        &mut buf,
        control,
    )? {
        return Ok(None);
    }
    Ok(Some(usize::from(u16::from_le_bytes(buf))))
}

/// Read `UVC_GET_INFO` capability bits.
fn xu_get_info(
    target: &mut dyn XuControlTarget, unit: u8, selector: u8, control: &'static str,
) -> Result<Option<u8>, V4l2Error> {
    let mut buf = [0_u8; 1];
    if !xu_query(
        target,
        unit,
        selector,
        UvcXuRequest::GetInfo,
        &mut buf,
        control,
    )? {
        return Ok(None);
    }
    let [info] = buf;
    Ok(Some(info))
}

/// Verify an XU control matches `expected_len` (or predicate) and advertises `SET_CUR`.
fn probe_writable_xu(
    target: &mut dyn XuControlTarget, unit: u8, selector: u8, expected_len: usize,
    control: &'static str,
) -> Result<Option<u8>, V4l2Error> {
    let Some(len) = xu_get_len(target, unit, selector, control)? else {
        return Ok(None);
    };
    if len != expected_len {
        tracing::warn!(
            event = "v4l2_xu_unexpected_len",
            control,
            unit,
            selector,
            len,
            expected_len
        );
        return Ok(None);
    }
    let Some(info) = xu_get_info(target, unit, selector, control)? else {
        return Ok(None);
    };
    if (info & UVC_GET_INFO_SET_CUR) == 0 {
        tracing::warn!(event = "v4l2_xu_read_only", control, unit, selector, info);
        return Ok(None);
    }
    Ok(Some(info))
}

/// Apply the Logitech Brio 4K diagonal FOV preset.
fn apply_fov(
    target: &mut dyn XuControlTarget, info: &V4l2DeviceInfo, units: &[UvcExtensionUnit],
    fov: BrioFov,
) -> Result<(), V4l2Error> {
    if !is_brio_4k(info) {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "fov",
            reason = "not_brio_4k"
        );
        return Ok(());
    }
    let Some(unit) = find_xu(units, &LOGITECH_BRIO_VIDEO_PIPE_GUID, BRIO_FOV_SELECTOR) else {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "fov",
            reason = "xu_missing"
        );
        return Ok(());
    };
    let Some(cap) = probe_writable_xu(target, unit.unit_id, BRIO_FOV_SELECTOR, 1, "fov")? else {
        return Ok(());
    };
    let mut max = [0_u8; 1];
    if !xu_query(
        target,
        unit.unit_id,
        BRIO_FOV_SELECTOR,
        UvcXuRequest::GetMax,
        &mut max,
        "fov",
    )? {
        return Ok(());
    }
    let [max_val] = max;
    let desired = fov.wire_byte();
    if max_val < desired {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "fov",
            reason = "unsupported_value",
            requested = desired,
            max = max_val
        );
        return Ok(());
    }
    let mut write_buf = [desired];
    if !xu_query(
        target,
        unit.unit_id,
        BRIO_FOV_SELECTOR,
        UvcXuRequest::SetCur,
        &mut write_buf,
        "fov",
    )? {
        return Ok(());
    }
    if (cap & UVC_GET_INFO_GET_CUR) != 0 {
        let mut read_back = [0_u8; 1];
        if xu_query(
            target,
            unit.unit_id,
            BRIO_FOV_SELECTOR,
            UvcXuRequest::GetCur,
            &mut read_back,
            "fov",
        )? {
            let [actual] = read_back;
            if actual != desired {
                tracing::warn!(
                    event = "v4l2_xu_readback_mismatch",
                    control = "fov",
                    expected = desired,
                    actual
                );
            }
        }
    }
    Ok(())
}

/// Apply HDR via `V4L2_CID_BACKLIGHT_COMPENSATION` on Brio 4K, else `MSXU_CONTROL_VIDEO_HDR`.
fn apply_hdr(
    target: &mut dyn XuControlTarget, info: &V4l2DeviceInfo, controls: &V4l2ControlTable,
    units: &[UvcExtensionUnit], enabled: bool,
) -> Result<(), V4l2Error> {
    if is_brio_4k(info)
        && let Some(desc) = controls.get(ctrl_id::BACKLIGHT_COMPENSATION)
        && desc.is_writable()
        && desc.min <= 0
        && desc.max >= 1
    {
        return match target.set_control(ctrl_id::BACKLIGHT_COMPENSATION, i32::from(enabled)) {
            Ok(()) => Ok(()),
            Err(V4l2Error::Disconnected) => Err(V4l2Error::Disconnected),
            Err(err) => {
                tracing::warn!(event = "v4l2_preset_failed", control = "hdr", error = %err);
                Ok(())
            }
        };
    }
    let Some(unit) = find_xu(units, &MS_CAMERA_CONTROL_XU_GUID, MSXU_VIDEO_HDR_SELECTOR) else {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "hdr",
            reason = "unsupported"
        );
        return Ok(());
    };
    if probe_writable_xu(target, unit.unit_id, MSXU_VIDEO_HDR_SELECTOR, 4, "hdr")?.is_none() {
        return Ok(());
    }
    let mut max_buf = [0_u8; 4];
    if !xu_query(
        target,
        unit.unit_id,
        MSXU_VIDEO_HDR_SELECTOR,
        UvcXuRequest::GetMax,
        &mut max_buf,
        "hdr",
    )? {
        return Ok(());
    }
    let desired = if enabled { MSXU_HDR_ON } else { MSXU_HDR_OFF };
    let max_bits = u32::from_le_bytes(max_buf);
    if (max_bits & desired) == 0 {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "hdr",
            reason = "unsupported_value",
            requested = desired,
            max = max_bits
        );
        return Ok(());
    }
    let mut write_buf = desired.to_le_bytes();
    let _ = xu_query(
        target,
        unit.unit_id,
        MSXU_VIDEO_HDR_SELECTOR,
        UvcXuRequest::SetCur,
        &mut write_buf,
        "hdr",
    )?;
    Ok(())
}

/// Apply IR emitter mode through `MSXU_CONTROL_IR_TORCH` (`0x0A`).
fn apply_ir_torch(
    target: &mut dyn XuControlTarget, unit_id: u8, mode: IrEmitterMode,
) -> Result<(), V4l2Error> {
    if probe_writable_xu(target, unit_id, MSXU_IR_TORCH_SELECTOR, 8, "ir_emitter")?.is_none() {
        return Ok(());
    }
    let mut max_buf = [0_u8; 8];
    if !xu_query(
        target,
        unit_id,
        MSXU_IR_TORCH_SELECTOR,
        UvcXuRequest::GetMax,
        &mut max_buf,
        "ir_emitter",
    )? {
        return Ok(());
    }
    let [m0, m1, m2, m3, p0, p1, p2, p3] = max_buf;
    let max_mode = u32::from_le_bytes([m0, m1, m2, m3]);
    let max_power = u32::from_le_bytes([p0, p1, p2, p3]);
    let mut payload = match mode {
        IrEmitterMode::Auto => {
            let mut def = [0_u8; 8];
            if !xu_query(
                target,
                unit_id,
                MSXU_IR_TORCH_SELECTOR,
                UvcXuRequest::GetDef,
                &mut def,
                "ir_emitter",
            )? {
                return Ok(());
            }
            def
        }
        IrEmitterMode::On => {
            let selected = if (max_mode & IR_TORCH_ALWAYS_ON) != 0 {
                IR_TORCH_ALWAYS_ON
            } else if (max_mode & IR_TORCH_ALTERNATING) != 0 {
                IR_TORCH_ALTERNATING
            } else {
                tracing::warn!(
                    event = "v4l2_preset_ignored",
                    control = "ir_emitter",
                    reason = "torch_on_unsupported",
                    max = max_mode
                );
                return Ok(());
            };
            let mut def = [0_u8; 8];
            let def_power = if xu_query(
                target,
                unit_id,
                MSXU_IR_TORCH_SELECTOR,
                UvcXuRequest::GetDef,
                &mut def,
                "ir_emitter",
            )? {
                let [_, _, _, _, d0, d1, d2, d3] = def;
                u32::from_le_bytes([d0, d1, d2, d3])
            } else {
                0
            };
            let power = if def_power == 0 {
                max_power
            } else if max_power > 0 {
                def_power.min(max_power)
            } else {
                def_power
            };
            let [s0, s1, s2, s3] = selected.to_le_bytes();
            let [pw0, pw1, pw2, pw3] = power.to_le_bytes();
            [s0, s1, s2, s3, pw0, pw1, pw2, pw3]
        }
        IrEmitterMode::Off => {
            if (max_mode & IR_TORCH_OFF) == 0 {
                tracing::warn!(
                    event = "v4l2_preset_ignored",
                    control = "ir_emitter",
                    reason = "torch_off_unsupported",
                    max = max_mode
                );
                return Ok(());
            }
            let [s0, s1, s2, s3] = IR_TORCH_OFF.to_le_bytes();
            [s0, s1, s2, s3, 0, 0, 0, 0]
        }
    };
    let _ = xu_query(
        target,
        unit_id,
        MSXU_IR_TORCH_SELECTOR,
        UvcXuRequest::SetCur,
        &mut payload,
        "ir_emitter",
    )?;
    Ok(())
}

fn validate_face_auth_count<'a>(
    buf: &'a [u8], len: usize, reason: &'static str,
) -> Option<(u8, &'a [u8])> {
    let (&count_byte, tail) = buf.split_first()?;
    let count = usize::from(count_byte);
    if count == 0 || 1 + count * 8 > len {
        tracing::warn!(
            event = "v4l2_preset_ignored",
            control = "ir_emitter",
            reason,
            entries = count,
            len
        );
        return None;
    }
    Some((count_byte, tail))
}

fn build_face_auth_payload(
    mode: IrEmitterMode, len: usize, max_buf: &[u8], def_buf: &[u8],
) -> Option<Vec<u8>> {
    if mode == IrEmitterMode::Auto {
        let _ = validate_face_auth_count(def_buf, len, "invalid_face_auth_def")?;
        return Some(def_buf.to_vec());
    }
    let (count_byte, max_tail) = validate_face_auth_count(max_buf, len, "invalid_face_auth_max")?;
    let count = usize::from(count_byte);
    let mut out = Vec::with_capacity(len);
    out.push(count_byte);
    for entry in max_tail.as_chunks::<8>().0.iter().take(count) {
        let [iface, supported, ..] = *entry;
        let flag = match mode {
            IrEmitterMode::On if (supported & FACE_AUTH_D1_ON) != 0 => FACE_AUTH_D1_ON,
            IrEmitterMode::On if (supported & FACE_AUTH_D2_ALT) != 0 => FACE_AUTH_D2_ALT,
            IrEmitterMode::Off if (supported & FACE_AUTH_D0_OFF) != 0 => FACE_AUTH_D0_OFF,
            _ => {
                tracing::warn!(
                    event = "v4l2_preset_ignored",
                    control = "ir_emitter",
                    reason = "face_auth_mode_unsupported",
                    supported
                );
                return None;
            }
        };
        out.extend_from_slice(&[iface, flag, 0, 0, 0, 0, 0, 0]);
    }
    out.resize(len, 0);
    Some(out)
}

/// Apply IR emitter mode through `MSXU_CONTROL_FACE_AUTHENTICATION` (`0x06`).
///
/// Validates `len = 1 + 8 * n` (`1 <= n <= 7`), `GET_MAX`, and (for `Auto`) `GET_DEF`. For `Off`,
/// requires `D0` in every advertised entry so firmware lacking `D0` (such as Logitech Brio 4K)
/// never receives an unsupported `SET_CUR`.
fn apply_face_auth(
    target: &mut dyn XuControlTarget, unit_id: u8, mode: IrEmitterMode,
) -> Result<(), V4l2Error> {
    let Some(len) = xu_get_len(target, unit_id, MSXU_FACE_AUTH_SELECTOR, "ir_emitter")? else {
        return Ok(());
    };
    let max_entries = (len.saturating_sub(1)) / 8;
    if !(1..=MAX_FACE_AUTH_ENTRIES).contains(&max_entries) || 1 + 8 * max_entries != len {
        tracing::warn!(
            event = "v4l2_xu_unexpected_len",
            control = "ir_emitter",
            unit = unit_id,
            selector = MSXU_FACE_AUTH_SELECTOR,
            len
        );
        return Ok(());
    }
    let Some(info) = xu_get_info(target, unit_id, MSXU_FACE_AUTH_SELECTOR, "ir_emitter")? else {
        return Ok(());
    };
    if (info & UVC_GET_INFO_SET_CUR) == 0 {
        tracing::warn!(
            event = "v4l2_xu_read_only",
            control = "ir_emitter",
            unit = unit_id,
            selector = MSXU_FACE_AUTH_SELECTOR,
            info
        );
        return Ok(());
    }
    let mut max_buf = vec![0_u8; len];
    if !xu_query(
        target,
        unit_id,
        MSXU_FACE_AUTH_SELECTOR,
        UvcXuRequest::GetMax,
        &mut max_buf,
        "ir_emitter",
    )? {
        return Ok(());
    }
    let def_buf = if mode == IrEmitterMode::Auto {
        let mut buf = vec![0_u8; len];
        if !xu_query(
            target,
            unit_id,
            MSXU_FACE_AUTH_SELECTOR,
            UvcXuRequest::GetDef,
            &mut buf,
            "ir_emitter",
        )? {
            return Ok(());
        }
        buf
    } else {
        Vec::new()
    };
    let Some(mut payload) = build_face_auth_payload(mode, len, &max_buf, &def_buf) else {
        return Ok(());
    };
    let _ = xu_query(
        target,
        unit_id,
        MSXU_FACE_AUTH_SELECTOR,
        UvcXuRequest::SetCur,
        &mut payload,
        "ir_emitter",
    )?;
    Ok(())
}

/// Apply IR emitter mode using `MSXU_CONTROL_IR_TORCH`, falling back to
/// `MSXU_CONTROL_FACE_AUTHENTICATION`.
fn apply_ir_emitter(
    target: &mut dyn XuControlTarget, units: &[UvcExtensionUnit], mode: IrEmitterMode,
) -> Result<(), V4l2Error> {
    if let Some(unit) = find_xu(units, &MS_CAMERA_CONTROL_XU_GUID, MSXU_IR_TORCH_SELECTOR) {
        return apply_ir_torch(target, unit.unit_id, mode);
    }
    if let Some(unit) = find_xu(units, &MS_CAMERA_CONTROL_XU_GUID, MSXU_FACE_AUTH_SELECTOR) {
        return apply_face_auth(target, unit.unit_id, mode);
    }
    tracing::warn!(
        event = "v4l2_preset_ignored",
        control = "ir_emitter",
        reason = "xu_missing"
    );
    Ok(())
}

/// Apply configured hardware presets to an opened V4L2/UVC device before `STREAMON`.
///
/// Propagates only [`V4l2Error::Disconnected`]; every other unsupported or failing preset logs a
/// structured warning (without serials or secrets) and is ignored so streaming still starts.
pub(crate) fn apply_hardware_presets(
    target: &mut dyn XuControlTarget, info: &V4l2DeviceInfo, controls: &V4l2ControlTable,
    units: &[UvcExtensionUnit], presets: V4l2HardwarePresets,
) -> Result<(), V4l2Error> {
    if let Some(fov) = presets.fov {
        apply_fov(target, info, units, fov)?;
    }
    if let Some(hdr) = presets.hdr {
        apply_hdr(target, info, controls, units, hdr)?;
    }
    if let Some(ir_emitter) = presets.ir_emitter {
        apply_ir_emitter(target, units, ir_emitter)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use proptest::prelude::*;

    use super::*;
    use crate::transport::v4l2::bus::{V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE};
    use crate::transport::v4l2::controls::{V4l2ControlDesc, V4l2ControlKind};

    fn make_xu_desc(unit_id: u8, guid: [u8; 16], num_controls: u8, bitmap: &[u8]) -> Vec<u8> {
        let nr_in_pins = 1_u8;
        let b_length = 22 + usize::from(nr_in_pins) + 1 + bitmap.len() + 1;
        let mut out = Vec::with_capacity(b_length);
        out.push(u8::try_from(b_length).expect("desc len fits in u8"));
        out.push(USB_DT_CS_INTERFACE);
        out.push(UVC_VC_EXTENSION_UNIT);
        out.push(unit_id);
        out.extend_from_slice(&guid);
        out.push(num_controls);
        out.push(nr_in_pins);
        out.push(1); // baSourceID(1)
        out.push(u8::try_from(bitmap.len()).expect("bitmap len fits in u8"));
        out.extend_from_slice(bitmap);
        out.push(0); // iExtension
        out
    }

    fn brio_info(pid: u16) -> V4l2DeviceInfo {
        V4l2DeviceInfo {
            path: PathBuf::from("/dev/video0"),
            driver: "uvcvideo".into(),
            card: "Logitech BRIO".into(),
            bus_info: "usb-0000:00:14.0-1".into(),
            device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            vendor_id: Some(LOGITECH_VENDOR_ID),
            product_id: Some(pid),
            serial: None,
            usb_port: Some("1-2".into()),
            node_index: Some(0),
        }
    }

    fn non_brio_info() -> V4l2DeviceInfo {
        V4l2DeviceInfo {
            vendor_id: Some(0x1234),
            product_id: Some(0x5678),
            ..brio_info(BRIO_4K_PRODUCT_ID)
        }
    }

    fn make_brio_units() -> Vec<UvcExtensionUnit> {
        vec![
            UvcExtensionUnit {
                unit_id: 10,
                guid: LOGITECH_BRIO_VIDEO_PIPE_GUID,
                num_controls: 8,
                controls_bitmap: vec![0x10], // bit 4 -> selector 0x05
            },
            UvcExtensionUnit {
                unit_id: 12,
                guid: MS_CAMERA_CONTROL_XU_GUID,
                num_controls: 16,
                controls_bitmap: vec![0x20, 0x00], // bit 5 -> selector 0x06
            },
        ]
    }

    fn make_backlight_table(writable: bool, min: i32, max: i32) -> V4l2ControlTable {
        let mut table = V4l2ControlTable::new();
        table.insert(V4l2ControlDesc::new(
            ctrl_id::BACKLIGHT_COMPENSATION,
            V4l2ControlKind::Integer,
            min,
            max,
            1,
            1,
            !writable,
        ));
        table
    }

    #[derive(Default)]
    struct MockTarget {
        responses: std::collections::VecDeque<Result<Vec<u8>, V4l2Error>>,
        xu_writes: Vec<(u8, u8, Vec<u8>)>,
        ctrl_writes: Vec<(u32, i32)>,
        ctrl_error: Option<V4l2Error>,
    }

    impl MockTarget {
        fn push_ok(&mut self, bytes: &[u8]) {
            self.responses.push_back(Ok(bytes.to_vec()));
        }

        fn push_err(&mut self, err: V4l2Error) {
            self.responses.push_back(Err(err));
        }
    }

    impl XuControlTarget for MockTarget {
        fn query_xu(
            &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
        ) -> Result<(), V4l2Error> {
            let next = self
                .responses
                .pop_front()
                .expect("unexpected xu query in mock");
            match next {
                Ok(bytes) => {
                    if request == UvcXuRequest::SetCur {
                        self.xu_writes.push((unit, selector, data.to_vec()));
                    } else {
                        assert_eq!(bytes.len(), data.len(), "mock response len mismatch");
                        data.copy_from_slice(&bytes);
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            }
        }

        fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
            if let Some(err) = self.ctrl_error.clone() {
                return Err(err);
            }
            self.ctrl_writes.push((id, value));
            Ok(())
        }
    }

    #[test]
    fn request_codes_fov_conversions_and_selector_bitmap() {
        assert_eq!(UvcXuRequest::SetCur.code(), 0x01);
        assert_eq!(UvcXuRequest::GetCur.code(), 0x81);
        assert_eq!(UvcXuRequest::GetMin.code(), 0x82);
        assert_eq!(UvcXuRequest::GetMax.code(), 0x83);
        assert_eq!(UvcXuRequest::GetRes.code(), 0x84);
        assert_eq!(UvcXuRequest::GetLen.code(), 0x85);
        assert_eq!(UvcXuRequest::GetInfo.code(), 0x86);
        assert_eq!(UvcXuRequest::GetDef.code(), 0x87);

        assert_eq!(BrioFov::from_degrees(65), Some(BrioFov::Narrow65));
        assert_eq!(BrioFov::from_degrees(78), Some(BrioFov::Medium78));
        assert_eq!(BrioFov::from_degrees(90), Some(BrioFov::Wide90));
        assert_eq!(BrioFov::from_degrees(80), None);
        assert_eq!(BrioFov::Narrow65.degrees(), 65);
        assert_eq!(BrioFov::Medium78.degrees(), 78);
        assert_eq!(BrioFov::Wide90.degrees(), 90);
        assert_eq!(BrioFov::Wide90.wire_byte(), 0x00);
        assert_eq!(BrioFov::Medium78.wire_byte(), 0x01);
        assert_eq!(BrioFov::Narrow65.wire_byte(), 0x02);

        assert!(V4l2HardwarePresets::default().is_empty());
        assert!(
            !(V4l2HardwarePresets {
                fov: Some(BrioFov::Wide90),
                ..V4l2HardwarePresets::default()
            })
            .is_empty()
        );

        let unit = UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x20, 0x00],
        };
        assert!(!unit.supports_selector(0));
        assert!(!unit.supports_selector(5));
        assert!(unit.supports_selector(6));
        assert!(!unit.supports_selector(17));
        let short_bitmap = UvcExtensionUnit {
            num_controls: 24,
            ..unit
        };
        assert!(!short_bitmap.supports_selector(20));

        // Sparse bitmap matching real Logitech Brio 4K unit 12 (`bNumControls = 2`, selectors 6 & 9).
        let brio_u12 = UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 2,
            controls_bitmap: vec![0x20, 0x01],
        };
        for expected_yes in [6, 9] {
            assert!(
                brio_u12.supports_selector(expected_yes),
                "selector {expected_yes}"
            );
        }
        for expected_no in [0, 1, 2, 5, 10] {
            assert!(
                !brio_u12.supports_selector(expected_no),
                "selector {expected_no}"
            );
        }

        assert!(is_brio_4k(&brio_info(BRIO_4K_PRODUCT_ID)));
        assert!(is_brio_4k(&brio_info(BRIO_4K_ALT_PRODUCT_ID)));
        assert!(!is_brio_4k(&non_brio_info()));
    }

    #[test]
    fn parse_usb_extension_units_handles_brio_layout_and_errors() {
        let scope = UsbInterfaceScope {
            config: 1,
            interface: 0,
        };
        let mut blob = usb_cfg_desc(1).to_vec();
        // Non-XU VideoControl interface descriptor activates XU parsing.
        let vc_if = usb_iface_desc(0, UVC_SC_VIDEOCONTROL);
        blob.extend_from_slice(&vc_if);
        // Two-byte descriptor (skipped)
        blob.extend_from_slice(&[2, 0x24]);
        // Synthetic Brio-like XUs (8 units including unit 10 and unit 12)
        for uid in 3_u8..10 {
            blob.extend_from_slice(&make_xu_desc(uid, [uid; 16], 4, &[0x0f]));
        }
        blob.extend_from_slice(&make_xu_desc(10, LOGITECH_BRIO_VIDEO_PIPE_GUID, 8, &[0x10]));
        blob.extend_from_slice(&make_xu_desc(
            12,
            MS_CAMERA_CONTROL_XU_GUID,
            16,
            &[0x20, 0x00],
        ));
        // VideoStreaming VS_FORMAT_MJPEG shares 0x24/0x06 and is shorter than an XU; must be skipped.
        blob.extend_from_slice(&[9, USB_DT_INTERFACE, 1, 0, 1, USB_CLASS_VIDEO, 0x02, 0, 0]);
        blob.extend_from_slice(&[11, USB_DT_CS_INTERFACE, 0x06, 2, 20, 0, 1, 0, 0, 0, 0]);
        // AudioControl AC_FEATURE_UNIT shares 0x24/0x06 and must also be skipped.
        blob.extend_from_slice(&[9, USB_DT_INTERFACE, 2, 0, 0, 0x01, 0x01, 0, 0]);
        blob.extend_from_slice(&[8, USB_DT_CS_INTERFACE, 0x06, 5, 1, 1, 0, 0]);
        // New configuration descriptor resets `in_video_control`, and truncated 7/8-byte
        // interface descriptors must not activate XU parsing.
        blob.extend_from_slice(&vc_if);
        blob.extend_from_slice(&[9, USB_DT_CONFIGURATION, 0, 0, 1, 1, 0, 0x80, 50]);
        blob.extend_from_slice(&make_xu_desc(13, [0xaa; 16], 1, &[0x01]));
        blob.extend_from_slice(&[
            7,
            USB_DT_INTERFACE,
            0,
            0,
            1,
            USB_CLASS_VIDEO,
            UVC_SC_VIDEOCONTROL,
        ]);
        blob.extend_from_slice(&make_xu_desc(14, [0xbb; 16], 1, &[0x01]));
        blob.extend_from_slice(&[
            8,
            USB_DT_INTERFACE,
            0,
            0,
            1,
            USB_CLASS_VIDEO,
            UVC_SC_VIDEOCONTROL,
            0,
        ]);
        blob.extend_from_slice(&make_xu_desc(15, [0xcc; 16], 1, &[0x01]));
        let parsed = parse_usb_extension_units_for(&blob, scope).expect("parse synthetic brio");
        assert_eq!(parsed.len(), 9);
        let u10 = parsed.iter().find(|u| u.unit_id == 10).expect("unit 10");
        assert!(u10.supports_selector(BRIO_FOV_SELECTOR));
        let u12 = parsed.iter().find(|u| u.unit_id == 12).expect("unit 12");
        assert!(u12.supports_selector(MSXU_FACE_AUTH_SELECTOR));

        // Oversized blob rejected.
        let oversized = vec![0_u8; MAX_USB_DESCRIPTOR_BYTES + 1];
        assert!(parse_usb_extension_units_for(&oversized, scope).is_err());

        // Truncated descriptor.
        assert!(parse_usb_extension_units_for(&[10, 0x04, 0x00], scope).is_err());
        // Descriptor shorter than 2-byte header (0 and 1).
        assert!(parse_usb_extension_units_for(&[0, 0x24], scope).is_err());
        assert!(parse_usb_extension_units_for(&[1], scope).is_err());
        let with_vc = |body: &[u8]| {
            let mut out = usb_cfg_desc(1).to_vec();
            out.extend_from_slice(&vc_if);
            out.extend_from_slice(body);
            out
        };
        // Too many XUs.
        let mut too_many = usb_cfg_desc(1).to_vec();
        too_many.extend_from_slice(&vc_if);
        for i in 0..=MAX_EXTENSION_UNITS {
            let uid = u8::try_from((i % 200) + 1).expect("uid");
            too_many.extend_from_slice(&make_xu_desc(uid, [uid; 16], 1, &[0x01]));
        }
        assert!(parse_usb_extension_units_for(&too_many, scope).is_err());
        // XU descriptor too short (< 22 bytes).
        let mut short_xu = vec![20, USB_DT_CS_INTERFACE, UVC_VC_EXTENSION_UNIT];
        short_xu.resize(20, 0);
        assert!(parse_usb_extension_units_for(&with_vc(&short_xu), scope).is_err());
        // XU unit_id == 0.
        assert!(
            parse_usb_extension_units_for(&with_vc(&make_xu_desc(0, [1; 16], 1, &[1])), scope)
                .is_err()
        );
        // XU input pins truncated.
        let mut bad_pins = vec![24, USB_DT_CS_INTERFACE, UVC_VC_EXTENSION_UNIT, 1];
        bad_pins.extend_from_slice(&[0_u8; 16]);
        bad_pins.extend_from_slice(&[1, 5, 0, 0]);
        assert!(parse_usb_extension_units_for(&with_vc(&bad_pins), scope).is_err());
        // XU control size missing.
        let mut no_ctrl_size = vec![24, USB_DT_CS_INTERFACE, UVC_VC_EXTENSION_UNIT, 1];
        no_ctrl_size.extend_from_slice(&[0_u8; 16]);
        no_ctrl_size.extend_from_slice(&[1, 2, 0, 0]);
        assert!(parse_usb_extension_units_for(&with_vc(&no_ctrl_size), scope).is_err());
        // XU control bitmap truncated.
        let mut bad_bitmap = vec![24, USB_DT_CS_INTERFACE, UVC_VC_EXTENSION_UNIT, 1];
        bad_bitmap.extend_from_slice(&[0_u8; 16]);
        bad_bitmap.extend_from_slice(&[1, 0, 5, 0]);
        assert!(parse_usb_extension_units_for(&with_vc(&bad_bitmap), scope).is_err());
        // XU string index missing.
        let mut no_iext = vec![24, USB_DT_CS_INTERFACE, UVC_VC_EXTENSION_UNIT, 1];
        no_iext.extend_from_slice(&[0_u8; 16]);
        no_iext.extend_from_slice(&[1, 0, 1, 0]);
        assert!(parse_usb_extension_units_for(&with_vc(&no_iext), scope).is_err());
    }

    #[test]
    fn apply_fov_covers_success_warnings_and_disconnect() {
        let info = brio_info(BRIO_4K_PRODUCT_ID);
        let units = make_brio_units();
        let empty = V4l2ControlTable::new();

        // Non-Brio ignored with zero queries.
        let mut mock = MockTarget::default();
        apply_hardware_presets(
            &mut mock,
            &non_brio_info(),
            &empty,
            &units,
            V4l2HardwarePresets {
                fov: Some(BrioFov::Narrow65),
                ..V4l2HardwarePresets::default()
            },
        )
        .expect("non-brio ignore");
        assert_eq!(mock.xu_writes, Vec::new());

        // Missing XU ignored.
        apply_hardware_presets(
            &mut mock,
            &info,
            &empty,
            &[],
            V4l2HardwarePresets {
                fov: Some(BrioFov::Narrow65),
                ..V4l2HardwarePresets::default()
            },
        )
        .expect("missing xu ignore");

        // Happy path for Wide90, Medium78, Narrow65 with matching readback.
        for fov in [BrioFov::Wide90, BrioFov::Medium78, BrioFov::Narrow65] {
            let mut m = MockTarget::default();
            m.push_ok(&1_u16.to_le_bytes()); // GetLen
            m.push_ok(&[UVC_GET_INFO_GET_CUR | UVC_GET_INFO_SET_CUR]); // GetInfo
            m.push_ok(&[2]); // GetMax
            m.push_ok(&[]); // SetCur
            m.push_ok(&[fov.wire_byte()]); // GetCur
            apply_hardware_presets(
                &mut m,
                &info,
                &empty,
                &units,
                V4l2HardwarePresets {
                    fov: Some(fov),
                    ..V4l2HardwarePresets::default()
                },
            )
            .expect("fov apply");
            assert_eq!(m.xu_writes, vec![(10, 5, vec![fov.wire_byte()])]);
        }

        // Write-only (no GET_CUR) skips readback; readback mismatch warns cleanly.
        let mut wo = MockTarget::default();
        wo.push_ok(&1_u16.to_le_bytes());
        wo.push_ok(&[UVC_GET_INFO_SET_CUR]);
        wo.push_ok(&[2]);
        wo.push_ok(&[]);
        apply_fov(&mut wo, &info, &units, BrioFov::Medium78).expect("write-only");

        let mut mismatch = MockTarget::default();
        mismatch.push_ok(&1_u16.to_le_bytes());
        mismatch.push_ok(&[UVC_GET_INFO_GET_CUR | UVC_GET_INFO_SET_CUR]);
        mismatch.push_ok(&[2]);
        mismatch.push_ok(&[]);
        mismatch.push_ok(&[0]);
        apply_fov(&mut mismatch, &info, &units, BrioFov::Narrow65).expect("mismatch warns");
    }

    #[test]
    fn apply_fov_handles_errors_and_disconnect() {
        let info = brio_info(BRIO_4K_PRODUCT_ID);
        let units = make_brio_units();

        let mut get_cur_err = MockTarget::default();
        get_cur_err.push_ok(&1_u16.to_le_bytes());
        get_cur_err.push_ok(&[UVC_GET_INFO_GET_CUR | UVC_GET_INFO_SET_CUR]);
        get_cur_err.push_ok(&[2]);
        get_cur_err.push_ok(&[]);
        get_cur_err.push_err(V4l2Error::Unsupported);
        apply_fov(&mut get_cur_err, &info, &units, BrioFov::Narrow65).expect("get_cur err warns");

        // Error branches: GetLen err, wrong len, GetInfo err, read-only, GetMax err, max too low,
        // SetCur err, GetCur err, Disconnected propagation.
        let mut len_err = MockTarget::default();
        len_err.push_err(V4l2Error::Unsupported);
        apply_fov(&mut len_err, &info, &units, BrioFov::Narrow65).expect("len err");

        let mut bad_len = MockTarget::default();
        bad_len.push_ok(&2_u16.to_le_bytes());
        apply_fov(&mut bad_len, &info, &units, BrioFov::Narrow65).expect("bad len");

        let mut info_err = MockTarget::default();
        info_err.push_ok(&1_u16.to_le_bytes());
        info_err.push_err(V4l2Error::Unsupported);
        apply_fov(&mut info_err, &info, &units, BrioFov::Narrow65).expect("info err");

        let mut ro = MockTarget::default();
        ro.push_ok(&1_u16.to_le_bytes());
        ro.push_ok(&[UVC_GET_INFO_GET_CUR]);
        apply_fov(&mut ro, &info, &units, BrioFov::Narrow65).expect("ro");

        let mut max_err = MockTarget::default();
        max_err.push_ok(&1_u16.to_le_bytes());
        max_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        max_err.push_err(V4l2Error::Unsupported);
        apply_fov(&mut max_err, &info, &units, BrioFov::Narrow65).expect("max err");

        let mut max_low = MockTarget::default();
        max_low.push_ok(&1_u16.to_le_bytes());
        max_low.push_ok(&[UVC_GET_INFO_SET_CUR]);
        max_low.push_ok(&[1]);
        apply_fov(&mut max_low, &info, &units, BrioFov::Narrow65).expect("max low");

        let mut set_err = MockTarget::default();
        set_err.push_ok(&1_u16.to_le_bytes());
        set_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        set_err.push_ok(&[2]);
        set_err.push_err(V4l2Error::Busy);
        apply_fov(&mut set_err, &info, &units, BrioFov::Narrow65).expect("set err");

        let mut disc = MockTarget::default();
        disc.push_err(V4l2Error::Disconnected);
        assert_eq!(
            apply_fov(&mut disc, &info, &units, BrioFov::Narrow65),
            Err(V4l2Error::Disconnected)
        );
    }

    #[test]
    fn apply_hdr_covers_brio_backlight_msxu_fallback_and_errors() {
        let info = brio_info(BRIO_4K_PRODUCT_ID);
        let bl = make_backlight_table(true, 0, 1);

        // Brio backlight success, non-disconnect warning, disconnect propagation.
        let mut m = MockTarget::default();
        apply_hardware_presets(
            &mut m,
            &info,
            &bl,
            &[],
            V4l2HardwarePresets {
                hdr: Some(true),
                ..V4l2HardwarePresets::default()
            },
        )
        .expect("hdr bl on");
        assert_eq!(m.ctrl_writes, vec![(ctrl_id::BACKLIGHT_COMPENSATION, 1)]);

        m.ctrl_error = Some(V4l2Error::Busy);
        apply_hdr(&mut m, &info, &bl, &[], false).expect("hdr bl warn");
        m.ctrl_error = Some(V4l2Error::Disconnected);
        assert_eq!(
            apply_hdr(&mut m, &info, &bl, &[], false),
            Err(V4l2Error::Disconnected)
        );

        // Fallback to MSXU_VIDEO_HDR (0x0D).
        let hdr_units = vec![UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x00, 0x10], // bit 12 -> selector 0x0D
        }];
        let empty = V4l2ControlTable::new();
        let mut msxu_on = MockTarget::default();
        msxu_on.push_ok(&4_u16.to_le_bytes());
        msxu_on.push_ok(&[UVC_GET_INFO_SET_CUR]);
        msxu_on.push_ok(&(MSXU_HDR_OFF | MSXU_HDR_ON).to_le_bytes());
        msxu_on.push_ok(&[]);
        apply_hdr(&mut msxu_on, &non_brio_info(), &empty, &hdr_units, true).expect("msxu on");
        assert_eq!(
            msxu_on.xu_writes,
            vec![(
                12,
                MSXU_VIDEO_HDR_SELECTOR,
                MSXU_HDR_ON.to_le_bytes().to_vec()
            )]
        );

        let mut msxu_off = MockTarget::default();
        msxu_off.push_ok(&4_u16.to_le_bytes());
        msxu_off.push_ok(&[UVC_GET_INFO_SET_CUR]);
        msxu_off.push_ok(&(MSXU_HDR_OFF | MSXU_HDR_ON).to_le_bytes());
        msxu_off.push_ok(&[]);
        apply_hdr(&mut msxu_off, &non_brio_info(), &empty, &hdr_units, false).expect("msxu off");
        assert_eq!(
            msxu_off.xu_writes,
            vec![(
                12,
                MSXU_VIDEO_HDR_SELECTOR,
                MSXU_HDR_OFF.to_le_bytes().to_vec()
            )]
        );

        // MSXU missing, wrong len, max err, bit missing.
        let mut none = MockTarget::default();
        apply_hdr(&mut none, &non_brio_info(), &empty, &[], true).expect("missing");
        let mut bad_len = MockTarget::default();
        bad_len.push_ok(&2_u16.to_le_bytes());
        apply_hdr(&mut bad_len, &non_brio_info(), &empty, &hdr_units, true).expect("bad len");
        let mut max_err = MockTarget::default();
        max_err.push_ok(&4_u16.to_le_bytes());
        max_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        max_err.push_err(V4l2Error::Unsupported);
        apply_hdr(&mut max_err, &non_brio_info(), &empty, &hdr_units, true).expect("max err");
        let mut bit_missing = MockTarget::default();
        bit_missing.push_ok(&4_u16.to_le_bytes());
        bit_missing.push_ok(&[UVC_GET_INFO_SET_CUR]);
        bit_missing.push_ok(&MSXU_HDR_OFF.to_le_bytes());
        apply_hdr(&mut bit_missing, &non_brio_info(), &empty, &hdr_units, true)
            .expect("bit missing");
        assert_eq!(bit_missing.xu_writes, Vec::new());
    }

    #[test]
    fn apply_ir_emitter_covers_torch_paths() {
        let info = brio_info(BRIO_4K_PRODUCT_ID);
        let empty = V4l2ControlTable::new();

        // Missing XU ignored.
        let mut none = MockTarget::default();
        apply_hardware_presets(
            &mut none,
            &info,
            &empty,
            &[],
            V4l2HardwarePresets {
                ir_emitter: Some(IrEmitterMode::On),
                ..V4l2HardwarePresets::default()
            },
        )
        .expect("missing ir xu");

        // MSXU_IR_TORCH (0x0A).
        let torch_units = vec![UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x00, 0x02], // bit 9 -> selector 0x0A
        }];

        // Bad len.
        let mut t_bad = MockTarget::default();
        t_bad.push_ok(&4_u16.to_le_bytes());
        apply_ir_torch(&mut t_bad, 12, IrEmitterMode::On).expect("torch bad len");
        // Max err.
        let mut t_max_err = MockTarget::default();
        t_max_err.push_ok(&8_u16.to_le_bytes());
        t_max_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_max_err.push_err(V4l2Error::Unsupported);
        apply_ir_torch(&mut t_max_err, 12, IrEmitterMode::On).expect("torch max err");
        // Auto writes GetDef; Auto GetDef err ignored.
        let def_bytes = [0x01, 0, 0, 0, 0x05, 0, 0, 0];
        let mut t_auto = MockTarget::default();
        t_auto.push_ok(&8_u16.to_le_bytes());
        t_auto.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_auto.push_ok(&[0x07, 0, 0, 0, 0x10, 0, 0, 0]);
        t_auto.push_ok(&def_bytes);
        t_auto.push_ok(&[]);
        apply_ir_emitter(&mut t_auto, &torch_units, IrEmitterMode::Auto).expect("torch auto");
        assert_eq!(
            t_auto.xu_writes,
            vec![(12, MSXU_IR_TORCH_SELECTOR, def_bytes.to_vec())]
        );
        let mut t_auto_err = MockTarget::default();
        t_auto_err.push_ok(&8_u16.to_le_bytes());
        t_auto_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_auto_err.push_ok(&[0x07, 0, 0, 0, 0x10, 0, 0, 0]);
        t_auto_err.push_err(V4l2Error::Unsupported);
        apply_ir_torch(&mut t_auto_err, 12, IrEmitterMode::Auto).expect("torch auto err");
        // On picks ALWAYS_ON with def power.
        let mut t_on = MockTarget::default();
        t_on.push_ok(&8_u16.to_le_bytes());
        t_on.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_on.push_ok(&[0x07, 0, 0, 0, 0x10, 0, 0, 0]);
        t_on.push_ok(&[0x01, 0, 0, 0, 0x05, 0, 0, 0]);
        t_on.push_ok(&[]);
        apply_ir_torch(&mut t_on, 12, IrEmitterMode::On).expect("torch on");
        assert_eq!(
            t_on.xu_writes,
            vec![(
                12,
                MSXU_IR_TORCH_SELECTOR,
                vec![0x02, 0, 0, 0, 0x05, 0, 0, 0]
            )]
        );
        // On picks ALTERNATING with max power fallback when def query fails / power == 0.
        let mut t_alt = MockTarget::default();
        t_alt.push_ok(&8_u16.to_le_bytes());
        t_alt.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_alt.push_ok(&[0x04, 0, 0, 0, 0x0f, 0, 0, 0]);
        t_alt.push_err(V4l2Error::Unsupported);
        t_alt.push_ok(&[]);
        apply_ir_torch(&mut t_alt, 12, IrEmitterMode::On).expect("torch alt");
        assert_eq!(
            t_alt.xu_writes,
            vec![(
                12,
                MSXU_IR_TORCH_SELECTOR,
                vec![0x04, 0, 0, 0, 0x0f, 0, 0, 0]
            )]
        );
        // On unsupported when neither bit advertised.
        let mut t_on_no = MockTarget::default();
        t_on_no.push_ok(&8_u16.to_le_bytes());
        t_on_no.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_on_no.push_ok(&[0x01, 0, 0, 0, 0x0f, 0, 0, 0]);
        apply_ir_torch(&mut t_on_no, 12, IrEmitterMode::On).expect("torch on no");
        assert_eq!(t_on_no.xu_writes, Vec::new());
        // Off writes OFF + 0 power; unsupported when bit absent.
        let mut t_off = MockTarget::default();
        t_off.push_ok(&8_u16.to_le_bytes());
        t_off.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_off.push_ok(&[0x03, 0, 0, 0, 0x0f, 0, 0, 0]);
        t_off.push_ok(&[]);
        apply_ir_torch(&mut t_off, 12, IrEmitterMode::Off).expect("torch off");
        assert_eq!(
            t_off.xu_writes,
            vec![(12, MSXU_IR_TORCH_SELECTOR, vec![0x01, 0, 0, 0, 0, 0, 0, 0])]
        );
        let mut t_off_no = MockTarget::default();
        t_off_no.push_ok(&8_u16.to_le_bytes());
        t_off_no.push_ok(&[UVC_GET_INFO_SET_CUR]);
        t_off_no.push_ok(&[0x02, 0, 0, 0, 0x0f, 0, 0, 0]);
        apply_ir_torch(&mut t_off_no, 12, IrEmitterMode::Off).expect("torch off no");
        assert_eq!(t_off_no.xu_writes, Vec::new());
    }

    #[test]
    fn apply_ir_torch_clamps_def_power_to_max() {
        for (max_pow, def_pow, expected) in [(0x08_u8, 0x20_u8, 0x08_u8), (0x00, 0x05, 0x05)] {
            let mut target = MockTarget::default();
            target.push_ok(&8_u16.to_le_bytes());
            target.push_ok(&[UVC_GET_INFO_SET_CUR]);
            target.push_ok(&[0x02, 0, 0, 0, max_pow, 0, 0, 0]);
            target.push_ok(&[0x01, 0, 0, 0, def_pow, 0, 0, 0]);
            target.push_ok(&[]);
            apply_ir_torch(&mut target, 12, IrEmitterMode::On).expect("torch clamp");
            assert_eq!(
                target.xu_writes,
                vec![(
                    12,
                    MSXU_IR_TORCH_SELECTOR,
                    vec![0x02, 0, 0, 0, expected, 0, 0, 0]
                )]
            );
        }
    }

    #[test]
    fn apply_ir_emitter_covers_face_auth_errors() {
        let mut f_len_err = MockTarget::default();
        f_len_err.push_err(V4l2Error::Unsupported);
        apply_face_auth(&mut f_len_err, 12, IrEmitterMode::Auto).expect("fa len err");
        let mut f_bad_len = MockTarget::default();
        f_bad_len.push_ok(&10_u16.to_le_bytes());
        apply_face_auth(&mut f_bad_len, 12, IrEmitterMode::Auto).expect("fa bad len");
        let mut f_info_err = MockTarget::default();
        f_info_err.push_ok(&9_u16.to_le_bytes());
        f_info_err.push_err(V4l2Error::Unsupported);
        apply_face_auth(&mut f_info_err, 12, IrEmitterMode::Auto).expect("fa info err");
        let mut f_ro = MockTarget::default();
        f_ro.push_ok(&9_u16.to_le_bytes());
        f_ro.push_ok(&[UVC_GET_INFO_GET_CUR]);
        apply_face_auth(&mut f_ro, 12, IrEmitterMode::Auto).expect("fa ro");
        let mut f_max_err = MockTarget::default();
        f_max_err.push_ok(&9_u16.to_le_bytes());
        f_max_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_max_err.push_err(V4l2Error::Unsupported);
        apply_face_auth(&mut f_max_err, 12, IrEmitterMode::Auto).expect("fa max err");
        let mut f_def_err = MockTarget::default();
        f_def_err.push_ok(&9_u16.to_le_bytes());
        f_def_err.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_def_err.push_ok(&[1, 2, 0x02, 0, 0, 0, 0, 0, 0]);
        f_def_err.push_err(V4l2Error::Unsupported);
        apply_face_auth(&mut f_def_err, 12, IrEmitterMode::Auto).expect("fa def err");
        let mut f_bad_cnt = MockTarget::default();
        f_bad_cnt.push_ok(&9_u16.to_le_bytes());
        f_bad_cnt.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_bad_cnt.push_ok(&[1, 2, 0x02, 0, 0, 0, 0, 0, 0]);
        f_bad_cnt.push_ok(&[0, 2, 0x02, 0, 0, 0, 0, 0, 0]);
        apply_face_auth(&mut f_bad_cnt, 12, IrEmitterMode::Auto).expect("fa zero def count");
        let mut f_huge_cnt = MockTarget::default();
        f_huge_cnt.push_ok(&9_u16.to_le_bytes());
        f_huge_cnt.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_huge_cnt.push_ok(&[2, 2, 0x02, 0, 0, 0, 0, 0, 0]);
        apply_face_auth(&mut f_huge_cnt, 12, IrEmitterMode::On).expect("fa max count > len");
    }

    #[test]
    fn apply_ir_emitter_covers_face_auth_paths() {
        let fa_units = make_brio_units();

        // Auto queries and writes validated GetDef verbatim.
        let fa_def = [1, 2, 0x02, 0, 0, 0, 0, 0, 0];
        let mut f_auto = MockTarget::default();
        f_auto.push_ok(&9_u16.to_le_bytes());
        f_auto.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_auto.push_ok(&fa_def);
        f_auto.push_ok(&fa_def);
        f_auto.push_ok(&[]);
        apply_ir_emitter(&mut f_auto, &fa_units, IrEmitterMode::Auto).expect("fa auto");
        assert_eq!(
            f_auto.xu_writes,
            vec![(12, MSXU_FACE_AUTH_SELECTOR, fa_def.to_vec())]
        );

        // Multi-entry On picks D1 on entry 0 and D2 on entry 1 without querying GetDef.
        let fa_max_multi = [
            2, 2, 0x02, 0, 0, 0, 0, 0, 0, // entry 0: D1
            4, 0x04, 0, 0, 0, 0, 0, 0, // entry 1: D2
        ];
        let mut f_on = MockTarget::default();
        f_on.push_ok(&17_u16.to_le_bytes());
        f_on.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_on.push_ok(&fa_max_multi);
        f_on.push_ok(&[]);
        apply_face_auth(&mut f_on, 12, IrEmitterMode::On).expect("fa multi on");
        assert_eq!(
            f_on.xu_writes,
            vec![(12, MSXU_FACE_AUTH_SELECTOR, fa_max_multi.to_vec())]
        );

        // On unsupported when neither D1 nor D2 is advertised.
        let mut f_on_no = MockTarget::default();
        f_on_no.push_ok(&9_u16.to_le_bytes());
        f_on_no.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_on_no.push_ok(&[1, 2, 0x01, 0, 0, 0, 0, 0, 0]);
        apply_face_auth(&mut f_on_no, 12, IrEmitterMode::On).expect("fa on blocked");
        assert_eq!(f_on_no.xu_writes, Vec::new());

        // Off blocked when D0 absent (live Brio 4K firmware case) — zero SET_CUR issued.
        let mut f_off_blocked = MockTarget::default();
        f_off_blocked.push_ok(&9_u16.to_le_bytes());
        f_off_blocked.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_off_blocked.push_ok(&[1, 2, 0x02, 0, 0, 0, 0, 0, 0]);
        apply_face_auth(&mut f_off_blocked, 12, IrEmitterMode::Off).expect("fa off blocked");
        assert_eq!(f_off_blocked.xu_writes, Vec::new());

        // Off succeeds when every entry advertises D0 without querying GetDef.
        let fa_max_d0 = [
            2, 2, 0x03, 0, 0, 0, 0, 0, 0, // entry 0 supports D0|D1
            4, 0x01, 0, 0, 0, 0, 0, 0, // entry 1 supports D0
        ];
        let mut f_off_ok = MockTarget::default();
        f_off_ok.push_ok(&17_u16.to_le_bytes());
        f_off_ok.push_ok(&[UVC_GET_INFO_SET_CUR]);
        f_off_ok.push_ok(&fa_max_d0);
        f_off_ok.push_ok(&[]);
        apply_face_auth(&mut f_off_ok, 12, IrEmitterMode::Off).expect("fa off ok");
        assert_eq!(
            f_off_ok.xu_writes,
            vec![(
                12,
                MSXU_FACE_AUTH_SELECTOR,
                vec![2, 2, 0x01, 0, 0, 0, 0, 0, 0, 4, 0x01, 0, 0, 0, 0, 0, 0]
            )]
        );
        // Empty max_buf / def_buf return None directly.
        assert_eq!(
            build_face_auth_payload(IrEmitterMode::Auto, 9, &[], &[]),
            None
        );
        assert_eq!(
            build_face_auth_payload(IrEmitterMode::On, 9, &[], &[]),
            None
        );
    }

    fn assert_disconnect_at_every_step(
        info: &V4l2DeviceInfo, units: &[UvcExtensionUnit], presets: V4l2HardwarePresets,
        steps: &[&[u8]],
    ) {
        let empty = V4l2ControlTable::new();
        for fail_at in 0..steps.len() {
            let mut mock = MockTarget::default();
            for (idx, bytes) in steps.iter().enumerate() {
                if idx == fail_at {
                    mock.push_err(V4l2Error::Disconnected);
                } else {
                    mock.push_ok(bytes);
                }
            }
            assert_eq!(
                apply_hardware_presets(&mut mock, info, &empty, units, presets),
                Err(V4l2Error::Disconnected),
                "expected Disconnected at step {fail_at} for {presets:?}"
            );
        }
    }

    #[test]
    fn xu_warnings_and_disconnect_propagation_cover_every_branch() {
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::io::sink)
                .finish(),
        );
        tracing::dispatcher::with_default(&dispatch, || {
            apply_fov_covers_success_warnings_and_disconnect();
            apply_fov_handles_errors_and_disconnect();
            apply_hdr_covers_brio_backlight_msxu_fallback_and_errors();
            apply_ir_emitter_covers_torch_paths();
            apply_ir_emitter_covers_face_auth_errors();
            apply_ir_emitter_covers_face_auth_paths();
        });

        let brio = brio_info(BRIO_4K_PRODUCT_ID);
        let non_brio = non_brio_info();
        let brio_units = make_brio_units();
        let hdr_units = vec![UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x00, 0x10],
        }];
        let torch_units = vec![UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x00, 0x02],
        }];
        let rw = [UVC_GET_INFO_GET_CUR | UVC_GET_INFO_SET_CUR];
        let fa_def = [1, 2, 0x02, 0, 0, 0, 0, 0, 0];

        assert_disconnect_at_every_step(
            &brio,
            &brio_units,
            V4l2HardwarePresets {
                fov: Some(BrioFov::Narrow65),
                ..V4l2HardwarePresets::default()
            },
            &[&1_u16.to_le_bytes(), &rw, &[2], &[], &[2]],
        );
        assert_disconnect_at_every_step(
            &non_brio,
            &hdr_units,
            V4l2HardwarePresets {
                hdr: Some(true),
                ..V4l2HardwarePresets::default()
            },
            &[&4_u16.to_le_bytes(), &rw, &MSXU_HDR_ON.to_le_bytes(), &[]],
        );
        for mode in [IrEmitterMode::Auto, IrEmitterMode::On] {
            assert_disconnect_at_every_step(
                &non_brio,
                &torch_units,
                V4l2HardwarePresets {
                    ir_emitter: Some(mode),
                    ..V4l2HardwarePresets::default()
                },
                &[
                    &8_u16.to_le_bytes(),
                    &rw,
                    &[0x07, 0, 0, 0, 0x10, 0, 0, 0],
                    &[0x01, 0, 0, 0, 0x05, 0, 0, 0],
                    &[],
                ],
            );
        }
        assert_disconnect_at_every_step(
            &brio,
            &brio_units,
            V4l2HardwarePresets {
                ir_emitter: Some(IrEmitterMode::Auto),
                ..V4l2HardwarePresets::default()
            },
            &[&9_u16.to_le_bytes(), &rw, &fa_def, &fa_def, &[]],
        );
    }

    fn usb_cfg_desc(cfg_val: u8) -> [u8; 9] {
        [9_u8, USB_DT_CONFIGURATION, 0, 0, 4, cfg_val, 0, 0x80, 50]
    }

    fn usb_iad_desc(first: u8, count: u8) -> [u8; 8] {
        [
            8_u8,
            USB_DT_INTERFACE_ASSOCIATION,
            first,
            count,
            USB_CLASS_VIDEO,
            0x03,
            0,
            0,
        ]
    }

    fn usb_iface_desc(num: u8, subclass: u8) -> [u8; 9] {
        [
            9_u8,
            USB_DT_INTERFACE,
            num,
            0,
            1,
            USB_CLASS_VIDEO,
            subclass,
            0,
            0,
        ]
    }

    fn xu_ids(units: Vec<UvcExtensionUnit>) -> Vec<u8> {
        units.into_iter().map(|u| u.unit_id).collect()
    }

    #[test]
    fn parse_usb_extension_units_for_scopes_by_config_interface_and_iad() {
        // Multi-config, dual-IAD (RGB VC=0/VS=1, IR VC=2/VS=3) layout.
        let mut blob = Vec::new();
        blob.extend_from_slice(&usb_cfg_desc(1));
        blob.extend_from_slice(&usb_iad_desc(0, 2));
        blob.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        blob.extend_from_slice(&make_xu_desc(10, LOGITECH_BRIO_VIDEO_PIPE_GUID, 8, &[0x10]));
        blob.extend_from_slice(&usb_iface_desc(1, 0x02));
        blob.extend_from_slice(&usb_iad_desc(2, 2));
        blob.extend_from_slice(&usb_iface_desc(2, UVC_SC_VIDEOCONTROL));
        blob.extend_from_slice(&make_xu_desc(
            12,
            MS_CAMERA_CONTROL_XU_GUID,
            16,
            &[0x20, 0x00],
        ));
        blob.extend_from_slice(&usb_iface_desc(3, 0x02));
        // Second configuration reuses interface 0 with a different unit ID.
        blob.extend_from_slice(&usb_cfg_desc(2));
        blob.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        blob.extend_from_slice(&make_xu_desc(20, [0x20; 16], 1, &[0x01]));

        let scope = |config: u8, interface: u8| UsbInterfaceScope { config, interface };
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(1, 0)).unwrap()),
            vec![10]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(1, 1)).unwrap()),
            vec![10]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(1, 2)).unwrap()),
            vec![12]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(1, 3)).unwrap()),
            vec![12]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(2, 0)).unwrap()),
            vec![20]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&blob, scope(2, 2)).unwrap()),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn parse_usb_extension_units_for_clears_stale_iad_and_handles_missing_config() {
        let scope = |config: u8, interface: u8| UsbInterfaceScope { config, interface };
        // Interface outside active IAD clears it so subsequent VC does not match the prior IAD.
        let mut cleared_iad = Vec::new();
        cleared_iad.extend_from_slice(&usb_cfg_desc(1));
        cleared_iad.extend_from_slice(&usb_iad_desc(0, 2));
        cleared_iad.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        cleared_iad.extend_from_slice(&make_xu_desc(10, [0x10; 16], 1, &[0x01]));
        cleared_iad.extend_from_slice(&usb_iface_desc(2, UVC_SC_VIDEOCONTROL));
        cleared_iad.extend_from_slice(&make_xu_desc(11, [0x11; 16], 1, &[0x01]));
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&cleared_iad, scope(1, 1)).unwrap()),
            vec![10]
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&cleared_iad, scope(1, 2)).unwrap()),
            vec![11]
        );

        // Short/malformed IAD clears active_iad safely.
        let mut short_iad = Vec::new();
        short_iad.extend_from_slice(&usb_cfg_desc(1));
        short_iad.extend_from_slice(&usb_iad_desc(0, 2));
        short_iad.extend_from_slice(&[
            6,
            USB_DT_INTERFACE_ASSOCIATION,
            0,
            2,
            USB_CLASS_VIDEO,
            0x03,
        ]);
        short_iad.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        short_iad.extend_from_slice(&make_xu_desc(10, [0x10; 16], 1, &[0x01]));
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&short_iad, scope(1, 1)).unwrap()),
            Vec::<u8>::new()
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&short_iad, scope(1, 0)).unwrap()),
            vec![10]
        );

        // An IAD resets `in_video_control` so trailing CS_INTERFACE XUs are not attributed.
        let mut iad_resets_vc = Vec::new();
        iad_resets_vc.extend_from_slice(&usb_cfg_desc(1));
        iad_resets_vc.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        iad_resets_vc.extend_from_slice(&usb_iad_desc(0, 2));
        iad_resets_vc.extend_from_slice(&make_xu_desc(10, [0x10; 16], 1, &[0x01]));
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&iad_resets_vc, scope(1, 0)).unwrap()),
            Vec::<u8>::new()
        );

        // A malformed interface descriptor clears `active_iad`.
        let mut bad_iface_clears_iad = Vec::new();
        bad_iface_clears_iad.extend_from_slice(&usb_cfg_desc(1));
        bad_iface_clears_iad.extend_from_slice(&usb_iad_desc(0, 2));
        bad_iface_clears_iad.extend_from_slice(&[5, USB_DT_INTERFACE, 0, 0, 1]);
        bad_iface_clears_iad.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        bad_iface_clears_iad.extend_from_slice(&make_xu_desc(10, [0x10; 16], 1, &[0x01]));
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&bad_iface_clears_iad, scope(1, 1)).unwrap()),
            Vec::<u8>::new()
        );
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&bad_iface_clears_iad, scope(1, 0)).unwrap()),
            vec![10]
        );

        // Missing configuration descriptor fails closed; truncated config descriptor returns Err.
        let mut no_cfg = Vec::new();
        no_cfg.extend_from_slice(&usb_iface_desc(0, UVC_SC_VIDEOCONTROL));
        no_cfg.extend_from_slice(&make_xu_desc(10, [0x10; 16], 1, &[0x01]));
        assert_eq!(
            xu_ids(parse_usb_extension_units_for(&no_cfg, scope(1, 0)).unwrap()),
            Vec::<u8>::new()
        );
        assert!(matches!(
            parse_usb_extension_units_for(&[6, USB_DT_CONFIGURATION, 0, 0, 1, 1], scope(1, 0)),
            Err(V4l2Error::InvalidFrame(_))
        ));

        // IAD ranges reaching interface 255 match without u8 overflow.
        for (first, count, vc_iface, unit_id) in [(254_u8, 2_u8, 254_u8, 30_u8), (255, 1, 255, 31)]
        {
            let mut high_iad = Vec::new();
            high_iad.extend_from_slice(&usb_cfg_desc(1));
            high_iad.extend_from_slice(&usb_iad_desc(first, count));
            high_iad.extend_from_slice(&usb_iface_desc(vc_iface, UVC_SC_VIDEOCONTROL));
            high_iad.extend_from_slice(&make_xu_desc(unit_id, [unit_id; 16], 1, &[0x01]));
            assert_eq!(
                xu_ids(parse_usb_extension_units_for(&high_iad, scope(1, 255)).unwrap()),
                vec![unit_id]
            );
        }
    }

    proptest! {
        #[test]
        fn parse_usb_extension_units_never_panics(
            bytes in proptest::collection::vec(any::<u8>(), 0..512),
            cfg in any::<u8>(),
            iface in any::<u8>(),
        ) {
            let _ = parse_usb_extension_units_for(
                &bytes,
                UsbInterfaceScope {
                    config: cfg,
                    interface: iface,
                },
            );
        }

        #[test]
        fn build_face_auth_payload_never_panics(
            mode_idx in 0_u8..3,
            len in 0_usize..=MAX_XU_PAYLOAD_LEN,
            max_buf in proptest::collection::vec(any::<u8>(), 0..=MAX_XU_PAYLOAD_LEN),
            def_buf in proptest::collection::vec(any::<u8>(), 0..=MAX_XU_PAYLOAD_LEN),
        ) {
            let mode = match mode_idx {
                0 => IrEmitterMode::Auto,
                1 => IrEmitterMode::On,
                _ => IrEmitterMode::Off,
            };
            let _ = build_face_auth_payload(mode, len, &max_buf, &def_buf);
        }
    }
}
