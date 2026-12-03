//! Deterministic in-memory simulated Canon EOS [`PtpSession`] for testing without hardware.
//!
//! [`SimCanonSession`] models Canon EOS remote-mode and event-mode activation, EVF setup and
//! teardown (`0xD1B3` / `0xD1B0`), warm-up `0xA102`/`0x2019` viewfinder retries, `GetEventData`
//! (`0x9116`) record-stream draining, two-stage shutter release (`0x9128`/`0x9129`), `ObjectAdded`
//! (`0xC181` / `0xC1A7`) emission, `GetObject` still downloads, and injectable failures (Movie-mode
//! refusal, failed shutter release, EVF teardown failure, close failure, and session disconnect).
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS sections)

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::codes::{event, evf_output, op, prop, release, response};
use crate::ptp::session::{Event, Outcome, PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, Reader, ResponseCode};

/// Default Canon EOS operations advertised by [`SimCanonConfig::default`].
const DEFAULT_OPERATIONS: [u16; 11] = [
    0x1001,
    0x1002,
    0x1003,
    op::GET_OBJECT_INFO,
    op::GET_OBJECT,
    op::GET_PARTIAL_OBJECT_EX,
    op::SET_DEVICE_PROP_VALUE_EX,
    op::SET_REMOTE_MODE,
    op::SET_EVENT_MODE,
    op::GET_EVENT_DATA,
    op::GET_VIEWFINDER_DATA,
];

/// Configuration for [`SimCanonSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimCanonConfig {
    /// `DeviceInfo` dataset returned by `GetDeviceInfo`.
    pub device_info: DeviceInfo,
    /// Optional raw override (corrupt bytes or session error) returned by `GetDeviceInfo`.
    pub device_info_override: Option<Result<Vec<u8>, SessionError>>,
    /// Raw live-view JPEG returned by `GetViewFinderData` once warm-up finishes.
    pub live_view_jpeg: Vec<u8>,
    /// Raw full-resolution still bytes returned by `GetObject`.
    pub still_jpeg: Vec<u8>,
    /// PTP object format code emitted in `ObjectAdded` (`0x3801` for EXIF/JPEG).
    pub still_format: u16,
    /// When `true`, emits `ObjectAddedEx64` (`0xC1A7`) instead of `ObjectAddedEx` (`0xC181`).
    pub still_event_64: bool,
    /// Sequence of PTP response codes returned by `GetViewFinderData` before frames succeed
    /// (for example `[0xA102, 0x2019]` to model EVF warm-up).
    pub warm_up_codes: Vec<u16>,
    /// Number of empty `GetEventData` polls after full-press before `ObjectAdded` is emitted.
    pub capture_delay_polls: u32,
    /// Optional battery level queued as a `PropValueChanged` event when event mode turns on.
    pub battery_level: Option<u32>,
    /// Failure injected on `open`.
    pub open_failure: Option<SessionError>,
    /// Failure injected on a specific PTP operation code.
    pub fail_operation: Option<(u16, SessionError)>,
    /// Failure injected on `SetDevicePropValueEx` for `(prop_code, value)`.
    pub fail_prop: Option<(DevicePropCode, u32, SessionError)>,
    /// Failure injected on `RemoteReleaseOn` for a specific shutter stage (`HALF_PRESS` or
    /// `FULL_PRESS`).
    pub release_on_failure: Option<(u32, SessionError)>,
    /// Failure injected on `RemoteReleaseOff`.
    pub release_off_failure: Option<SessionError>,
    /// Failure injected on `close`.
    pub close_failure: Option<SessionError>,
}

