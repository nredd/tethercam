//! A simulated Sony body: the SDIO extension on top of [`SimCamera`].
//!
//! [`sony_camera`] builds a [`SimCamera`] with a stateful [`Responder`] that speaks the extension
//! as the references describe it, for either protocol generation:
//! - `SDIOConnect` must run phase 1, phase 2, `SDIOGetExtDeviceInfo`, phase 3, in order; every
//!   other extension operation answers `GeneralError` until phase 3 is done
//! - `SDIOGetExtDeviceInfo` answers the lower of the requested and the body's own version, and
//!   can answer busy or empty first
//! - `SDIOGetAllExtDevicePropInfo` encodes the property table in the layout of the negotiated
//!   generation (the 2.00 table also lists the shutter controls, as the real body does). For
//!   [`SonySimConfig::warmup_reads`] reads, values read as zero and live view is not ready, as on
//!   the measured a7 III right after connecting
//! - Property and control writes validate and apply; a property change emits the
//!   property-changed event
//! - Live view (`0xFFFFC002`) fails with `InvalidObjectHandle` until ready, then (optionally
//!   after `AccessDenied` answers) serves a header and the configured JPEG
//! - A full shutter press makes one or more sequential objects appear in camera memory (`0xD215`
//!   reads `0x8001`) at handle `0xFFFFC001`, with an object-added event if configured;
//!   downloading each object pops it until memory returns to `0`. Optional initial busy reads
//!   hold `0xD215` at `1` before transitioning to `0x8001` or `0`, and optional autofocus holds
//!   `0xD213` at `1` until the configured polls complete while the shutter remains pressed
//! - A new session starts the extension over, as a real body does. Abandoning a session still
//!   wedges the pipe, which [`SimCamera`] models
//!
//! This module speaks raw codes and has no dependency on the driver in [`crate::sony`], so the
//! driver is tested against an independent implementation of the protocol.
//!
//! References:
//! - libgphoto2 `camlibs/ptp2/ptp.c`, `library.c` (Sony sections)
//! - `watsonmw/alphawire` `src/aw/aw-control.c`

use std::sync::{Arc, Mutex, PoisonError};

use super::{Reply, Responder, SimCamera};
use crate::ptp::codes::FORMAT_EXIF_JPEG;
use crate::ptp::session::code;
use crate::ptp::{
    CodecError, DataType, DeviceInfo, DevicePropCode, EventCode, ObjectInfo, OperationCode, Reader,
    ResponseCode, Value, Writer,
};

const SDIO_CONNECT: u16 = 0x9201;
const SDIO_GET_EXT_DEVICE_INFO: u16 = 0x9202;
const SDIO_SET_EXT_DEVICE_PROP_VALUE: u16 = 0x9205;
const SDIO_CONTROL_DEVICE: u16 = 0x9207;
const SDIO_GET_ALL_EXT_DEVICE_PROP_INFO: u16 = 0x9209;
const GET_OBJECT_INFO: u16 = OperationCode::GET_OBJECT_INFO.code();
const GET_OBJECT: u16 = OperationCode::GET_OBJECT.code();
const OBJECT_ADDED: u16 = 0xC201;
const PROPERTY_CHANGED: u16 = 0xC203;
const LIVE_VIEW_HANDLE: u32 = 0xFFFF_C002;
const CAPTURED_HANDLE: u32 = 0xFFFF_C001;
const INVALID_OBJECT_HANDLE: u16 = ResponseCode::INVALID_OBJECT_HANDLE.code();
const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
const DEVICE_PROP_NOT_SUPPORTED: u16 = ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code();
const INVALID_DEVICE_PROP_VALUE: u16 = ResponseCode::INVALID_DEVICE_PROP_VALUE.code();
const COMPRESSION_SETTING: u16 = DevicePropCode::COMPRESSION_SETTING.code();
const EXPOSURE_TIME: u16 = DevicePropCode::EXPOSURE_TIME.code();
const STILL_CAPTURE_MODE: u16 = DevicePropCode::STILL_CAPTURE_MODE.code();

const POWER_SOURCE: u16 = 0xD03A;
const SILENT_MODE: u16 = 0xD0DB;
const SHUTTER_TYPE: u16 = 0xD0DF;
const USB_POWER_SUPPLY: u16 = 0xD150;
const COPYRIGHT: u16 = 0xD1CF;
const ASPECT_RATIO: u16 = 0xD211;
const COLOR_TEMPERATURE: u16 = 0xD20F;
const BATTERY_INDICATOR: u16 = 0xD20E;
const BATTERY_REMAINING: u16 = 0xD218;
const FOCUS_INDICATION: u16 = 0xD213;
const OBJECT_IN_MEMORY: u16 = 0xD215;
const LIVE_VIEW_STATUS: u16 = 0xD221;
const PRIORITY_MODE: u16 = 0xD25A;
const HALF_PRESS: u16 = 0xD2C1;
const FULL_PRESS: u16 = 0xD2C2;
const CAMERA_POWER_STATUS: u16 = 0xE0AF;

/// Value of `0xD215` while capture or write is still in progress.
const OBJECT_BUSY: u16 = 1;

/// Value of `0xD215` while an image waits in memory.
const IMAGE_READY: u16 = 0x8001;

/// How the body reports live view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveViewMode {
    /// Live view works, once the warm-up reads are done.
    Works,
    /// The status property reads "not supported".
    Unsupported,
    /// The body has no live-view status property at all.
    Absent,
}

/// How the simulated body handles silent-shooting property writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilentWrites {
    /// Apply accepted writes to the property table.
    Apply,
    /// Acknowledge writes without changing the properties.
    Ignore,
    /// Apply `SHUTTER_TYPE` writes while resetting `SILENT_MODE` to `Off` (`1`), modeling a
    /// conflicting post-write state.
    ConflictOnShutterWrite,
}

/// What the shutter controls do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutter {
    /// A full press captures an image at once.
    Works,
    /// The body does not list the shutter controls.
    NoControls,
    /// The controls exist but no image ever appears.
    NoImage,
    /// The image only appears once the full press is released.
    AfterRelease,
    /// Presses work, but the body answers `DeviceBusy` to every release.
    ReleaseRefused,
    /// Presses fail with the given PTP response code (for example `0x200F` in Movie mode), while
    /// shutter releases still succeed cleanly.
    PressRefused(u16),
    /// Both shutter presses and shutter releases fail with the given PTP response code.
    PressAndReleaseRefused(u16),
}

/// How the body answers a request for protocol version 3.00 in `SDIOGetExtDeviceInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version300 {
    /// Answers with its own version, the lower of the two.
    Negotiates,
    /// Answers with this non-OK response code and stays connected.
    Rejects(u16),
    /// Answers this non-OK response code to every version, so no fallback can succeed.
    RefusesAll(u16),
    /// Stalls the bulk pipe, as a body that mishandles the request may.
    Stalls,
}

/// Whether the body has a priority-mode property the host can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// The property exists and is writable, as `libgphoto2` expects.
    Writable,
    /// The body has no such property.
    Absent,
}

/// A malformed answer the body gives, to exercise the driver's error paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defect {
    /// No defect.
    None,
    /// The extended-info dataset is truncated.
    BadExtInfo,
    /// The property table announces a property it does not contain.
    TruncatedTable,
    /// The captured image's `ObjectInfo` is garbage.
    BadObjectInfo,
    /// The first live-view image is valid; later images have only SOI/EOI markers. This keeps
    /// PTP transactions valid while exercising runtime media failure and orderly cleanup.
    BadLiveViewAfterFirst,
}

/// Whether the synthetic body advertises optional diagnostic still-image size controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionControls {
    /// Do not advertise optional controls.
    Absent,
    /// Advertise still-image size, drive mode and autofocus status.
    Present,
}

