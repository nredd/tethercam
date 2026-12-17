//! Deterministic in-memory simulated Fujifilm X-series [`PtpSession`] for testing without
//! hardware.
//!
//! [`SimFujifilmSession`] models Fujifilm `DeviceInfo` (`PTP_VENDOR_FUJI = 0x0000000E`), PC Tether
//! properties (`0xD215` `USB_MODE`, `0xD21C` `TETHER_MODE`, `0xD212` `CAPTURE_STATE`, `0x5001`
//! `BATTERY_LEVEL`), `GetThumb` (`0x100A`) / `GetObject` (`0x1009`) live view on handle
//! `0x80000001` with warm-up codes, `InitiateCapture` (`0x100E`) + SDRAM `ObjectAdded` +
//! `GetObjectInfo` / `GetObject` still transfer, and injectable failures (property errors,
//! timeouts, session disconnect, and close failures).
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `config.c`, `ptp.h` (Fujifilm sections)

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::codes::{capture_state, event, handle, op, prop, response, tether_mode, usb_mode};
use super::events::{encode_prop_scalar, parse_prop_scalar};
use crate::ptp::session::{Event, Outcome, PtpSession, SessionError};
use crate::ptp::{
    DataType, DeviceInfo, DevicePropCode, DevicePropDesc, GetSet, ObjectInfo, OperationCode,
    PropertyForm, ResponseCode, Value,
};

/// Default PTP operations advertised by [`SimFujifilmConfig::default`].
const DEFAULT_OPERATIONS: [u16; 10] = [
    0x1001,
    0x1002,
    0x1003,
    op::GET_OBJECT_INFO,
    op::GET_OBJECT,
    op::GET_THUMB,
    op::INITIATE_CAPTURE,
    op::GET_DEVICE_PROP_DESC,
    op::GET_DEVICE_PROP_VALUE,
    op::SET_DEVICE_PROP_VALUE,
];

/// Configuration for [`SimFujifilmSession`].
#[derive(Clone, PartialEq, Eq)]
pub struct SimFujifilmConfig {
    /// `DeviceInfo` dataset returned by `GetDeviceInfo`.
    pub device_info: DeviceInfo,
    /// Optional raw override (corrupt bytes or session error) returned by `GetDeviceInfo`.
    pub device_info_override: Option<Result<Vec<u8>, SessionError>>,
    /// Live-view JPEG bytes returned for handle `0x80000001` once warm-up finishes.
    pub live_view_jpeg: Vec<u8>,
    /// Optional raw bytes returned verbatim for handle `0x80000001` (for malformed-frame tests).
    pub live_view_raw: Option<Vec<u8>>,
    /// Sequence of PTP response codes returned by live-view fetches before frames succeed.
    pub warm_up_codes: Vec<u16>,
    /// Initial `(DataType, value)` for `USB_MODE` (`0xD215`); `None` omits the property.
    pub initial_usb_mode: Option<(DataType, u32)>,
    /// Initial `(DataType, value)` for `TETHER_MODE` (`0xD21C`); `None` omits the property.
    pub initial_tether_mode: Option<(DataType, u32)>,
    /// Initial `(DataType, value)` for `CAPTURE_STATE` (`0xD212`); `None` omits the property.
    pub initial_capture_state: Option<(DataType, u32)>,
    /// Initial `(DataType, value)` for `BATTERY_LEVEL` (`0x5001`); `None` omits the property.
    pub battery_level: Option<(DataType, u32)>,
    /// Synthetic JPEG bytes returned for a captured SDRAM still (`GetObject`).
    pub still_image: Vec<u8>,
    /// Metadata returned by `GetObjectInfo` for `still_handle`.
    pub still_info: ObjectInfo,
    /// Object handle emitted in `ObjectAdded` after `InitiateCapture`.
    pub still_handle: u32,
    /// Number of `InitiateCapture` calls that answer `DeviceBusy` (`0x2019`) before succeeding.
    pub capture_busy_count: u32,
    /// Number of `poll_event_within` calls returning `None` before `ObjectAdded` arrives after
    /// `InitiateCapture`.
    pub capture_event_delay: u32,
    /// Number of `GetDevicePropDesc` calls for `0xD215` answering `DeviceBusy` before succeeding.
    pub prop_busy_count: u32,
    /// Failure injected on `open`.
    pub open_failure: Option<SessionError>,
    /// Failure injected on a specific PTP operation code.
    pub fail_operation: Option<(u16, SessionError)>,
    /// Failure injected on the `n`th (1-based) call of a PTP operation.
    pub fail_nth: Option<(u16, usize, SessionError)>,
    /// Failure injected on `SetDevicePropValue` for `(prop_code, value)`.
    pub fail_prop: Option<(DevicePropCode, u32, SessionError)>,
    /// Failure injected on `GetDevicePropDesc` / `GetDevicePropValue` for `prop_code`.
    pub fail_get_prop: Option<(DevicePropCode, SessionError)>,
    /// Failure injected on interrupt `poll_event_within`.
    pub fail_poll_event: Option<SessionError>,
    /// Optional raw payload override for `(operation, prop_code)`.
    pub raw_prop_override: Option<(u16, DevicePropCode, Vec<u8>)>,
    /// Optional raw payload override returned by `GetObjectInfo` (`0x1008`).
    pub raw_object_info: Option<Vec<u8>>,
    /// Failure injected on `close`.
    pub close_failure: Option<SessionError>,
}

