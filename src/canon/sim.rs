//! Deterministic in-memory simulated Canon EOS [`PtpSession`] for testing without hardware.
//!
//! [`SimCanonSession`] models Canon EOS remote-mode and event-mode activation, EVF setup and
//! teardown (`0xD1B1` / `0xD1B0`), a bulk initial property dump after `SetEventMode(1)` (with an
//! optional delay, as on bodies polled too early), warm-up `0xA102`/`0x2019` viewfinder retries,
//! `GetEventData` (`0x9116`) record-stream draining with the `08 00 00 00 00 00 00 00`
//! terminator, and injectable failures (EVF teardown failure, close failure, and session
//! disconnect).
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS sections)

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::codes::{battery, event, evf_output, op, prop, release_button, response};
use crate::ptp::codes::FORMAT_EXIF_JPEG;
use crate::ptp::session::{Event, Outcome, PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, Reader, ResponseCode};

/// Default Canon EOS operations advertised by [`SimCanonConfig::default`].
const DEFAULT_OPERATIONS: [u16; 14] = [
    OperationCode::GET_DEVICE_INFO.code(),
    OperationCode::OPEN_SESSION.code(),
    OperationCode::CLOSE_SESSION.code(),
    op::GET_OBJECT,
    op::SET_DEVICE_PROP_VALUE_EX,
    op::SET_REMOTE_MODE,
    op::SET_EVENT_MODE,
    op::GET_EVENT_DATA,
    op::TRANSFER_COMPLETE,
    op::CANCEL_TRANSFER,
    op::KEEP_DEVICE_ON,
    op::REMOTE_RELEASE_ON,
    op::REMOTE_RELEASE_OFF,
    op::GET_VIEWFINDER_DATA,
];

/// Configuration for [`SimCanonSession`].
#[derive(Clone, PartialEq, Eq)]
pub struct SimCanonConfig {
    /// `DeviceInfo` dataset returned by `GetDeviceInfo`.
    pub device_info: DeviceInfo,
    /// Optional raw override (corrupt bytes or session error) returned by `GetDeviceInfo`.
    pub device_info_override: Option<Result<Vec<u8>, SessionError>>,
    /// JPEG preview carried in a type-`1` segment of the `GetViewFinderData` response, between
    /// a histogram (type `17`) segment and a trailing unknown (type `9`) segment, once warm-up
    /// finishes.
    pub live_view_jpeg: Vec<u8>,
    /// When set, returned verbatim as the `GetViewFinderData` payload instead of the segmented
    /// encoding of [`SimCanonConfig::live_view_jpeg`] (for malformed-framing tests).
    pub live_view_raw: Option<Vec<u8>>,
    /// Sequence of PTP response codes returned by `GetViewFinderData` before frames succeed
    /// (for example `[0xA102, 0x2019]` to model EVF warm-up).
    pub warm_up_codes: Vec<u16>,
    /// Still bytes returned by `GetObject` (`0x1009`) for captured handles.
    pub still_bytes: Vec<u8>,
    /// Object handle queued when a remote shutter release completes.
    pub capture_handle: u32,
    /// Number of `GetEventData` calls answered without the capture event before queuing it.
    pub capture_event_delay: u32,
    /// When `true` (default), still capture queues `RequestObjectTransfer` (`0xC186`); when
    /// `false`, it queues `ObjectAddedEx` (`0xC181`).
    pub capture_request_transfer: bool,
    /// Optional battery power enumeration (see [`battery`]) in the initial property dump.
    pub battery_level: Option<u16>,
    /// `EVFMode` (`0xD1B1`) in the initial property dump; `None` models a body that does not
    /// report it.
    pub initial_evf_mode: Option<u16>,
    /// `EVFOutputDevice` (`0xD1B0`) in the initial property dump; `None` models a body that never
    /// reports it.
    pub initial_evf_output: Option<u32>,
    /// Number of `GetEventData` calls answered with an empty stream before the initial property
    /// dump arrives (bodies polled too early).
    pub initial_dump_delay: u32,
    /// Failure injected on `open`.
    pub open_failure: Option<SessionError>,
    /// Failure injected on a specific PTP operation code.
    pub fail_operation: Option<(u16, SessionError)>,
    /// Failure injected on a PTP operation only when its first parameter equals the value (for
    /// example `SetRemoteMode(0)` during teardown).
    pub fail_param: Option<(u16, u32, SessionError)>,
    /// Failure injected on the `n`th (1-based) call of a PTP operation only (for example the
    /// third `GetEventData`, the first one after a default handshake).
    pub fail_nth: Option<(u16, usize, SessionError)>,
    /// Failure injected on `SetDevicePropValueEx` for `(prop_code, value)`.
    pub fail_prop: Option<(DevicePropCode, u32, SessionError)>,
    /// Failure injected on `close`.
    pub close_failure: Option<SessionError>,
}