/// How autofocus (`0xD213`, Focus Indication) behaves while the shutter is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autofocus {
    /// Do not model autofocus transitions on `0xD213`.
    Absent,
    /// Report `1` (focusing) while the shutter is held until `polls` warm property reads
    /// complete, then transition to `settled` (`2`, `3`, `6`, etc.). Releasing early aborts
    /// focus without firing the shutter.
    SettlesAfter {
        /// Warm property reads while held before `0xD213` leaves `1`.
        polls: u32,
        /// Terminal `0xD213` value once focus settles.
        settled: u16,
        /// Whether the shot fires as soon as focus settles (while held) instead of on release.
        fires_while_held: bool,
    },
}

/// How a simulated Sony body behaves. [`Default`] is an older-generation body such as the
/// a7 III: protocol 2.00, and live view that works after a short warm-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SonySimConfig {
    /// Model string in `DeviceInfo`.
    pub model: String,
    /// Newest protocol version the body speaks: `200` or `300`.
    pub max_version: u16,
    /// Whether `GetDeviceInfo` lists the SDIO operations (they are absent outside PC Remote).
    pub advertise_sdio: bool,
    /// How a request for version 3.00 is answered.
    pub version_300: Version300,
    /// `SDIOGetExtDeviceInfo` answers `DeviceBusy` this many times first.
    pub ext_info_busy: u32,
    /// `SDIOGetExtDeviceInfo` then answers an empty data phase this many times.
    pub ext_info_empty: u32,
    /// Property reads that report zero values and not-ready live view.
    pub warmup_reads: u32,
    /// Live-view fetches that answer `AccessDenied` after live view is ready.
    pub live_view_denied: u32,
    /// How live view is reported.
    pub live_view: LiveViewMode,
    /// What the shutter does.
    pub shutter: Shutter,
    /// How autofocus (`0xD213`) behaves while the shutter is held.
    pub autofocus: Autofocus,
    /// Whether the priority-mode property exists.
    pub priority: Priority,
    /// A malformed answer, if any.
    pub defect: Defect,
    /// Whether a captured image also raises the object-added event.
    pub emit_object_added: bool,
    /// Whether an image already waits in memory when the body powers up.
    pub stale_image: bool,
    /// Warm property reads during which `0xD215` starts at `1` (in-progress capture) before
    /// flipping to `0x8001` (when `stale_image` is set) or `0`.
    pub initial_busy_polls: u32,
    /// Sequential objects queued at `0xFFFFC001` per shot (and for `stale_image`), e.g. `2`
    /// for `RAW+JPEG`.
    pub objects_per_shot: u32,
    /// Advertise still-image size, single-drive and autofocus status diagnostic controls.
    pub resolution_controls: ResolutionControls,
    /// Battery level indicator (`0xD20E`) when warm. Default `0x0E` (3/4 with USB power).
    pub battery_indicator: u8,
    /// Remaining battery percentage (`0xD218`) when warm. Default `80`.
    pub battery_remaining: i8,
    /// `enabled` byte for `PRIORITY_MODE` (`0xD25A`): `1` writable, `2` display-only, `0` disabled.
    pub priority_enabled: u8,
    /// Optional `USB_POWER_SUPPLY` (`0xD150`) value (`V300` bodies).
    pub usb_power_supply: Option<u8>,
    /// `enabled` byte for `USB_POWER_SUPPLY` (`1` writable, `2` display-only, `0` disabled).
    pub usb_power_supply_access: u8,
    /// Optional `POWER_SOURCE` (`0xD03A`) value (`V300` Cinema/FX bodies).
    pub power_source: Option<u8>,
    /// Optional `CAMERA_POWER_STATUS` (`0xE0AF`) value (`V300` bodies).
    pub camera_power_status: Option<u8>,
    /// Optional `SILENT_MODE` (`0xD0DB`) value (`1` Off, `2` On).
    pub silent_mode: Option<u8>,
    /// `enabled` byte for `SILENT_MODE` (`1` writable, `2` display-only, `0` disabled).
    pub silent_mode_access: u8,
    /// Optional `settable` override for `SILENT_MODE` (`reported` remains `[1, 2]`).
    pub silent_mode_settable: Option<Vec<u8>>,
    /// Optional `SHUTTER_TYPE` (`0xD0DF`) value (`1` Auto, `2` Mechanical, `3` Electronic).
    pub shutter_type: Option<u8>,
    /// `enabled` byte for `SHUTTER_TYPE` (`1` writable, `2` display-only, `0` disabled).
    pub shutter_type_access: u8,
    /// Response code for simulated `SHUTTER_TYPE` writes, when set.
    pub shutter_type_write_refusal: Option<u16>,
    /// How silent-shooting property writes are handled.
    pub silent_writes: SilentWrites,
    /// Optional `V300` live-view focus-frame block appended after the JPEG payload.
    pub focus_frame_block: Vec<u8>,
    /// The JPEG served as live view.
    pub live_view_jpeg: Vec<u8>,
    /// The bytes served for a captured still.
    pub still: Vec<u8>,
}

impl Default for SonySimConfig {
    fn default() -> Self {
        Self {
            model: "ILCE-SIM".to_owned(),
            version_300: Version300::Negotiates,
            max_version: 200,
            advertise_sdio: true,
            ext_info_busy: 0,
            ext_info_empty: 0,
            warmup_reads: 2,
            live_view_denied: 0,
            live_view: LiveViewMode::Works,
            shutter: Shutter::Works,
            autofocus: Autofocus::Absent,
            priority: Priority::Writable,
            defect: Defect::None,
            emit_object_added: true,
            stale_image: false,
            initial_busy_polls: 0,
            objects_per_shot: 1,
            resolution_controls: ResolutionControls::Absent,
            battery_indicator: 0x0E,
            battery_remaining: 80,
            priority_enabled: 1,
            usb_power_supply: None,
            usb_power_supply_access: 2,
            power_source: None,
            camera_power_status: None,
            silent_mode: None,
            silent_mode_access: 1,
            silent_mode_settable: None,
            shutter_type: None,
            shutter_type_access: 1,
            shutter_type_write_refusal: None,
            silent_writes: SilentWrites::Apply,
            focus_frame_block: Vec::new(),
            live_view_jpeg: vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02, 0xFF, 0xD9],
            still: vec![0xFF, 0xD8, 0xFF, 0xE1, 0xAA, 0xBB, 0xFF, 0xD9],
        }
    }
}

impl SonySimConfig {
    /// Synthetic `V300` preset modeling a Sony A7 IV (`ILCE-7M4`) with USB-PD power and
    /// controllable Silent Mode / Shutter Type.
    #[must_use]
    pub fn ilce_7m4() -> Self {
        Self {
            model: "ILCE-7M4".to_owned(),
            max_version: 300,
            battery_indicator: 0x10,
            usb_power_supply: Some(2),
            usb_power_supply_access: 1,
            silent_mode: Some(1),
            shutter_type: Some(1),
            ..Self::default()
        }
    }

    /// Synthetic `V300` preset modeling a Sony `ZV-E10` (standard 5 V USB power, Silent Mode).
    #[must_use]
    pub fn zv_e10() -> Self {
        Self {
            model: "ZV-E10".to_owned(),
            max_version: 300,
            battery_indicator: 0x0E,
            usb_power_supply: Some(2),
            silent_mode: Some(1),
            ..Self::default()
        }
    }

    /// Synthetic `V300` preset modeling a Sony A6700 (`ILCE-6700`) with USB-PD and electronic
    /// shutter active.
    #[must_use]
    pub fn ilce_6700() -> Self {
        Self {
            model: "ILCE-6700".to_owned(),
            max_version: 300,
            battery_indicator: 0x10,
            usb_power_supply: Some(2),
            usb_power_supply_access: 1,
            silent_mode: Some(2),
            shutter_type: Some(3),
            ..Self::default()
        }
    }