impl fmt::Debug for SimFujifilmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimFujifilmConfig")
            .field("jpeg_bytes", &self.live_view_jpeg.len())
            .field("still_bytes", &self.still_image.len())
            .finish_non_exhaustive()
    }
}

impl Default for SimFujifilmConfig {
    fn default() -> Self {
        let ops: Vec<OperationCode> = DEFAULT_OPERATIONS.into_iter().map(OperationCode).collect();
        let still_image = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9];
        let device_info = DeviceInfo {
            standard_version: 100,
            vendor_extension_id: super::codes::PTP_VENDOR_FUJI,
            vendor_extension_version: 100,
            vendor_extension_desc: String::from("FUJIFILM PTP"),
            functional_mode: 0,
            operations_supported: ops,
            events_supported: Vec::new(),
            device_properties_supported: vec![
                prop::USB_MODE,
                prop::TETHER_MODE,
                prop::CAPTURE_STATE,
                prop::BATTERY_LEVEL,
            ],
            capture_formats: vec![0x3801],
            image_formats: vec![0x3801],
            manufacturer: String::from("FUJIFILM"),
            model: String::from("X-T5 Simulated"),
            device_version: String::from("1.00"),
            serial_number: String::from("000000000001"),
        };
        let still_info = ObjectInfo {
            storage_id: 0x0001_0001,
            object_format: 0x3801,
            object_compressed_size: u32::try_from(still_image.len()).unwrap_or(u32::MAX),
            image_pix_width: 6240,
            image_pix_height: 4160,
            filename: String::from("DSCF0001.JPG"),
            ..ObjectInfo::default()
        };
        Self {
            device_info,
            device_info_override: None,
            live_view_jpeg: vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02, 0xFF, 0xD9],
            live_view_raw: None,
            warm_up_codes: Vec::new(),
            initial_usb_mode: Some((DataType::UInt16, usb_mode::CAMERA)),
            initial_tether_mode: Some((DataType::UInt16, tether_mode::OFF)),
            initial_capture_state: Some((DataType::UInt16, capture_state::IDLE)),
            battery_level: Some((DataType::UInt8, 85)),
            still_image,
            still_info,
            still_handle: 0x0001_0001,
            capture_busy_count: 0,
            capture_event_delay: 0,
            prop_busy_count: 0,
            open_failure: None,
            fail_operation: None,
            fail_nth: None,
            fail_prop: None,
            fail_get_prop: None,
            fail_poll_event: None,
            raw_prop_override: None,
            raw_object_info: None,
            close_failure: None,
        }
    }
}