impl fmt::Debug for SimCanonConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimCanonConfig")
            .field("jpeg_bytes", &self.live_view_jpeg.len())
            .field("still_bytes", &self.still_bytes.len())
            .finish_non_exhaustive()
    }
}

impl Default for SimCanonConfig {
    fn default() -> Self {
        let ops: Vec<OperationCode> = DEFAULT_OPERATIONS.into_iter().map(OperationCode).collect();
        let sample_jpeg = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02, 0xFF, 0xD9];
        let device_info = DeviceInfo {
            standard_version: 100,
            vendor_extension_id: super::codes::PTP_VENDOR_CANON,
            vendor_extension_version: 100,
            vendor_extension_desc: String::from("Canon EOS PTP"),
            functional_mode: 0,
            operations_supported: ops,
            events_supported: Vec::new(),
            device_properties_supported: vec![
                prop::BATTERY_LEVEL,
                prop::EVF_OUTPUT_DEVICE,
                prop::EVF_MODE,
            ],
            capture_formats: vec![FORMAT_EXIF_JPEG],
            image_formats: vec![FORMAT_EXIF_JPEG],
            manufacturer: String::from("Canon Inc."),
            model: String::from("EOS Simulated"),
            device_version: String::from("1.0.0"),
            serial_number: String::from("000000000001"),
        };
        Self {
            device_info,
            device_info_override: None,
            live_view_jpeg: sample_jpeg.clone(),
            live_view_raw: None,
            warm_up_codes: Vec::new(),
            still_bytes: sample_jpeg,
            capture_handle: 0x0001_0001,
            capture_event_delay: 0,
            capture_request_transfer: true,
            battery_level: Some(battery::FULL),
            initial_evf_mode: Some(0),
            initial_evf_output: Some(evf_output::OFF),
            initial_dump_delay: 0,
            open_failure: None,
            fail_operation: None,
            fail_param: None,
            fail_nth: None,
            fail_prop: None,
            close_failure: None,
        }
    }
}

/// Recorded PTP command observed by [`SimCanonSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCommand {
    /// PTP operation code.
    pub operation: u16,
    /// Command parameters.
    pub params: Vec<u32>,
}

#[derive(Debug, Default)]
struct ShutterState {
    half_pressed: bool,
    full_pressed: bool,
}

/// Deterministic in-memory simulated Canon EOS [`PtpSession`].
pub struct SimCanonSession {
    config: SimCanonConfig,
    warm_up: VecDeque<u16>,
    open: bool,
    remote_mode: u32,
    event_mode: u32,
    evf_mode: u32,
    evf_output: u32,
    shutter: ShutterState,
    capture_delay_left: Option<u32>,
    still_handles: Vec<u32>,
    transferred_handles: Vec<u32>,
    cancelled_handles: Vec<u32>,
    keep_alive_count: u32,
    close_count: u32,
    pending_events: Vec<u8>,
    #[cfg(test)]
    repeated_events: Vec<u8>,
    #[cfg(test)]
    post_shutter_events: Vec<u8>,
    held_events: Vec<u8>,
    initial_dump_pending: bool,
    initial_dump_delay_left: u32,
    commands: Vec<RecordedCommand>,
    clock: fn() -> Instant,
}