    /// Synthetic `V300` preset modeling a Sony `ILME-FX30` Cinema Line body with USB-PD,
    /// `POWER_SOURCE`, `CAMERA_POWER_STATUS`, and read-only electronic `SHUTTER_TYPE`.
    #[must_use]
    pub fn ilme_fx30() -> Self {
        Self {
            model: "ILME-FX30".to_owned(),
            max_version: 300,
            battery_indicator: 0x10,
            usb_power_supply: Some(2),
            power_source: Some(1),
            camera_power_status: Some(3),
            shutter_type: Some(3),
            shutter_type_access: 2,
            ..Self::default()
        }
    }
}

/// Builds a [`SimCamera`] that behaves like a Sony body in PC Remote mode.
#[must_use]
pub fn sony_camera(config: SonySimConfig) -> SimCamera {
    sony_camera_with_live_view(config).0
}

/// Builds a [`SimCamera`] that behaves like a Sony body in PC Remote mode and advertises
/// writable standard PTP imaging properties (`WhiteBalance`, `FocusMode`, `ExposureTime`,
/// `ExposureProgramMode`, `Contrast`, and `FocusIndication`).
#[must_use]
pub fn sony_camera_with_imaging(config: SonySimConfig) -> SimCamera {
    new_sony_with_live_view_flag(config, true).0
}

type EventQueue = Arc<Mutex<Vec<(u16, Vec<u32>)>>>;

fn new_sony_with_live_view_flag(
    config: SonySimConfig, imaging_controls: bool,
) -> (SimCamera, Arc<Mutex<Vec<u8>>>) {
    let live_view = Arc::new(Mutex::new(config.live_view_jpeg.clone()));
    let still = Arc::new(Mutex::new(config.still.clone()));
    let shutter = Arc::new(Mutex::new(config.shutter));
    let events = Arc::new(Mutex::new(Vec::new()));
    let shutter_presses = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let camera = build_sony_camera(
        config,
        imaging_controls,
        Arc::clone(&live_view),
        still,
        shutter,
        events,
        shutter_presses,
    );
    (camera, live_view)
}

/// Shared test controls for mutating a simulated Sony body mid-session (swapping live-view or
/// still JPEGs, switching between Photo and Movie mode shutter behavior, or injecting property
/// change events).
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct SonySimControls {
    pub(crate) live_view: Arc<Mutex<Vec<u8>>>,
    pub(crate) still: Arc<Mutex<Vec<u8>>>,
    pub(crate) shutter: Arc<Mutex<Shutter>>,
    pub(crate) events: EventQueue,
    pub(crate) shutter_presses: Arc<std::sync::atomic::AtomicU64>,
}

/// Builds a [`SimCamera`] that behaves like a Sony body in PC Remote mode and returns a shared
/// handle for swapping the live-view JPEG mid-session (e.g. simulating a mode-dial change).
#[must_use]
pub fn sony_camera_with_live_view(config: SonySimConfig) -> (SimCamera, Arc<Mutex<Vec<u8>>>) {
    new_sony_with_live_view_flag(config, false)
}