/// Recorded PTP command observed by [`SimFujifilmSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCommand {
    /// PTP operation code.
    pub operation: u16,
    /// Command parameters.
    pub params: Vec<u32>,
}

/// Deterministic in-memory simulated Fujifilm X-series [`PtpSession`].
pub struct SimFujifilmSession {
    config: SimFujifilmConfig,
    warm_up: VecDeque<u16>,
    open: bool,
    usb_mode: Option<(DataType, u32)>,
    tether_mode: Option<(DataType, u32)>,
    capture_state: Option<(DataType, u32)>,
    battery_level: Option<(DataType, u32)>,
    capture_busy_left: u32,
    prop_busy_left: u32,
    pending_still_delay: Option<u32>,
    still_ready: bool,
    events: VecDeque<Event>,
    held_events: VecDeque<Event>,
    close_count: u32,
    commands: Vec<RecordedCommand>,
    clock: fn() -> Instant,
}

impl fmt::Debug for SimFujifilmSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimFujifilmSession")
            .field("open", &self.open)
            .field("usb_mode", &self.usb_mode)
            .field("tether_mode", &self.tether_mode)
            .field("capture_state", &self.capture_state)
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

impl SimFujifilmSession {
    /// Creates a new closed Fujifilm simulator with `config`.
    #[must_use]
    pub fn new(config: SimFujifilmConfig) -> Self {
        let warm_up = VecDeque::from(config.warm_up_codes.clone());
        let usb_mode = config.initial_usb_mode;
        let tether_mode = config.initial_tether_mode;
        let capture_state = config.initial_capture_state;
        let battery_level = config.battery_level;
        let capture_busy_left = config.capture_busy_count;
        let prop_busy_left = config.prop_busy_count;
        Self {
            config,
            warm_up,
            open: false,
            usb_mode,
            tether_mode,
            capture_state,
            battery_level,
            capture_busy_left,
            prop_busy_left,
            pending_still_delay: None,
            still_ready: false,
            events: VecDeque::new(),
            held_events: VecDeque::new(),
            close_count: 0,
            commands: Vec::new(),
            clock: Instant::now,
        }
    }

    /// Replaces the session's monotonic clock for deterministic timeout tests.
    #[must_use]
    pub const fn with_clock(mut self, clock: fn() -> Instant) -> Self {
        self.clock = clock;
        self
    }

    /// Queues an asynchronous PTP interrupt event to be delivered on `poll_event_within`.
    pub fn push_event(&mut self, event: Event) {
        self.events.push_back(event);
    }

    /// Holds events queued so far until the first live-view fetch or `InitiateCapture`, so the
    /// handshake event drain does not consume them.
    pub fn hold_events_until_live_view(&mut self) {
        self.held_events.append(&mut self.events);
    }

    #[cfg(test)]
    pub(crate) fn set_fail_poll_event(&mut self, err: Option<SessionError>) {
        self.config.fail_poll_event = err;
    }

    /// Updates `CAPTURE_STATE` (`0xD212`) on the simulated camera.
    pub fn set_capture_state(&mut self, value: u32) {
        if let Some((dt, _)) = self.capture_state {
            self.capture_state = Some((dt, value));
        }
    }

    /// Updates `BATTERY_LEVEL` (`0x5001`) on the simulated camera.
    pub fn set_battery_level(&mut self, value: u32) {
        if let Some((dt, _)) = self.battery_level {
            self.battery_level = Some((dt, value));
        }
    }

    /// Current value of `USB_MODE` (`0xD215`), if present.
    #[must_use]
    pub fn usb_mode(&self) -> Option<u32> {
        self.usb_mode.map(|(_, v)| v)
    }