impl fmt::Debug for SimCanonSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimCanonSession")
            .field("open", &self.open)
            .field("pending_bytes", &self.pending_events.len())
            .field("held_bytes", &self.held_events.len())
            .finish_non_exhaustive()
    }
}

impl SimCanonSession {
    /// Creates a new closed Canon EOS simulator with `config`.
    #[must_use]
    pub fn new(config: SimCanonConfig) -> Self {
        let warm_up = VecDeque::from(config.warm_up_codes.clone());
        let evf_mode = u32::from(config.initial_evf_mode.unwrap_or(0));
        let evf_output = config.initial_evf_output.unwrap_or(evf_output::OFF);
        Self {
            config,
            warm_up,
            open: false,
            remote_mode: 0,
            event_mode: 0,
            evf_mode,
            evf_output,
            shutter: ShutterState::default(),
            capture_delay_left: None,
            still_handles: Vec::new(),
            transferred_handles: Vec::new(),
            cancelled_handles: Vec::new(),
            keep_alive_count: 0,
            close_count: 0,
            pending_events: Vec::new(),
            #[cfg(test)]
            repeated_events: Vec::new(),
            #[cfg(test)]
            post_shutter_events: Vec::new(),
            held_events: Vec::new(),
            initial_dump_pending: false,
            initial_dump_delay_left: 0,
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

    /// Moves every event pushed so far out of the next `GetEventData` payload and holds it
    /// until `EVFOutputDevice` is set to PC, so a body closure sees it through `pump_events`
    /// rather than the handshake draining it.
    pub fn hold_events_until_live_view(&mut self) {
        self.held_events.append(&mut self.pending_events);
    }

    #[cfg(test)]
    pub(super) fn hold_events_until_shutter(&mut self) {
        self.post_shutter_events.append(&mut self.pending_events);
    }

    /// Repeats a well-formed event in every `GetEventData` response in drain tests.
    #[cfg(test)]
    pub(super) fn repeat_events(&mut self) {
        self.repeated_events = vec![8, 0, 0, 0, 0x99, 0xC1, 0, 0];
    }

    /// Appends raw bytes to the next `GetEventData` (`0x9116`) payload.
    pub fn push_raw_events(&mut self, bytes: &[u8]) {
        self.pending_events.extend_from_slice(bytes);
    }

    /// Appends a `PropValueChanged` (`0xC189`) record with a 4-byte little-endian `value` to the
    /// next `GetEventData` payload.
    pub fn push_property_changed(&mut self, code: DevicePropCode, value: u32) {
        self.push_property_raw(code, &value.to_le_bytes());
    }

    /// Appends a `PropValueChanged` (`0xC189`) record carrying raw `value` bytes (for example a
    /// string or a short value) to the next `GetEventData` payload.
    pub fn push_property_raw(&mut self, code: DevicePropCode, value: &[u8]) {
        push_property_record(&mut self.pending_events, code, value);
    }

    /// Appends an `ObjectAddedEx` (`0xC181`) or `ObjectAddedEx64` (`0xC1A7`) record to the next
    /// `GetEventData` payload, laid out as `libgphoto2` `PTP_cee_OA_*` / `PTP_cee_OA64_*`.
    pub fn push_object_added(
        &mut self, handle: u32, format: u16, size: u32, filename: &str, ex64: bool,
    ) {
        let (code, name_offset) = if ex64 {
            (event::OBJECT_ADDED_EX64, 0x24)
        } else {
            (event::OBJECT_ADDED_EX, 0x20)
        };
        let mut payload = handle.to_le_bytes().to_vec();
        payload.extend_from_slice(&0x0001_0001u32.to_le_bytes());
        payload.extend_from_slice(&format.to_le_bytes());
        payload.extend_from_slice(&[0; 10]);
        payload.extend_from_slice(&size.to_le_bytes());
        // Zero padding up to the filename (`name_offset` minus the fields written so far).
        payload.extend(std::iter::repeat_n(0, name_offset - 24));
        payload.extend_from_slice(filename.as_bytes());
        payload.push(0);
        push_event_record(&mut self.pending_events, code, &payload);
    }

    /// Appends a `RequestObjectTransfer` (`0xC186`) record to the next `GetEventData` payload,
    /// laid out as `libgphoto2` `PTP_cee_OI_*`.
    pub fn push_request_object_transfer(
        &mut self, handle: u32, format: u16, size: u32, filename: &str,
    ) {
        let mut payload = handle.to_le_bytes().to_vec();
        payload.extend_from_slice(&format.to_le_bytes());
        payload.extend_from_slice(&[0; 6]);
        payload.extend_from_slice(&size.to_le_bytes());
        payload.extend_from_slice(&[0; 4]);
        payload.extend_from_slice(filename.as_bytes());
        payload.push(0);
        push_event_record(
            &mut self.pending_events,
            event::REQUEST_OBJECT_TRANSFER,
            &payload,
        );
    }

    /// Current remote-mode flag (`0x9114`).
    #[must_use]
    pub const fn remote_mode(&self) -> u32 {
        self.remote_mode
    }

    /// Current event-mode flag (`0x9115`).
    #[must_use]
    pub const fn event_mode(&self) -> u32 {
        self.event_mode
    }

    /// Current EVF mode (`0xD1B1`).
    #[must_use]
    pub const fn evf_mode(&self) -> u32 {
        self.evf_mode
    }

    /// Current EVF output device (`0xD1B0`).
    #[must_use]
    pub const fn evf_output(&self) -> u32 {
        self.evf_output
    }

    /// Whether the half-press shutter stage is currently held down.
    #[must_use]
    pub const fn shutter_half_pressed(&self) -> bool {
        self.shutter.half_pressed
    }

    /// Whether the full-press shutter stage is currently held down.
    #[must_use]
    pub const fn shutter_full_pressed(&self) -> bool {
        self.shutter.full_pressed
    }

    /// Object handles confirmed via `TransferComplete` (`0x9117`).
    #[must_use]
    pub fn transferred_handles(&self) -> &[u32] {
        &self.transferred_handles
    }

    /// Object handles cancelled via `CancelTransfer` (`0x9118`).
    #[must_use]
    pub fn cancelled_handles(&self) -> &[u32] {
        &self.cancelled_handles
    }

    /// Number of successful `KeepDeviceOn` (`0x911D`) keepalive commands received.
    #[must_use]
    pub const fn keep_alive_count(&self) -> u32 {
        self.keep_alive_count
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

    fn handle_set_prop_ex(&mut self, data_out: Option<&[u8]>) -> Result<Outcome, SessionError> {
        let Some(bytes) = data_out else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        let mut reader = Reader::new(bytes);
        let (Ok(size), Ok(raw_code), Ok(value)) = (reader.u32(), reader.u32(), reader.u32()) else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        if size != 12 {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        }
        let Ok(code) = u16::try_from(raw_code).map(DevicePropCode) else {
            return Err(response_error(
                ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            ));
        };
        if let Some((fail_code, fail_val, err)) = &self.config.fail_prop
            && *fail_code == code
            && *fail_val == value
        {
            return Err(err.clone());
        }
        if code == prop::EVF_MODE {
            self.evf_mode = value;
            Ok(Outcome::default())
        } else if code == prop::EVF_OUTPUT_DEVICE {
            self.evf_output = value;
            if value == evf_output::PC {
                self.pending_events.append(&mut self.held_events);
            }
            Ok(Outcome::default())
        } else {
            Err(response_error(
                ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            ))
        }
    }

    /// Queues the bulk property dump a body sends after `SetEventMode(1)`.
    fn initial_dump(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut push = |code: DevicePropCode, value: &[u8]| {
            push_property_record(&mut out, code, value);
        };
        if let Some(level) = self.config.battery_level {
            // `u16` properties still occupy four bytes on the wire.
            push(prop::BATTERY_LEVEL, &u32::from(level).to_le_bytes());
        }
        if self.config.initial_evf_mode.is_some() {
            push(prop::EVF_MODE, &self.evf_mode.to_le_bytes());
        }
        if self.config.initial_evf_output.is_some() {
            push(prop::EVF_OUTPUT_DEVICE, &self.evf_output.to_le_bytes());
        }
        out
    }

    fn handle_get_event_data(&mut self) -> Outcome {
        let mut data = Vec::new();
        if self.initial_dump_pending {
            if self.initial_dump_delay_left == 0 {
                data = self.initial_dump();
                self.initial_dump_pending = false;
            } else {
                self.initial_dump_delay_left -= 1;
            }
        } else if let Some(delay) = self.capture_delay_left {
            if delay == 0 {
                self.capture_delay_left = None;
                let handle = self.config.capture_handle;
                let len = u32::try_from(self.config.still_bytes.len()).unwrap_or(u32::MAX);
                if self.config.capture_request_transfer {
                    self.push_request_object_transfer(
                        handle,
                        FORMAT_EXIF_JPEG,
                        len,
                        "IMG_0001.JPG",
                    );
                } else {
                    self.push_object_added(handle, FORMAT_EXIF_JPEG, len, "IMG_0001.JPG", false);
                }
            } else {
                self.capture_delay_left = Some(delay - 1);
            }
        }
        data.append(&mut self.pending_events);
        #[cfg(test)]
        data.extend_from_slice(&self.repeated_events);
        data.extend_from_slice(&EVENT_TERMINATOR);
        Outcome {
            data,
            params: Vec::new(),
        }
    }

    fn schedule_capture(&mut self) {
        self.still_handles.push(self.config.capture_handle);
        #[cfg(test)]
        self.pending_events.append(&mut self.post_shutter_events);
        self.capture_delay_left = Some(self.config.capture_event_delay);
    }

    fn handle_remote_release_on(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        match params.first().copied() {
            Some(release_button::HALF_PRESS) => {
                self.shutter.half_pressed = true;
                Ok(Outcome::default())
            }
            Some(release_button::FULL_PRESS) => {
                self.shutter.full_pressed = true;
                self.schedule_capture();
                Ok(Outcome::default())
            }
            _ => Err(response_error(ResponseCode::INVALID_PARAMETER.code())),
        }
    }

    fn handle_remote_release_off(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        match params.first().copied() {
            Some(release_button::HALF_PRESS) => {
                self.shutter.half_pressed = false;
                Ok(Outcome::default())
            }
            Some(release_button::FULL_PRESS) => {
                self.shutter.full_pressed = false;
                Ok(Outcome::default())
            }
            _ => Err(response_error(ResponseCode::INVALID_PARAMETER.code())),
        }
    }

    fn handle_get_object(&self, params: &[u32], max_bytes: usize) -> Result<Outcome, SessionError> {
        let handle = params.first().copied().unwrap_or(0);
        if !self.still_handles.contains(&handle) {
            return Err(response_error(ResponseCode::INVALID_OBJECT_HANDLE.code()));
        }
        let announced = self.config.still_bytes.len();
        if announced > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced,
                limit: max_bytes,
            });
        }
        Ok(Outcome {
            data: self.config.still_bytes.clone(),
            params: Vec::new(),
        })
    }