/// Builds a [`SimCamera`] with full mid-session test controls (live-view/still payloads, shutter
/// mode, property-change events, and shutter actuation counter).
#[cfg(test)]
#[must_use]
pub(crate) fn sony_camera_with_controls(config: SonySimConfig) -> (SimCamera, SonySimControls) {
    let controls = SonySimControls {
        live_view: Arc::new(Mutex::new(config.live_view_jpeg.clone())),
        still: Arc::new(Mutex::new(config.still.clone())),
        shutter: Arc::new(Mutex::new(config.shutter)),
        events: Arc::new(Mutex::new(Vec::new())),
        shutter_presses: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let camera = build_sony_camera(
        config,
        false,
        Arc::clone(&controls.live_view),
        Arc::clone(&controls.still),
        Arc::clone(&controls.shutter),
        Arc::clone(&controls.events),
        Arc::clone(&controls.shutter_presses),
    );
    (camera, controls)
}

fn build_sony_camera(
    config: SonySimConfig, imaging_controls: bool, live_view: Arc<Mutex<Vec<u8>>>,
    still: Arc<Mutex<Vec<u8>>>, shutter: Arc<Mutex<Shutter>>, injected_events: EventQueue,
    shutter_presses: Arc<std::sync::atomic::AtomicU64>,
) -> SimCamera {
    let mut operations = vec![
        code::GET_DEVICE_INFO,
        code::OPEN_SESSION,
        code::CLOSE_SESSION,
        GET_OBJECT_INFO,
        GET_OBJECT,
    ];
    if config.advertise_sdio {
        operations.extend([
            SDIO_CONNECT,
            SDIO_GET_EXT_DEVICE_INFO,
            SDIO_SET_EXT_DEVICE_PROP_VALUE,
            SDIO_CONTROL_DEVICE,
            SDIO_GET_ALL_EXT_DEVICE_PROP_INFO,
        ]);
    }
    let info = DeviceInfo {
        standard_version: 100,
        vendor_extension_id: 0x11,
        vendor_extension_version: 100,
        vendor_extension_desc: "sony.net/SDIO".to_owned(),
        operations_supported: operations.into_iter().map(OperationCode).collect(),
        events_supported: vec![EventCode(OBJECT_ADDED), EventCode(PROPERTY_CHANGED)],
        manufacturer: "Sony Corporation".to_owned(),
        model: config.model.chars().take(100).collect(),
        device_version: "1.00".to_owned(),
        serial_number: "0000000000".to_owned(),
        ..DeviceInfo::default()
    };
    SimCamera::new()
        .with_device_info(info.to_bytes().unwrap_or_default())
        .with_responder(SonyResponder::new(
            config,
            imaging_controls,
            live_view,
            still,
            shutter,
            injected_events,
            shutter_presses,
        ))
}

/// Why a host property value cannot be accepted by the simulated body.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum HostValueError {
    /// Preserve the underlying malformed-value diagnostic.
    #[error("invalid host property value: {0}")]
    Decode(#[from] CodecError),
    /// Exact values may not leave unused payload bytes.
    #[error("host property value has '{0}' trailing bytes")]
    TrailingBytes(usize),
}

/// Decodes exactly one value, preserving malformed and trailing-payload errors.
fn decode_exact(data_type: DataType, payload: &[u8]) -> Result<Value, HostValueError> {
    let mut reader = Reader::new(payload);
    let value = Value::decode(data_type, &mut reader)?;
    if !reader.is_empty() {
        return Err(HostValueError::TrailingBytes(reader.remaining()));
    }
    Ok(value)
}

fn put_bytes(writer: &mut Writer, bytes: &[u8]) {
    for byte in bytes {
        writer.u8(*byte);
    }
}

fn put_value(writer: &mut Writer, value: &Value) {
    put_bytes(writer, &value.to_bytes().unwrap_or_default());
}

fn put_count(writer: &mut Writer, count: usize) {
    writer.u16(u16::try_from(count).unwrap_or_default());
}

fn range_int(value: &Value) -> Option<i64> {
    match *value {
        Value::Int8(v) => Some(i64::from(v)),
        Value::UInt16(v) => Some(i64::from(v)),
        Value::UInt32(v) => Some(i64::from(v)),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Form {
    None,
    Range(Value, Value, Value),
    Enumeration(Vec<Value>),
    DualEnumeration {
        settable: Vec<Value>,
        reported: Vec<Value>,
    },
}

impl Form {
    fn allows(&self, value: &Value) -> bool {
        match self {
            Self::None => true,
            Self::Enumeration(values)
            | Self::DualEnumeration {
                settable: values, ..
            } => values.contains(value),
            Self::Range(min, max, step) => {
                if value.data_type() != min.data_type() {
                    return false;
                }
                let (Some(min), Some(max), Some(step), Some(val)) = (
                    range_int(min),
                    range_int(max),
                    range_int(step),
                    range_int(value),
                ) else {
                    return false;
                };
                val >= min && val <= max && val.abs_diff(min).is_multiple_of(step.unsigned_abs())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SimProp {
    code: u16,
    get_set: u8,
    enabled: u8,
    current: Value,
    /// What the property reads while the body is still warming up.
    zero: Value,
    form: Form,
}

impl SimProp {
    const fn new(code: u16, get_set: u8, current: Value, zero: Value, form: Form) -> Self {
        Self {
            code,
            get_set,
            enabled: 1,
            current,
            zero,
            form,
        }
    }

    const fn with_enabled(mut self, enabled: u8) -> Self {
        self.enabled = enabled;
        self
    }

    /// Appends the record for this property. `warm` selects the real value over the zero one.
    fn write(&self, writer: &mut Writer, v300: bool, warm: bool) {
        writer.u16(self.code);
        writer.u16(self.current.data_type().code());
        writer.u8(self.get_set);
        writer.u8(self.enabled);
        put_value(writer, &self.zero);
        put_value(writer, if warm { &self.current } else { &self.zero });
        match &self.form {
            Form::None => writer.u8(0),
            Form::Range(min, max, step) => {
                writer.u8(1);
                put_value(writer, min);
                put_value(writer, max);
                put_value(writer, step);
            }
            Form::Enumeration(values) => {
                writer.u8(2);
                // 3.00 sends the settable list, then the reportable list; 2.00 only one.
                for _ in 0..(if v300 { 2 } else { 1 }) {
                    put_count(writer, values.len());
                    for value in values {
                        put_value(writer, value);
                    }
                }
            }
            Form::DualEnumeration { settable, reported } => {
                writer.u8(2);
                put_count(writer, settable.len());
                for value in settable {
                    put_value(writer, value);
                }
                if v300 {
                    put_count(writer, reported.len());
                    for value in reported {
                        put_value(writer, value);
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
struct SonyResponder {
    config: SonySimConfig,
    live_view: Arc<Mutex<Vec<u8>>>,
    still: Arc<Mutex<Vec<u8>>>,
    shutter: Arc<Mutex<Shutter>>,
    injected_events: EventQueue,
    shutter_presses: Arc<std::sync::atomic::AtomicU64>,
    props: Vec<SimProp>,
    phase: u32,
    negotiated: u16,
    ext_info_calls: u32,
    reads: u32,
    denied: u32,
    busy_polls: u32,
    queued_objects: u32,
    shutter_held: bool,
    focus_polls: u32,
    events: Vec<(u16, Vec<u32>)>,
}

fn push_imaging_props(props: &mut Vec<SimProp>, include_exposure_time: bool) {
    props.extend([
        SimProp::new(
            DevicePropCode::WHITE_BALANCE.code(),
            1,
            Value::UInt16(2),
            Value::UInt16(0),
            Form::Enumeration(vec![
                Value::UInt16(2),
                Value::UInt16(1),
                Value::UInt16(4),
                Value::UInt16(0x8012),
            ]),
        ),
        SimProp::new(
            DevicePropCode::FOCUS_MODE.code(),
            1,
            Value::UInt16(2),
            Value::UInt16(0),
            Form::Enumeration(vec![Value::UInt16(1), Value::UInt16(2), Value::UInt16(3)]),
        ),
        SimProp::new(
            DevicePropCode::EXPOSURE_PROGRAM_MODE.code(),
            1,
            Value::UInt16(2),
            Value::UInt16(0),
            Form::Enumeration(vec![
                Value::UInt16(1),
                Value::UInt16(2),
                Value::UInt16(3),
                Value::UInt16(4),
            ]),
        ),
        SimProp::new(
            DevicePropCode::CONTRAST.code(),
            1,
            Value::Int8(0),
            Value::Int8(0),
            Form::Range(Value::Int8(-3), Value::Int8(3), Value::Int8(1)),
        ),
    ]);
    if include_exposure_time {
        props.push(SimProp::new(
            EXPOSURE_TIME,
            1,
            Value::UInt32(100),
            Value::UInt32(0),
            Form::Range(Value::UInt32(1), Value::UInt32(100_000), Value::UInt32(1)),
        ));
    }
}

fn v300_enum_prop(
    code: u16, value: u8, access: u8, options: &[u8], settable_override: Option<&[u8]>,
) -> SimProp {
    let reported: Vec<Value> = options.iter().copied().map(Value::UInt8).collect();
    let writable = access == 1;
    let get_set = u8::from(access == 1 || access == 2);
    let settable = if writable {
        settable_override
            .unwrap_or(options)
            .iter()
            .copied()
            .map(Value::UInt8)
            .collect()
    } else {
        Vec::new()
    };
    SimProp::new(
        code,
        get_set,
        Value::UInt8(value),
        Value::UInt8(0),
        Form::DualEnumeration { settable, reported },
    )
    .with_enabled(access)
}

fn append_v300_properties(props: &mut Vec<SimProp>, config: &SonySimConfig) {
    if let Some(usb_supply) = config.usb_power_supply {
        props.push(v300_enum_prop(
            USB_POWER_SUPPLY,
            usb_supply,
            config.usb_power_supply_access,
            &[1, 2],
            None,
        ));
    }
    if let Some(source) = config.power_source {
        props.push(SimProp::new(
            POWER_SOURCE,
            0,
            Value::UInt8(source),
            Value::UInt8(0),
            Form::None,
        ));
    }
    if let Some(power_status) = config.camera_power_status {
        props.push(SimProp::new(
            CAMERA_POWER_STATUS,
            0,
            Value::UInt8(power_status),
            Value::UInt8(0),
            Form::None,
        ));
    }
    if let Some(silent) = config.silent_mode {
        props.push(v300_enum_prop(
            SILENT_MODE,
            silent,
            config.silent_mode_access,
            &[1, 2],
            config.silent_mode_settable.as_deref(),
        ));
    }
    if let Some(shutter_type) = config.shutter_type {
        props.push(v300_enum_prop(
            SHUTTER_TYPE,
            shutter_type,
            config.shutter_type_access,
            &[1, 2, 3],
            None,
        ));
    }
}

fn initial_properties(config: &SonySimConfig, imaging_controls: bool) -> Vec<SimProp> {
    let plain = |code, get_set, current: Value, zero| {
        SimProp::new(code, get_set, current, zero, Form::None)
    };
    let mut props = vec![
        plain(
            BATTERY_INDICATOR,
            0,
            Value::UInt8(config.battery_indicator),
            Value::UInt8(0),
        ),
        plain(
            BATTERY_REMAINING,
            0,
            Value::Int8(config.battery_remaining),
            Value::Int8(0),
        ),
        plain(OBJECT_IN_MEMORY, 0, Value::UInt16(0), Value::UInt16(0)),
        plain(
            COPYRIGHT,
            1,
            Value::String("synthetic".to_owned()),
            Value::String(String::new()),
        ),
        SimProp::new(
            ASPECT_RATIO,
            1,
            Value::UInt8(2),
            Value::UInt8(0),
            Form::Enumeration(vec![Value::UInt8(1), Value::UInt8(2)]),
        ),
        SimProp::new(
            COLOR_TEMPERATURE,
            1,
            Value::UInt16(5500),
            Value::UInt16(0),
            Form::Range(Value::UInt16(2500), Value::UInt16(9900), Value::UInt16(100)),
        ),
    ];
    append_v300_properties(&mut props, config);
    if config.resolution_controls == ResolutionControls::Present {
        props.extend([
            plain(0xd203, 1, Value::UInt8(2), Value::UInt8(0)),
            plain(COMPRESSION_SETTING, 1, Value::UInt8(4), Value::UInt8(0)),
            plain(STILL_CAPTURE_MODE, 1, Value::UInt16(1), Value::UInt16(0)),
            plain(EXPOSURE_TIME, 0, Value::UInt32(10_000), Value::UInt32(0)),
        ]);
    }
    if imaging_controls {
        push_imaging_props(
            &mut props,
            config.resolution_controls != ResolutionControls::Present,
        );
    }
    let focus_initial = match config.autofocus {
        Autofocus::SettlesAfter { .. } => Some(1),
        Autofocus::Absent
            if config.resolution_controls == ResolutionControls::Present || imaging_controls =>
        {
            Some(2)
        }
        Autofocus::Absent => None,
    };
    if let Some(focus) = focus_initial {
        props.push(plain(
            FOCUS_INDICATION,
            0,
            Value::UInt16(focus),
            Value::UInt16(0),
        ));
    }
    if config.priority == Priority::Writable {
        props.push(
            plain(PRIORITY_MODE, 1, Value::Int8(0), Value::Int8(0))
                .with_enabled(config.priority_enabled),
        );
    }
    let status = match config.live_view {
        LiveViewMode::Works => Some(1),
        LiveViewMode::Unsupported => Some(2),
        LiveViewMode::Absent => None,
    };
    if let Some(status) = status {
        props.push(plain(
            LIVE_VIEW_STATUS,
            0,
            Value::UInt8(status),
            Value::UInt8(0),
        ));
    }
    props
}

impl SonyResponder {
    fn new(
        config: SonySimConfig, imaging_controls: bool, live_view: Arc<Mutex<Vec<u8>>>,
        still: Arc<Mutex<Vec<u8>>>, shutter: Arc<Mutex<Shutter>>, injected_events: EventQueue,
        shutter_presses: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        let props = initial_properties(&config, imaging_controls);
        let queued_objects = if config.stale_image {
            config.objects_per_shot
        } else {
            0
        };
        let busy_polls = config.initial_busy_polls;
        let focus_polls = match config.autofocus {
            Autofocus::Absent => 0,
            Autofocus::SettlesAfter { polls, .. } => polls,
        };
        let mut responder = Self {
            denied: config.live_view_denied,
            busy_polls,
            queued_objects,
            shutter_held: false,
            focus_polls,
            config,
            live_view,
            still,
            shutter,
            injected_events,
            shutter_presses,
            props,
            phase: 0,
            negotiated: 0,
            ext_info_calls: 0,
            reads: 0,
            events: Vec::new(),
        };
        responder.sync_image_property();
        responder
    }

    fn has_shutter_controls(&self) -> bool {
        self.config.shutter != Shutter::NoControls
    }

    fn v300(&self) -> bool {
        self.negotiated >= 300
    }

    fn ready(&self) -> bool {
        self.reads > self.config.warmup_reads
    }

    fn image_ready(&self) -> bool {
        self.busy_polls == 0 && self.queued_objects > 0
    }

    fn set_u16_prop(&mut self, code: u16, value: u16) {
        for prop in self.props.iter_mut().filter(|p| p.code == code) {
            prop.current = Value::UInt16(value);
        }
    }

    fn sync_image_property(&mut self) {
        let value = if self.busy_polls > 0 {
            OBJECT_BUSY
        } else if self.queued_objects > 0 {
            IMAGE_READY
        } else {
            0
        };
        self.set_u16_prop(OBJECT_IN_MEMORY, value);
    }

    fn notify_memory_change(&mut self) {
        self.sync_image_property();
        self.changed(OBJECT_IN_MEMORY);
        if self.queued_objects > 0 && self.config.emit_object_added {
            self.events.push((OBJECT_ADDED, vec![CAPTURED_HANDLE]));
        }
    }

    fn fire_shot(&mut self) {
        self.queued_objects = self
            .queued_objects
            .saturating_add(self.config.objects_per_shot);
        self.notify_memory_change();
    }

    fn changed(&mut self, code: u16) {
        self.events.push((PROPERTY_CHANGED, vec![u32::from(code)]));
    }

    fn connect(&mut self, params: &[u32]) -> Reply {
        let phase = self.phase + 1;
        // Phase 3 only follows a successful `SDIOGetExtDeviceInfo`; there is no phase 4.
        let in_order = phase < 3 || (phase == 3 && self.negotiated != 0);
        if in_order && params == [phase, 0, 0] {
            self.phase = phase;
            Reply::data(vec![0; 8])
        } else {
            Reply::with_code(code::GENERAL_ERROR)
        }
    }

    fn ext_device_info(&mut self, params: &[u32]) -> Reply {
        let [requested, 1] = params else {
            return Reply::with_code(code::INVALID_PARAMETER);
        };
        if self.phase != 2 {
            return Reply::with_code(code::GENERAL_ERROR);
        }
        match self.config.version_300 {
            Version300::Rejects(response) if *requested >= 300 => {
                return Reply::with_code(response);
            }
            Version300::RefusesAll(response) => return Reply::with_code(response),
            _ => {}
        }
        self.ext_info_calls += 1;
        if self.ext_info_calls <= self.config.ext_info_busy {
            return Reply::with_code(code::DEVICE_BUSY);
        }
        if self.ext_info_calls
            <= self
                .config
                .ext_info_busy
                .saturating_add(self.config.ext_info_empty)
        {
            return Reply::data(Vec::new());
        }
        let version = u16::try_from(*requested)
            .unwrap_or(u16::MAX)
            .min(self.config.max_version);
        self.negotiated = version;
        if self.config.defect == Defect::BadExtInfo {
            return Reply::data(vec![1]);
        }
        let mut writer = Writer::new();
        writer.u16(version);
        writer.u32(u32::try_from(self.props.len()).unwrap_or_default());
        for prop in &self.props {
            writer.u16(prop.code);
        }
        let controls: &[u16] = if self.has_shutter_controls() {
            &[HALF_PRESS, FULL_PRESS]
        } else {
            &[]
        };
        writer.u32(u32::try_from(controls.len()).unwrap_or_default());
        for control in controls {
            writer.u16(*control);
        }
        Reply::data(writer.into_bytes())
    }

    fn all_properties(&mut self, params: &[u32]) -> Reply {
        let expected: &[u32] = if self.v300() { &[0, 1] } else { &[] };
        if params != expected {
            return Reply::with_code(code::INVALID_PARAMETER);
        }
        self.reads += 1;
        if self.config.defect == Defect::TruncatedTable {
            return Reply::data(1_u64.to_le_bytes().to_vec());
        }
        let warm = self.ready();
        if warm {
            if self.busy_polls > 0 {
                self.busy_polls -= 1;
                if self.busy_polls == 0 {
                    self.notify_memory_change();
                }
            }
            if self.shutter_held
                && let Autofocus::SettlesAfter {
                    settled,
                    fires_while_held,
                    ..
                } = self.config.autofocus
                && self.focus_polls > 0
            {
                self.focus_polls -= 1;
                if self.focus_polls == 0 {
                    self.set_u16_prop(FOCUS_INDICATION, settled);
                    self.changed(FOCUS_INDICATION);
                    if fires_while_held {
                        self.fire_shot();
                    }
                }
            }
        }
        let mut records = self.props.clone();
        if !self.v300() && self.has_shutter_controls() {
            // 2.00 lists the controls in the same stream.
            records.extend([HALF_PRESS, FULL_PRESS].map(|code| {
                SimProp::new(
                    code,
                    1,
                    Value::UInt16(1),
                    Value::UInt16(1),
                    Form::Enumeration(vec![Value::UInt16(1), Value::UInt16(2)]),
                )
            }));
        }
        let mut writer = Writer::new();
        writer.u64(u64::try_from(records.len()).unwrap_or_default());
        for record in &records {
            record.write(&mut writer, self.v300(), warm);
        }
        Reply::data(writer.into_bytes())
    }

    /// Validates the target of a property or control write.
    fn write_target(&self, operation: u16, params: &[u32]) -> Reply {
        let [raw] = params else {
            return Reply::with_code(code::INVALID_PARAMETER);
        };
        let code = u16::try_from(*raw).unwrap_or_default();
        let known = if operation == SDIO_CONTROL_DEVICE {
            self.has_shutter_controls() && (code == HALF_PRESS || code == FULL_PRESS)
        } else {
            self.props
                .iter()
                .any(|p| p.code == code && p.get_set == 1 && p.enabled == 1)
        };
        if known {
            Reply::accepting_data()
        } else {
            Reply::with_code(DEVICE_PROP_NOT_SUPPORTED)
        }
    }

    fn live_view_object(&mut self) -> Reply {
        if !self.ready() {
            return Reply::with_code(INVALID_OBJECT_HANDLE);
        }
        if self.denied > 0 {
            self.denied -= 1;
            return Reply::with_code(ACCESS_DENIED);
        }
        let jpeg = self
            .live_view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let jpeg_len = u32::try_from(jpeg.len()).unwrap_or_default();
        let header_len: u32 = if self.v300() { 16 } else { 8 };
        let mut writer = Writer::new();
        writer.u32(header_len);
        writer.u32(jpeg_len);
        if self.v300() {
            // Focus-frame block: offset just past the JPEG.
            let focus_len = u32::try_from(self.config.focus_frame_block.len()).unwrap_or_default();
            writer.u32(header_len + jpeg_len);
            writer.u32(focus_len);
        }
        put_bytes(&mut writer, &jpeg);
        if self.v300() && !self.config.focus_frame_block.is_empty() {
            put_bytes(&mut writer, &self.config.focus_frame_block);
        }
        if self.config.defect == Defect::BadLiveViewAfterFirst {
            *self
                .live_view
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = vec![0xff, 0xd8, 0xff, 0xd9];
        }
        Reply::data(writer.into_bytes())
    }

    fn captured_info(&self) -> Reply {
        if self.config.defect == Defect::BadObjectInfo {
            return Reply::data(vec![1, 2, 3]);
        }
        let still_len = self
            .still
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        let info = ObjectInfo {
            object_format: FORMAT_EXIF_JPEG,
            object_compressed_size: u32::try_from(still_len).unwrap_or_default(),
            filename: "DSC00001.JPG".to_owned(),
            ..ObjectInfo::default()
        };
        Reply::data(info.to_bytes().unwrap_or_default())
    }

    fn captured_object(&mut self) -> Reply {
        self.queued_objects = self.queued_objects.saturating_sub(1);
        self.notify_memory_change();
        Reply::data(
            self.still
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }

    fn press(&mut self, code: u16, value: u16) -> Reply {
        if value != 1 && value != 2 {
            return Reply::with_code(code::INVALID_PARAMETER);
        }
        let shutter = *self.shutter.lock().unwrap_or_else(PoisonError::into_inner);
        if code == HALF_PRESS && value == 2 {
            self.shutter_presses
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        match shutter {
            Shutter::ReleaseRefused if value == 1 => return Reply::with_code(code::DEVICE_BUSY),
            Shutter::PressRefused(response) if value == 2 => return Reply::with_code(response),
            Shutter::PressAndReleaseRefused(response) => return Reply::with_code(response),
            _ => {}
        }
        if code == FULL_PRESS {
            match self.config.autofocus {
                Autofocus::Absent => {
                    let fires = match shutter {
                        Shutter::Works | Shutter::ReleaseRefused => value == 2,
                        Shutter::AfterRelease => value == 1,
                        Shutter::NoControls
                        | Shutter::NoImage
                        | Shutter::PressRefused(_)
                        | Shutter::PressAndReleaseRefused(_) => false,
                    };
                    if fires {
                        self.fire_shot();
                    }
                }
                Autofocus::SettlesAfter {
                    polls,
                    fires_while_held,
                    ..
                } => {
                    if value == 2 {
                        self.shutter_held = true;
                        self.focus_polls = polls;
                        self.set_u16_prop(FOCUS_INDICATION, 1);
                    } else {
                        self.shutter_held = false;
                        if self.focus_polls == 0 && !fires_while_held {
                            self.fire_shot();
                        }
                    }
                }
            }
        }
        Reply::ok()
    }

    fn write_property(&mut self, code: u16, payload: &[u8]) -> Reply {
        if self.config.silent_writes == SilentWrites::Ignore
            && matches!(code, SILENT_MODE | SHUTTER_TYPE)
        {
            return Reply::ok();
        }
        if code == SHUTTER_TYPE
            && let Some(response) = self.config.shutter_type_write_refusal
        {
            return Reply::with_code(response);
        }
        let mut reply = Reply::ok();
        for prop in self.props.iter_mut().filter(|p| p.code == code) {
            match decode_exact(prop.current.data_type(), payload) {
                Ok(value) if prop.form.allows(&value) => prop.current = value,
                Ok(_) => reply = Reply::with_code(INVALID_DEVICE_PROP_VALUE),
                Err(_) => reply = Reply::with_code(code::INVALID_PARAMETER),
            }
        }
        if reply.response == code::RESPONSE_OK {
            if code == SHUTTER_TYPE
                && self.config.silent_writes == SilentWrites::ConflictOnShutterWrite
            {
                for prop in self.props.iter_mut().filter(|p| p.code == SILENT_MODE) {
                    prop.current = Value::UInt8(1);
                }
            }
            self.changed(code);
        }
        reply
    }
}

impl Responder for SonyResponder {
    fn command(&mut self, operation: u16, params: &[u32]) -> Option<Reply> {
        let sdio = matches!(
            operation,
            SDIO_CONNECT
                | SDIO_GET_EXT_DEVICE_INFO
                | SDIO_SET_EXT_DEVICE_PROP_VALUE
                | SDIO_CONTROL_DEVICE
                | SDIO_GET_ALL_EXT_DEVICE_PROP_INFO
        );
        let object = matches!(operation, GET_OBJECT | GET_OBJECT_INFO);
        if !(sdio || object) {
            return None;
        }
        if sdio && !self.config.advertise_sdio {
            return Some(Reply::with_code(code::OPERATION_NOT_SUPPORTED));
        }
        let handshake = matches!(operation, SDIO_CONNECT | SDIO_GET_EXT_DEVICE_INFO);
        if !handshake && self.phase != 3 {
            return Some(Reply::with_code(code::GENERAL_ERROR));
        }
        Some(match (operation, params) {
            (SDIO_CONNECT, _) => self.connect(params),
            (SDIO_GET_EXT_DEVICE_INFO, _) => self.ext_device_info(params),
            (SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, _) => self.all_properties(params),
            (SDIO_SET_EXT_DEVICE_PROP_VALUE | SDIO_CONTROL_DEVICE, _) => {
                self.write_target(operation, params)
            }
            (GET_OBJECT, [LIVE_VIEW_HANDLE]) => self.live_view_object(),
            (GET_OBJECT, [CAPTURED_HANDLE]) if self.image_ready() => self.captured_object(),
            (GET_OBJECT_INFO, [CAPTURED_HANDLE]) if self.image_ready() => self.captured_info(),
            _ => Reply::with_code(INVALID_OBJECT_HANDLE),
        })
    }

    fn data_out(&mut self, operation: u16, params: &[u32], payload: &[u8]) -> Option<Reply> {
        let code = params
            .first()
            .and_then(|raw| u16::try_from(*raw).ok())
            .unwrap_or_default();
        match operation {
            SDIO_SET_EXT_DEVICE_PROP_VALUE => Some(self.write_property(code, payload)),
            SDIO_CONTROL_DEVICE => Some(match decode_exact(DataType::UInt16, payload) {
                Ok(Value::UInt16(value)) => self.press(code, value),
                _ => Reply::with_code(code::INVALID_PARAMETER),
            }),
            _ => None,
        }
    }

    fn session_changed(&mut self, _open: bool) {
        self.phase = 0;
        self.negotiated = 0;
        self.ext_info_calls = 0;
        self.reads = 0;
        self.denied = self.config.live_view_denied;
        self.shutter_held = false;
        self.events.clear();
    }

    fn stall(&mut self, operation: u16, params: &[u32]) -> bool {
        self.config.version_300 == Version300::Stalls
            && self.phase == 2
            && operation == SDIO_GET_EXT_DEVICE_INFO
            && params.first().is_some_and(|requested| *requested >= 300)
    }

    fn take_events(&mut self) -> Vec<(u16, Vec<u32>)> {
        let mut out = std::mem::take(&mut self.events);
        out.append(
            &mut self
                .injected_events
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::ptp::session::{Session, SessionConfig, SessionError};

    proptest::proptest! {
        #[test]
        fn exact_host_values_never_panic_on_arbitrary_bytes(payload in proptest::collection::vec(proptest::num::u8::ANY, 0..512)) {
            for code in (1..=10).chain(0x4001..=0x400a).chain([0xffff]) {
                let data_type = DataType::try_from(code).unwrap();
                let _ = decode_exact(data_type, &payload);
            }
        }
    }

    #[test]
    fn exact_host_values_reject_truncated_and_trailing_payloads_for_every_type() {
        for value in [
            Value::Int8(-1),
            Value::UInt8(1),
            Value::Int16(-1),
            Value::UInt16(1),
            Value::Int32(-1),
            Value::UInt32(1),
            Value::Int64(-1),
            Value::UInt64(1),
            Value::Int128(-1),
            Value::UInt128(1),
            Value::Int8Array(vec![-1]),
            Value::UInt8Array(vec![1]),
            Value::Int16Array(vec![-1]),
            Value::UInt16Array(vec![1]),
            Value::Int32Array(vec![-1]),
            Value::UInt32Array(vec![1]),
            Value::Int64Array(vec![-1]),
            Value::UInt64Array(vec![1]),
            Value::Int128Array(vec![-1]),
            Value::UInt128Array(vec![1]),
            Value::String("synthetic".into()),
        ] {
            let data_type = value.data_type();
            let mut payload = value.to_bytes().unwrap();
            assert_eq!(decode_exact(data_type, &payload).unwrap(), value);
            for length in 0..payload.len() {
                assert!(decode_exact(data_type, &payload[..length]).is_err());
            }
            payload.push(0);
            assert_eq!(
                decode_exact(data_type, &payload).unwrap_err(),
                HostValueError::TrailingBytes(1)
            );
        }
    }

    #[test]
    fn exact_host_value_errors_preserve_decode_diagnostics_and_trailing_counts() {
        let decode = decode_exact(DataType::UInt16, &[]).unwrap_err();
        assert_eq!(
            decode,
            HostValueError::Decode(CodecError::Truncated {
                needed: 2,
                available: 0
            })
        );
        assert_eq!(
            decode.to_string(),
            "invalid host property value: payload truncated: needed '2' more bytes, '0' available"
        );
        assert!(decode.source().is_some());
        let trailing = decode_exact(DataType::UInt8, &[1, 2]).unwrap_err();
        assert_eq!(
            trailing.to_string(),
            "host property value has '1' trailing bytes"
        );
        assert!(trailing.source().is_none());
    }

    fn config(version: u16) -> SonySimConfig {
        SonySimConfig {
            max_version: version,
            ..SonySimConfig::default()
        }
    }

    async fn open(sim: SonySimConfig) -> Session<SimCamera> {
        let mut session = Session::new(sony_camera(sim), SessionConfig::default());
        session.open().await.unwrap();
        session
    }

    async fn answer(
        session: &mut Session<SimCamera>, op: u16, params: &[u32], data: Option<&[u8]>,
    ) -> u16 {
        let result = session.transaction(op, params, data).await;
        let Err(SessionError::Response { code, .. }) = result else {
            assert!(result.is_ok(), "unexpected failure: {result:?}");
            return code::RESPONSE_OK;
        };
        code
    }

    /// Runs the handshake up to and including phase 3.
    async fn connect(session: &mut Session<SimCamera>) {
        for (op, params) in [
            (SDIO_CONNECT, vec![1, 0, 0]),
            (SDIO_CONNECT, vec![2, 0, 0]),
            (SDIO_GET_EXT_DEVICE_INFO, vec![300, 1]),
            (SDIO_CONNECT, vec![3, 0, 0]),
        ] {
            assert_eq!(answer(session, op, &params, None).await, code::RESPONSE_OK);
        }
    }

    #[tokio::test]
    async fn the_handshake_must_run_in_order() {
        let mut session = open(config(200)).await;
        let general = code::GENERAL_ERROR;
        // Everything but the handshake is refused first.
        for op in [
            SDIO_GET_ALL_EXT_DEVICE_PROP_INFO,
            GET_OBJECT,
            GET_OBJECT_INFO,
        ] {
            assert_eq!(answer(&mut session, op, &[], None).await, general);
        }
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[2, 0, 0], None).await,
            general
        );
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[1, 0, 1], None).await,
            general
        );
        assert_eq!(
            answer(&mut session, SDIO_GET_EXT_DEVICE_INFO, &[300, 1], None).await,
            general
        );
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[1, 0, 0], None).await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[2, 0, 0], None).await,
            code::RESPONSE_OK
        );
        // Phase 3 needs the extended info first.
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[3, 0, 0], None).await,
            general
        );
        assert_eq!(
            answer(&mut session, SDIO_GET_EXT_DEVICE_INFO, &[300], None).await,
            code::INVALID_PARAMETER
        );
        assert_eq!(
            answer(&mut session, SDIO_GET_EXT_DEVICE_INFO, &[300, 1], None).await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[3, 0, 0], None).await,
            code::RESPONSE_OK
        );
        // There is no phase 4.
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[4, 0, 0], None).await,
            general
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_body_outside_pc_remote_mode_rejects_the_extension() {
        let sim = SonySimConfig {
            advertise_sdio: false,
            ..config(200)
        };
        let mut session = open(sim).await;
        let unsupported = code::OPERATION_NOT_SUPPORTED;
        assert_eq!(
            answer(&mut session, SDIO_CONNECT, &[1, 0, 0], None).await,
            unsupported
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn properties_and_writes_validate_their_input() {
        for version in [200, 300] {
            let mut session = open(config(version)).await;
            connect(&mut session).await;
            let (right, wrong): (&[u32], &[u32]) = if version == 200 {
                (&[], &[0, 1])
            } else {
                (&[0, 1], &[])
            };
            let all = SDIO_GET_ALL_EXT_DEVICE_PROP_INFO;
            assert_eq!(
                answer(&mut session, all, wrong, None).await,
                code::INVALID_PARAMETER
            );
            assert_eq!(
                answer(&mut session, all, right, None).await,
                code::RESPONSE_OK
            );

            let set = SDIO_SET_EXT_DEVICE_PROP_VALUE;
            let invalid = code::INVALID_PARAMETER;
            assert_eq!(answer(&mut session, set, &[], None).await, invalid);
            let unsupported = DEVICE_PROP_NOT_SUPPORTED;
            // Unknown, read-only (live view status) and not-a-property (a control).
            for target in [0xD999, 0xD221, 0xD2C1, 0x1_0000] {
                assert_eq!(
                    answer(&mut session, set, &[target], None).await,
                    unsupported
                );
            }
            // Wrong payload size for an `UINT8` property.
            assert_eq!(
                answer(&mut session, set, &[0xD211], Some(&[])).await,
                invalid
            );
            assert_eq!(
                answer(&mut session, set, &[0xD211], Some(&[1])).await,
                code::RESPONSE_OK
            );
            // Enumeration & range validation on writes.
            assert_eq!(
                answer(&mut session, set, &[0xD211], Some(&[9])).await,
                INVALID_DEVICE_PROP_VALUE
            );
            assert_eq!(
                answer(
                    &mut session,
                    set,
                    &[COLOR_TEMPERATURE.into()],
                    Some(&5600_u16.to_le_bytes())
                )
                .await,
                code::RESPONSE_OK
            );
            assert_eq!(
                answer(
                    &mut session,
                    set,
                    &[COLOR_TEMPERATURE.into()],
                    Some(&2550_u16.to_le_bytes())
                )
                .await,
                INVALID_DEVICE_PROP_VALUE
            );

            let control = SDIO_CONTROL_DEVICE;
            assert_eq!(
                answer(&mut session, control, &[0xD211], None).await,
                unsupported
            );
            assert_eq!(
                answer(&mut session, control, &[0xD2C1], Some(&[7, 0])).await,
                invalid
            );
            assert_eq!(
                answer(&mut session, control, &[0xD2C1], Some(&[1])).await,
                invalid
            );
            assert_eq!(
                answer(&mut session, control, &[0xD2C1], Some(&[1, 0])).await,
                code::RESPONSE_OK
            );
            session.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn objects_are_only_served_when_they_exist() {
        let mut session = open(config(200)).await;
        connect(&mut session).await;
        let missing = INVALID_OBJECT_HANDLE;
        for op in [GET_OBJECT, GET_OBJECT_INFO] {
            for handle in [0x1234, CAPTURED_HANDLE] {
                assert_eq!(answer(&mut session, op, &[handle], None).await, missing);
            }
        }
        // Not ready yet: zero property reads so far.
        assert_eq!(
            answer(&mut session, GET_OBJECT, &[LIVE_VIEW_HANDLE], None).await,
            missing
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn other_operations_fall_through_to_the_scripted_ones() {
        let camera = sony_camera(config(200)).with_operation(0x9999, Reply::accepting_data());
        let mut session = Session::new(camera, SessionConfig::default());
        session.open().await.unwrap();
        connect(&mut session).await;
        assert_eq!(
            answer(&mut session, 0x9999, &[], Some(&[1])).await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(
                &mut session,
                OperationCode::GET_NUM_OBJECTS.code(),
                &[],
                None
            )
            .await,
            code::OPERATION_NOT_SUPPORTED
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_new_session_starts_the_extension_over() {
        let mut session = open(config(200)).await;
        connect(&mut session).await;
        session.close().await.unwrap();
        session.open().await.unwrap();
        assert_eq!(
            answer(&mut session, SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, &[], None).await,
            code::GENERAL_ERROR
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn oversized_payloads_are_refused_without_side_effects() {
        let mut session = open(config(200)).await;
        connect(&mut session).await;
        let all = SDIO_GET_ALL_EXT_DEVICE_PROP_INFO;
        let before = session.transaction(all, &[], None).await.unwrap().data;
        let invalid = code::INVALID_PARAMETER;
        // Four bytes for a `UINT8` property, and for a `UINT16` control.
        let set = SDIO_SET_EXT_DEVICE_PROP_VALUE;
        assert_eq!(
            answer(&mut session, set, &[0xD211], Some(&[1, 0, 0, 0])).await,
            invalid
        );
        let control = SDIO_CONTROL_DEVICE;
        for target in [0xD2C1, 0xD2C2] {
            assert_eq!(
                answer(&mut session, control, &[target], Some(&[2, 0, 0, 0])).await,
                invalid
            );
        }
        let after = session.transaction(all, &[], None).await.unwrap().data;
        assert_eq!(before, after, "no property changed");
        assert_eq!(
            answer(&mut session, GET_OBJECT_INFO, &[CAPTURED_HANDLE], None).await,
            INVALID_OBJECT_HANDLE,
            "the shutter did not fire"
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn busy_memory_withholds_captured_object_until_ready() {
        let sim = SonySimConfig {
            warmup_reads: 0,
            initial_busy_polls: 2,
            stale_image: true,
            ..config(200)
        };
        let mut session = open(sim).await;
        connect(&mut session).await;
        for op in [GET_OBJECT_INFO, GET_OBJECT] {
            assert_eq!(
                answer(&mut session, op, &[CAPTURED_HANDLE], None).await,
                INVALID_OBJECT_HANDLE
            );
        }
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn v300_presets_dual_enums_display_only_and_focus_blocks_work() {
        for preset in [
            SonySimConfig::ilce_7m4(),
            SonySimConfig::zv_e10(),
            SonySimConfig::ilce_6700(),
            SonySimConfig::ilme_fx30(),
        ] {
            let mut session = open(preset).await;
            connect(&mut session).await;
            let bytes = session
                .transaction(SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, &[0, 1], None)
                .await
                .unwrap()
                .data;
            assert_ne!(bytes, [] as [u8; 0]);
            session.close().await.unwrap();
        }

        // Display-only property (enabled = 2) rejects writes even with get_set = 1, and V200
        // writes only the single enumeration list for DualEnumeration.
        let mut session = open(SonySimConfig {
            max_version: 200,
            shutter_type: Some(3),
            shutter_type_access: 2,
            ..config(200)
        })
        .await;
        connect(&mut session).await;
        let _ = session
            .transaction(SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, &[], None)
            .await
            .unwrap();
        assert_eq!(
            answer(
                &mut session,
                SDIO_SET_EXT_DEVICE_PROP_VALUE,
                &[u32::from(SHUTTER_TYPE)],
                None
            )
            .await,
            DEVICE_PROP_NOT_SUPPORTED
        );
        session.close().await.unwrap();

        // V300 focus-frame block is appended after the JPEG with matching header offsets.
        let sim = SonySimConfig {
            warmup_reads: 0,
            focus_frame_block: vec![1, 2, 3, 4],
            ..SonySimConfig::ilce_7m4()
        };
        let jpeg_len = sim.live_view_jpeg.len();
        let mut session = open(sim).await;
        connect(&mut session).await;
        let _ = session
            .transaction(SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, &[0, 1], None)
            .await
            .unwrap();
        let lv = session
            .transaction(GET_OBJECT, &[LIVE_VIEW_HANDLE], None)
            .await
            .unwrap()
            .data;
        assert_eq!(lv.len(), 16 + jpeg_len + 4);
        assert_eq!(&lv[16 + jpeg_len..], &[1, 2, 3, 4]);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn range_form_validates_scalar_types_and_imaging_controls() {
        let u16_range = Form::Range(Value::UInt16(2500), Value::UInt16(9900), Value::UInt16(100));
        assert!(!u16_range.allows(&Value::UInt16(2400)));
        assert!(!u16_range.allows(&Value::UInt16(10_000)));
        assert!(!u16_range.allows(&Value::UInt8(2)));
        let u8_range = Form::Range(Value::UInt8(1), Value::UInt8(5), Value::UInt8(1));
        assert!(!u8_range.allows(&Value::UInt8(2)));

        let mut session = Session::new(
            sony_camera_with_imaging(config(200)),
            SessionConfig::default(),
        );
        session.open().await.unwrap();
        connect(&mut session).await;
        assert_eq!(
            answer(&mut session, SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, &[], None).await,
            code::RESPONSE_OK
        );
        let set = SDIO_SET_EXT_DEVICE_PROP_VALUE;
        assert_eq!(
            answer(
                &mut session,
                set,
                &[u32::from(DevicePropCode::CONTRAST.code())],
                Some(&(-3_i8).to_le_bytes())
            )
            .await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(
                &mut session,
                set,
                &[u32::from(DevicePropCode::CONTRAST.code())],
                Some(&4_i8.to_le_bytes())
            )
            .await,
            INVALID_DEVICE_PROP_VALUE
        );
        assert_eq!(
            answer(
                &mut session,
                set,
                &[u32::from(EXPOSURE_TIME)],
                Some(&100_000_u32.to_le_bytes())
            )
            .await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(
                &mut session,
                set,
                &[u32::from(EXPOSURE_TIME)],
                Some(&0_u32.to_le_bytes())
            )
            .await,
            INVALID_DEVICE_PROP_VALUE
        );
        session.close().await.unwrap();

        let mut res_session = Session::new(
            sony_camera_with_imaging(SonySimConfig {
                resolution_controls: ResolutionControls::Present,
                ..config(200)
            }),
            SessionConfig::default(),
        );
        res_session.open().await.unwrap();
        connect(&mut res_session).await;
        assert_eq!(
            answer(
                &mut res_session,
                SDIO_GET_ALL_EXT_DEVICE_PROP_INFO,
                &[],
                None
            )
            .await,
            code::RESPONSE_OK
        );
        assert_eq!(
            answer(
                &mut res_session,
                set,
                &[u32::from(EXPOSURE_TIME)],
                Some(&100_u32.to_le_bytes())
            )
            .await,
            DEVICE_PROP_NOT_SUPPORTED
        );
        res_session.close().await.unwrap();
    }
}