    /// Current value of `TETHER_MODE` (`0xD21C`), if present.
    #[must_use]
    pub fn tether_mode(&self) -> Option<u32> {
        self.tether_mode.map(|(_, v)| v)
    }

    /// Current value of `CAPTURE_STATE` (`0xD212`), if present.
    #[must_use]
    pub fn capture_state(&self) -> Option<u32> {
        self.capture_state.map(|(_, v)| v)
    }

    /// Number of times `close` has been invoked.
    #[must_use]
    pub const fn close_count(&self) -> u32 {
        self.close_count
    }

    /// Ordered log of PTP transactions received by this simulator.
    #[must_use]
    pub fn commands(&self) -> &[RecordedCommand] {
        &self.commands
    }

    fn prop_entry(&self, code: DevicePropCode) -> Option<(DataType, u32)> {
        if code == prop::USB_MODE {
            self.usb_mode
        } else if code == prop::TETHER_MODE {
            self.tether_mode
        } else if code == prop::CAPTURE_STATE {
            self.capture_state
        } else if code == prop::BATTERY_LEVEL {
            self.battery_level
        } else {
            None
        }
    }

    fn handle_get_prop_desc(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        let Some(code) = params
            .first()
            .and_then(|&v| u16::try_from(v).ok())
            .map(DevicePropCode)
        else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        if let Some((fail_code, err)) = &self.config.fail_get_prop
            && *fail_code == code
        {
            return Err(err.clone());
        }
        if code == prop::USB_MODE && self.prop_busy_left > 0 {
            self.prop_busy_left -= 1;
            return Err(response_error(response::DEVICE_BUSY));
        }
        let Some((dt, cur)) = self.prop_entry(code) else {
            return Err(response_error(response::DEVICE_PROP_NOT_SUPPORTED));
        };
        let value = scalar_value(dt, cur);
        let desc = DevicePropDesc {
            code,
            get_set: GetSet::GetSet,
            factory_default: value.clone(),
            current: value,
            form: PropertyForm::None,
        };
        Ok(Outcome {
            data: desc.to_bytes().unwrap_or_default(),
            params: Vec::new(),
        })
    }

    fn handle_get_prop_value(&self, params: &[u32]) -> Result<Outcome, SessionError> {
        let Some(code) = params
            .first()
            .and_then(|&v| u16::try_from(v).ok())
            .map(DevicePropCode)
        else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        if let Some((fail_code, err)) = &self.config.fail_get_prop
            && *fail_code == code
        {
            return Err(err.clone());
        }
        let Some((dt, cur)) = self.prop_entry(code) else {
            return Err(response_error(response::DEVICE_PROP_NOT_SUPPORTED));
        };
        let data = encode_prop_scalar(dt, cur).unwrap_or_default();
        Ok(Outcome {
            data,
            params: Vec::new(),
        })
    }

    fn handle_set_prop_value(
        &mut self, params: &[u32], data_out: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        let Some(code) = params
            .first()
            .and_then(|&v| u16::try_from(v).ok())
            .map(DevicePropCode)
        else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        let Some(bytes) = data_out else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        let Ok(value) = parse_prop_scalar(bytes) else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        if let Some((fail_code, fail_val, err)) = &self.config.fail_prop
            && *fail_code == code
            && *fail_val == value
        {
            return Err(err.clone());
        }
        if code == prop::USB_MODE
            && let Some((dt, _)) = self.usb_mode
        {
            self.usb_mode = Some((dt, value));
            Ok(Outcome::default())
        } else if code == prop::TETHER_MODE
            && let Some((dt, _)) = self.tether_mode
        {
            self.tether_mode = Some((dt, value));
            Ok(Outcome::default())
        } else {
            Err(response_error(response::DEVICE_PROP_NOT_SUPPORTED))
        }
    }

