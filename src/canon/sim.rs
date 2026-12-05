//! Deterministic in-memory simulated Canon EOS [`PtpSession`] for testing without hardware.
//!
//! [`SimCanonSession`] models Canon EOS remote-mode and event-mode activation, EVF setup and
//! teardown (`0xD1B3` / `0xD1B0`), warm-up `0xA102`/`0x2019` viewfinder retries, `GetEventData`
//! (`0x9116`) record-stream draining, and injectable failures (EVF teardown failure, close
//! failure, and session disconnect).
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS sections)

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::codes::{event, evf_output, op, prop, response};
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
    /// Optional battery level queued as a `PropValueChanged` event when event mode turns on.
    pub battery_level: Option<u32>,
    /// Failure injected on `open`.
    pub open_failure: Option<SessionError>,
    /// Failure injected on a specific PTP operation code.
    pub fail_operation: Option<(u16, SessionError)>,
    /// Failure injected on `SetDevicePropValueEx` for `(prop_code, value)`.
    pub fail_prop: Option<(DevicePropCode, u32, SessionError)>,
    /// Failure injected on `close`.
    pub close_failure: Option<SessionError>,
}

impl Default for SimCanonConfig {
    fn default() -> Self {
        let ops: Vec<OperationCode> = DEFAULT_OPERATIONS.into_iter().map(OperationCode).collect();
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
            live_view_raw: None,
            warm_up_codes: Vec::new(),
            battery_level: Some(100),
            open_failure: None,
            fail_operation: None,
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
    close_count: u32,
    pending_events: Vec<u8>,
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
            close_count: 0,
            pending_events: Vec::new(),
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
            if matches!(err, SessionError::Transport(_)) {
                self.open = false;
            }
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