impl Default for SimCanonConfig {
    fn default() -> Self {
        let mut ops: Vec<OperationCode> =
            DEFAULT_OPERATIONS.into_iter().map(OperationCode).collect();
        ops.push(OperationCode(op::REMOTE_RELEASE_ON));
        ops.push(OperationCode(op::REMOTE_RELEASE_OFF));
        let device_info = DeviceInfo {
            standard_version: 100,
            vendor_extension_id: 0x0000_000B,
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
            capture_formats: vec![0x3801],
            image_formats: vec![0x3801],
            manufacturer: String::from("Canon Inc."),
            model: String::from("EOS Simulated"),
            device_version: String::from("1.0.0"),
            serial_number: String::from("000000000001"),
        };
        Self {
            device_info,
            device_info_override: None,
            live_view_jpeg: vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02, 0xFF, 0xD9],
            still_jpeg: vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x04, 0xAA, 0xBB, 0xFF, 0xD9],
            still_format: 0x3801,
            still_event_64: false,
            warm_up_codes: Vec::new(),
            capture_delay_polls: 0,
            battery_level: Some(100),
            open_failure: None,
            fail_operation: None,
            fail_prop: None,
            release_on_failure: None,
            release_off_failure: None,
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

/// Deterministic in-memory simulated Canon EOS [`PtpSession`].
#[derive(Debug)]
pub struct SimCanonSession {
    config: SimCanonConfig,
    warm_up: VecDeque<u16>,
    open: bool,
    remote_mode: u32,
    event_mode: u32,
    evf_mode: u32,
    evf_output: u32,
    half_pressed: bool,
    full_pressed: bool,
    close_count: u32,
    next_handle: u32,
    pending_capture: Option<(u32, u32)>,
    pending_events: Vec<u8>,
    objects: Vec<(u32, Vec<u8>)>,
    commands: Vec<RecordedCommand>,
    clock: fn() -> Instant,
}

impl SimCanonSession {
    /// Creates a new closed Canon EOS simulator with `config`.
    #[must_use]
    pub fn new(config: SimCanonConfig) -> Self {
        let warm_up = VecDeque::from(config.warm_up_codes.clone());
        Self {
            config,
            warm_up,
            open: false,
            remote_mode: 0,
            event_mode: 0,
            evf_mode: 0,
            evf_output: evf_output::OFF,
            half_pressed: false,
            full_pressed: false,
            close_count: 0,
            next_handle: 0x0001_0001,
            pending_capture: None,
            pending_events: Vec::new(),
            objects: Vec::new(),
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

    /// Appends raw bytes to the next `GetEventData` (`0x9116`) payload.
    pub fn push_raw_events(&mut self, bytes: &[u8]) {
        self.pending_events.extend_from_slice(bytes);
    }

    /// Appends a `PropValueChanged` (`0xC189`) record to the next `GetEventData` payload.
    pub fn push_property_changed(&mut self, code: DevicePropCode, value: u32) {
        let [c0, c1, c2, c3] = u32::from(code.0).to_le_bytes();
        let [v0, v1, v2, v3] = value.to_le_bytes();
        let payload = [c0, c1, c2, c3, v0, v1, v2, v3];
        push_event_record(
            &mut self.pending_events,
            event::PROP_VALUE_CHANGED,
            &payload,
        );
    }

    /// Appends an `ObjectAddedEx` (`0xC181`) or `ObjectAddedEx64` (`0xC1A7`) record to the next
    /// `GetEventData` payload.
    pub fn push_object_added(&mut self, handle: u32, format: u16, ex64: bool) {
        let code = if ex64 {
            event::OBJECT_ADDED_EX64
        } else {
            event::OBJECT_ADDED_EX
        };
        let [h0, h1, h2, h3] = handle.to_le_bytes();
        let [f0, f1] = format.to_le_bytes();
        let payload = [h0, h1, h2, h3, 0x01, 0x00, 0x01, 0x00, f0, f1, 0x00, 0x00];
        push_event_record(&mut self.pending_events, code, &payload);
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

    /// Current EVF mode (`0xD1B3`).
    #[must_use]
    pub const fn evf_mode(&self) -> u32 {
        self.evf_mode
    }

    /// Current EVF output device (`0xD1B0`).
    #[must_use]
    pub const fn evf_output(&self) -> u32 {
        self.evf_output
    }

    /// Whether half-press is currently held.
    #[must_use]
    pub const fn half_pressed(&self) -> bool {
        self.half_pressed
    }

    /// Whether full-press is currently held.
    #[must_use]
    pub const fn full_pressed(&self) -> bool {
        self.full_pressed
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
            Ok(Outcome::default())
        } else {
            Err(response_error(
                ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            ))
        }
    }

    fn handle_get_event_data(&mut self) -> Outcome {
        if let Some((handle, remaining)) = self.pending_capture {
            if remaining == 0 {
                self.pending_capture = None;
                self.push_object_added(
                    handle,
                    self.config.still_format,
                    self.config.still_event_64,
                );
            } else {
                self.pending_capture = Some((handle, remaining - 1));
            }
        }
        let mut data = std::mem::take(&mut self.pending_events);
        data.extend_from_slice(&[0; 8]);
        Outcome {
            data,
            params: Vec::new(),
        }
    }

    fn handle_viewfinder(&mut self) -> Result<Outcome, SessionError> {
        if let Some(code) = self.warm_up.pop_front() {
            return Err(response_error(code));
        }
        if self.evf_output != evf_output::PC {
            return Err(response_error(response::EVF_NOT_READY));
        }
        Ok(Outcome {
            data: self.config.live_view_jpeg.clone(),
            params: Vec::new(),
        })
    }

    fn handle_release_on(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        let stage = params.first().copied();
        if let Some((fail_stage, err)) = &self.config.release_on_failure
            && stage == Some(*fail_stage)
        {
            if matches!(err, SessionError::Transport(_)) {
                self.open = false;
            }
            return Err(err.clone());
        }
        match stage {
            Some(release::HALF_PRESS) => {
                self.half_pressed = true;
                Ok(Outcome::default())
            }
            Some(release::FULL_PRESS) => {
                self.full_pressed = true;
                let handle = self.next_handle;
                self.next_handle = self.next_handle.wrapping_add(1);
                self.objects.push((handle, self.config.still_jpeg.clone()));
                self.pending_capture = Some((handle, self.config.capture_delay_polls));
                Ok(Outcome::default())
            }
            _ => Err(response_error(ResponseCode::INVALID_PARAMETER.code())),
        }
    }

    fn handle_release_off(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        if let Some(err) = self.config.release_off_failure.clone() {
            return Err(err);
        }
        match params.first().copied() {
            Some(release::FULL_PRESS) => {
                self.full_pressed = false;
                Ok(Outcome::default())
            }
            Some(release::HALF_PRESS) => {
                self.half_pressed = false;
                Ok(Outcome::default())
            }
            _ => Err(response_error(ResponseCode::INVALID_PARAMETER.code())),
        }
    }

    fn handle_get_object(&self, params: &[u32]) -> Result<Outcome, SessionError> {
        let Some(handle) = params.first().copied() else {
            return Err(response_error(ResponseCode::INVALID_PARAMETER.code()));
        };
        let Some((_, data)) = self.objects.iter().find(|(id, _)| *id == handle) else {
            return Err(response_error(ResponseCode::INVALID_OBJECT_HANDLE.code()));
        };
        Ok(Outcome {
            data: data.clone(),
            params: Vec::new(),
        })
    }

    fn dispatch(
        &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        if !self.open {
            return Err(SessionError::NotOpen);
        }
        self.commands.push(RecordedCommand {
            operation,
            params: params.to_vec(),
        });
        if let Some((fail_op, err)) = &self.config.fail_operation
            && *fail_op == operation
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
                if self.event_mode != 0
                    && let Some(level) = self.config.battery_level
                {
                    self.push_property_changed(prop::BATTERY_LEVEL, level);
                }
                Ok(Outcome::default())
            }
            op::SET_DEVICE_PROP_VALUE_EX => self.handle_set_prop_ex(data_out),
            op::GET_EVENT_DATA => Ok(self.handle_get_event_data()),
            op::GET_VIEWFINDER_DATA => self.handle_viewfinder(),
            op::REMOTE_RELEASE_ON => self.handle_release_on(params),
            op::REMOTE_RELEASE_OFF => self.handle_release_off(params),
            op::GET_OBJECT => self.handle_get_object(params),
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
        std::future::ready(self.dispatch(operation, params, data_out))
    }

    fn transaction_within(
        &mut self, _limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        std::future::ready(self.dispatch(operation, params, data_out))
    }

    fn get_device_info(&mut self) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send {
        if !self.open {
            return std::future::ready(Err(SessionError::NotOpen));
        }
        if let Some(override_result) = self.config.device_info_override.clone() {
            return std::future::ready(override_result);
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

fn response_error(code: u16) -> SessionError {
    SessionError::Response {
        code,
        params: Vec::new(),
    }
}

fn push_event_record(out: &mut Vec<u8>, event_code: u32, payload: &[u8]) {
    let size = u32::try_from(8 + payload.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&event_code.to_le_bytes());
    out.extend_from_slice(payload);
}