    fn handle_live_view(&mut self, max_bytes: usize) -> Result<Outcome, SessionError> {
        self.events.append(&mut self.held_events);
        if let Some(code) = self.warm_up.pop_front() {
            return Err(response_error(code));
        }
        if self
            .tether_mode
            .is_some_and(|(_, v)| v != tether_mode::PC_LIVE_VIEW)
        {
            return Err(response_error(response::NO_THUMBNAIL_PRESENT));
        }
        let data = self
            .config
            .live_view_raw
            .clone()
            .unwrap_or_else(|| self.config.live_view_jpeg.clone());
        if data.len() > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced: data.len(),
                limit: max_bytes,
            });
        }
        Ok(Outcome {
            data,
            params: Vec::new(),
        })
    }

    fn handle_initiate_capture(&mut self) -> Result<Outcome, SessionError> {
        self.events.append(&mut self.held_events);
        if self.capture_busy_left > 0 {
            self.capture_busy_left -= 1;
            return Err(response_error(response::DEVICE_BUSY));
        }
        self.pending_still_delay = Some(self.config.capture_event_delay);
        self.still_ready = true;
        if let Some((dt, _)) = self.capture_state {
            self.capture_state = Some((dt, capture_state::IMAGE_READY));
        }
        Ok(Outcome::default())
    }

    fn handle_get_object_info(
        &self, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        if !self.still_ready || params.first().copied() != Some(self.config.still_handle) {
            return Err(response_error(response::INVALID_OBJECT_HANDLE));
        }
        let data = self
            .config
            .raw_object_info
            .clone()
            .unwrap_or_else(|| self.config.still_info.to_bytes().unwrap_or_default());
        if data.len() > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced: data.len(),
                limit: max_bytes,
            });
        }
        Ok(Outcome {
            data,
            params: Vec::new(),
        })
    }

    fn handle_get_object(
        &mut self, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        let target = params.first().copied();
        if target == Some(handle::LIVE_VIEW) {
            return self.handle_live_view(max_bytes);
        }
        if !self.still_ready || target != Some(self.config.still_handle) {
            return Err(response_error(response::INVALID_OBJECT_HANDLE));
        }
        if self.config.still_image.len() > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced: self.config.still_image.len(),
                limit: max_bytes,
            });
        }
        self.still_ready = false;
        if let Some((dt, _)) = self.capture_state {
            self.capture_state = Some((dt, capture_state::IDLE));
        }
        Ok(Outcome {
            data: self.config.still_image.clone(),
            params: Vec::new(),
        })
    }

    fn dispatch(
        &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>, max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        if !self.open {
            return Err(SessionError::NotOpen);
        }
        self.commands.push(RecordedCommand {
            operation,
            params: params.to_vec(),
        });
        let result = self.operation_result(operation, params, data_out, max_bytes);
        self.record_session_loss(result)
    }

    fn record_session_loss<T>(
        &mut self, result: Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        if matches!(result, Err(SessionError::Transport(_))) {
            self.open = false;
        }
        result
    }

    fn operation_result(
        &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>, max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        if let Some((fail_op, err)) = &self.config.fail_operation
            && *fail_op == operation
        {
            return Err(err.clone());
        }
        if let Some((fail_op, nth, err)) = &self.config.fail_nth
            && *fail_op == operation
            && self
                .commands
                .iter()
                .filter(|c| c.operation == operation)
                .count()
                == *nth
        {
            return Err(err.clone());
        }
        if let Some((op_code, prop_code, raw)) = &self.config.raw_prop_override
            && *op_code == operation
            && params.first().copied() == Some(u32::from(prop_code.0))
        {
            return Ok(Outcome {
                data: raw.clone(),
                params: Vec::new(),
            });
        }
        match operation {
            op::GET_DEVICE_PROP_DESC => self.handle_get_prop_desc(params),
            op::GET_DEVICE_PROP_VALUE => self.handle_get_prop_value(params),
            op::SET_DEVICE_PROP_VALUE => self.handle_set_prop_value(params, data_out),
            op::GET_THUMB if params.first().copied() == Some(handle::LIVE_VIEW) => {
                self.handle_live_view(max_bytes)
            }
            op::GET_OBJECT_INFO => self.handle_get_object_info(params, max_bytes),
            op::GET_OBJECT => self.handle_get_object(params, max_bytes),
            op::INITIATE_CAPTURE => self.handle_initiate_capture(),
            _ => Err(response_error(response::OPERATION_NOT_SUPPORTED)),
        }
    }
}