    fn handle_transfer_ack(&mut self, params: &[u32], complete: bool) -> Outcome {
        let handle = params.first().copied().unwrap_or(0);
        if let Some(pos) = self.still_handles.iter().position(|&h| h == handle) {
            self.still_handles.remove(pos);
        }
        if complete {
            self.transferred_handles.push(handle);
        } else {
            self.cancelled_handles.push(handle);
        }
        Outcome::default()
    }

    fn handle_viewfinder(&mut self, max_bytes: usize) -> Result<Outcome, SessionError> {
        if let Some(code) = self.warm_up.pop_front() {
            return Err(response_error(code));
        }
        if self.evf_output & evf_output::PC == 0 {
            return Err(response_error(response::EVF_NOT_READY));
        }
        // Three segment headers plus the four- and three-byte metadata payloads.
        let announced = self.config.live_view_raw.as_ref().map_or(
            self.config.live_view_jpeg.len().saturating_add(31),
            Vec::len,
        );
        if announced > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced,
                limit: max_bytes,
            });
        }
        let data = self.config.live_view_raw.clone().unwrap_or_else(|| {
            let mut data = encode_segment(17, &[0; 4]);
            data.extend(encode_segment(1, &self.config.live_view_jpeg));
            data.extend(encode_segment(9, &[0xAA; 3]));
            data
        });
        Ok(Outcome {
            data,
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

    /// All injected transport failures model loss of the current session, regardless of selector.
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
        if let Some((fail_op, fail_value, err)) = &self.config.fail_param
            && *fail_op == operation
            && params.first() == Some(fail_value)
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
        match operation {
            op::SET_REMOTE_MODE => {
                self.remote_mode = params.first().copied().unwrap_or(0);
                Ok(Outcome::default())
            }
            op::SET_EVENT_MODE => {
                self.event_mode = params.first().copied().unwrap_or(0);
                self.initial_dump_pending = self.event_mode != 0;
                self.initial_dump_delay_left = self.config.initial_dump_delay;
                Ok(Outcome::default())
            }
            op::SET_DEVICE_PROP_VALUE_EX => self.handle_set_prop_ex(data_out),
            op::GET_EVENT_DATA => Ok(self.handle_get_event_data()),
            op::GET_VIEWFINDER_DATA => self.handle_viewfinder(max_bytes),
            op::REMOTE_RELEASE_ON => self.handle_remote_release_on(params),
            op::REMOTE_RELEASE_OFF => self.handle_remote_release_off(params),
            op::REMOTE_RELEASE => {
                self.schedule_capture();
                Ok(Outcome::default())
            }
            op::GET_OBJECT => self.handle_get_object(params, max_bytes),
            op::TRANSFER_COMPLETE => Ok(self.handle_transfer_ack(params, true)),
            op::CANCEL_TRANSFER => Ok(self.handle_transfer_ack(params, false)),
            op::KEEP_DEVICE_ON => {
                self.keep_alive_count += 1;
                Ok(Outcome::default())
            }
            _ => Err(response_error(ResponseCode::OPERATION_NOT_SUPPORTED.code())),
        }
    }
}