impl PtpSession for SimFujifilmSession {
    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn open(&mut self) -> impl Future<Output = Result<(), SessionError>> + Send {
        if self.open {
            return std::future::ready(Err(SessionError::AlreadyOpen));
        }
        if let Some(err) = self.config.open_failure.clone() {
            return std::future::ready(Err(err));
        }
        self.open = true;
        std::future::ready(Ok(()))
    }

    fn close(&mut self) -> impl Future<Output = Result<(), SessionError>> + Send {
        self.close_count += 1;
        self.open = false;
        if let Some(err) = self.config.close_failure.clone() {
            return std::future::ready(Err(err));
        }
        std::future::ready(Ok(()))
    }

    fn transaction(
        &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        std::future::ready(self.dispatch(operation, params, data_out, usize::MAX))
    }

    fn receive_bounded(
        &mut self, operation: u16, params: &[u32], max_bytes: usize,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        let supported = matches!(
            operation,
            op::GET_THUMB | op::GET_OBJECT | op::GET_OBJECT_INFO
        );
        std::future::ready(if supported {
            self.dispatch(operation, params, None, max_bytes)
        } else {
            Err(SessionError::BoundedReceiveUnsupported)
        })
    }

    fn transaction_within(
        &mut self, _limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        std::future::ready(self.dispatch(operation, params, data_out, usize::MAX))
    }

    fn get_device_info(&mut self) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send {
        if !self.open {
            return std::future::ready(Err(SessionError::NotOpen));
        }
        if let Some(err) = self.config.fail_poll_event.clone() {
            return std::future::ready(Err(self.record_session_loss(Err(err)).unwrap_err()));
        }
        if let Some(override_result) = self.config.device_info_override.clone() {
            return std::future::ready(self.record_session_loss(override_result));
        }
        std::future::ready(Ok(self.config.device_info.to_bytes().unwrap_or_default()))
    }

    fn poll_event(&mut self) -> impl Future<Output = Result<Option<Event>, SessionError>> + Send {
        self.poll_event_within(Duration::ZERO)
    }

    fn poll_event_within(
        &mut self, _timeout: Duration,
    ) -> impl Future<Output = Result<Option<Event>, SessionError>> + Send {
        if !self.open {
            return std::future::ready(Err(SessionError::NotOpen));
        }
        if let Some(err) = self.config.fail_poll_event.clone() {
            return std::future::ready(Err(self.record_session_loss(Err(err)).unwrap_err()));
        }
        if let Some(event) = self.events.pop_front() {
            return std::future::ready(Ok(Some(event)));
        }
        if let Some(delay) = self.pending_still_delay {
            if delay == 0 {
                self.pending_still_delay = None;
                return std::future::ready(Ok(Some(Event {
                    code: event::OBJECT_ADDED,
                    transaction_id: 1,
                    params: vec![self.config.still_handle],
                })));
            }
            self.pending_still_delay = Some(delay - 1);
        }
        std::future::ready(Ok(None))
    }
}

fn scalar_value(data_type: DataType, value: u32) -> Value {
    match data_type {
        DataType::UInt8 => Value::UInt8(u8::try_from(value).unwrap_or(u8::MAX)),
        DataType::UInt16 => Value::UInt16(u16::try_from(value).unwrap_or(u16::MAX)),
        _ => Value::UInt32(value),
    }
}

fn response_error(code: u16) -> SessionError {
    SessionError::Response {
        code,
        params: Vec::new(),
    }
}