impl PtpSession for SimCanonSession {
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
        std::future::ready(
            if operation == op::GET_VIEWFINDER_DATA || operation == op::GET_OBJECT {
                self.dispatch(operation, params, None, max_bytes)
            } else {
                Err(SessionError::BoundedReceiveUnsupported)
            },
        )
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
        std::future::ready(Ok(None))
    }
}

/// End-of-stream record of `GetEventData`: `size == 8`, `event_code == 0`.
const EVENT_TERMINATOR: [u8; 8] = [8, 0, 0, 0, 0, 0, 0, 0];

fn response_error(code: u16) -> SessionError {
    SessionError::Response {
        code,
        params: Vec::new(),
    }
}

fn push_property_record(out: &mut Vec<u8>, code: DevicePropCode, value: &[u8]) {
    let mut payload = u32::from(code.0).to_le_bytes().to_vec();
    payload.extend_from_slice(value);
    push_event_record(out, event::PROP_VALUE_CHANGED, &payload);
}

fn push_event_record(out: &mut Vec<u8>, event_code: u32, payload: &[u8]) {
    let size = u32::try_from(8 + payload.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&event_code.to_le_bytes());
    out.extend_from_slice(payload);
}

/// Encodes one `GetViewFinderData` segment: little-endian length (including the 8-byte header),
/// type, then `payload`.
#[must_use]
pub fn encode_segment(kind: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(8 + payload.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(payload);
    out
}
