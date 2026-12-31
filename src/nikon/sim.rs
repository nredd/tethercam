//! Deterministic in-memory simulated Nikon [`PtpSession`] for testing without hardware.
//!
//! [`SimNikonSession`] models Nikon `ChangeCameraMode` (`0x90C2`), `LiveViewProhibit`
//! (`0xD1A4`), `StartLiveView` (`0x9201`), `EndLiveView` (`0x9202`), `DeviceReady` (`0x90C8`),
//! `GetLiveViewImg` (`0x9203`) with a Nikon metadata header, `GetEvent` (`0x90C7`) count-prefixed
//! 6-byte records, `InitiateCaptureRecInSdram` (`0x90C0`), `GetObject` (`0x1009`),
//! `DelImageSDRAM` (`0x90C3`), and injectable failures (open, close, operation, parameter,
//! nth-call, and session-losing transport errors).
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Nikon sections)

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::codes::{PTP_VENDOR_NIKON, SDRAM_OBJECT_HANDLE, event, op, prop, response};
use crate::ptp::codes::FORMAT_EXIF_JPEG;
use crate::ptp::session::{Event, Outcome, PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, ObjectInfo, OperationCode, ResponseCode};

/// Default Nikon operations advertised by [`SimNikonConfig::default`].
const DEFAULT_OPERATIONS: [u16; 13] = [
    OperationCode::GET_DEVICE_INFO.code(),
    OperationCode::OPEN_SESSION.code(),
    OperationCode::CLOSE_SESSION.code(),
    op::GET_OBJECT_INFO,
    op::GET_OBJECT,
    op::DELETE_OBJECT,
    op::GET_DEVICE_PROP_VALUE,
    op::INITIATE_CAPTURE_REC_IN_SDRAM,
    op::CHANGE_CAMERA_MODE,
    op::DELETE_IMAGE_SDRAM,
    op::GET_EVENT,
    op::DEVICE_READY,
    op::START_LIVE_VIEW,
];

/// Additional live-view operations included in [`SimNikonConfig::default`].
const DEFAULT_LIVE_VIEW_OPS: [u16; 2] = [op::END_LIVE_VIEW, op::GET_LIVE_VIEW_IMG];

/// Configuration for [`SimNikonSession`].
#[derive(Clone, PartialEq, Eq)]
pub struct SimNikonConfig {
    /// `DeviceInfo` dataset returned by `GetDeviceInfo`.
    pub device_info: DeviceInfo,
    /// Optional raw override (corrupt bytes or session error) returned by `GetDeviceInfo`.
    pub device_info_override: Option<Result<Vec<u8>, SessionError>>,
    /// Synthetic Nikon live-view header byte length prepended before [`SimNikonConfig::live_view_jpeg`].
    pub live_view_header_len: usize,
    /// JPEG preview carried after the live-view header once warm-up finishes.
    pub live_view_jpeg: Vec<u8>,
    /// When set, returned verbatim as the `GetLiveViewImg` payload instead of
    /// `header + live_view_jpeg`.
    pub live_view_raw: Option<Vec<u8>>,
    /// Still bytes returned by `GetObject` for captured SDRAM handles.
    pub still_bytes: Vec<u8>,
    /// Optional `object_format` returned by `GetObjectInfo` (`0x1008`); when `None`, reports
    /// `0x3801` for `FF D8`-prefixed stills and `0` otherwise.
    pub object_format: Option<u16>,
    /// Optional raw payload override returned by `GetObjectInfo` (`0x1008`).
    pub raw_object_info: Option<Vec<u8>>,
    /// Sequence of PTP response codes returned by `GetLiveViewImg` before frames succeed.
    pub warm_up_codes: Vec<u16>,
    /// Sequence of PTP response codes returned by `StartLiveView` before succeeding.
    pub start_live_view_codes: Vec<u16>,
    /// Sequence of PTP response codes returned by `DeviceReady` before succeeding.
    pub device_ready_codes: Vec<u16>,
    /// Sequence of PTP response codes returned by `InitiateCaptureRecInSdram` before succeeding.
    pub capture_init_codes: Vec<u16>,
    /// Number of `GetEvent` calls returning empty before `ObjectAddedInSDRAM` arrives after
    /// `InitiateCaptureRecInSdram`.
    pub capture_event_delay: u32,
    /// SDRAM handle queued by `InitiateCaptureRecInSdram` (defaults to [`SDRAM_OBJECT_HANDLE`]).
    pub capture_handle: u32,
    /// Event code emitted when SDRAM capture finishes (`ObjectAddedInSDRAM` `0xC101` by default).
    pub capture_event_code: u16,
    /// Battery percentage (`0x5001`) reported by `GetDevicePropValue`, or `None` if unsupported.
    pub battery_level: Option<u8>,
    /// `LiveViewProhibitCondition` (`0xD1A4`) bitmask reported by `GetDevicePropValue`.
    pub live_view_prohibit: u32,
    /// Failure injected on `open`.
    pub open_failure: Option<SessionError>,
    /// Failure injected on a specific PTP operation code.
    pub fail_operation: Option<(u16, SessionError)>,
    /// Failure injected on a PTP operation only when its first parameter equals the value.
    pub fail_param: Option<(u16, u32, SessionError)>,
    /// Failure injected on the `n`th (1-based) call of a PTP operation.
    pub fail_nth: Option<(u16, usize, SessionError)>,
    /// Failure injected on `close`.
    pub close_failure: Option<SessionError>,
}

impl fmt::Debug for SimNikonConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimNikonConfig")
            .field("jpeg_bytes", &self.live_view_jpeg.len())
            .field("still_bytes", &self.still_bytes.len())
            .finish_non_exhaustive()
    }
}

impl Default for SimNikonConfig {
    fn default() -> Self {
        let ops: Vec<OperationCode> = DEFAULT_OPERATIONS
            .into_iter()
            .chain(DEFAULT_LIVE_VIEW_OPS)
            .map(OperationCode)
            .collect();
        let device_info = DeviceInfo {
            standard_version: 100,
            vendor_extension_id: PTP_VENDOR_NIKON,
            vendor_extension_version: 100,
            vendor_extension_desc: String::from("Nikon PTP"),
            functional_mode: 0,
            operations_supported: ops,
            events_supported: Vec::new(),
            device_properties_supported: vec![prop::BATTERY_LEVEL, prop::LIVE_VIEW_PROHIBIT],
            capture_formats: vec![FORMAT_EXIF_JPEG],
            image_formats: vec![FORMAT_EXIF_JPEG],
            manufacturer: String::from("Nikon Corporation"),
            model: String::from("Z Simulated"),
            device_version: String::from("1.0.0"),
            serial_number: String::from("000000000001"),
        };
        let sample_jpeg = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x01, 0x02, 0xFF, 0xD9];
        Self {
            device_info,
            device_info_override: None,
            live_view_header_len: 384,
            live_view_jpeg: sample_jpeg.clone(),
            live_view_raw: None,
            still_bytes: sample_jpeg,
            object_format: None,
            raw_object_info: None,
            warm_up_codes: Vec::new(),
            start_live_view_codes: Vec::new(),
            device_ready_codes: Vec::new(),
            capture_init_codes: Vec::new(),
            capture_event_delay: 0,
            capture_handle: SDRAM_OBJECT_HANDLE,
            capture_event_code: event::OBJECT_ADDED_IN_SDRAM,
            battery_level: Some(100),
            live_view_prohibit: 0,
            open_failure: None,
            fail_operation: None,
            fail_param: None,
            fail_nth: None,
            close_failure: None,
        }
    }
}

/// Recorded PTP command observed by [`SimNikonSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCommand {
    /// PTP operation code.
    pub operation: u16,
    /// Command parameters.
    pub params: Vec<u32>,
}

/// Deterministic in-memory simulated Nikon [`PtpSession`].
pub struct SimNikonSession {
    config: SimNikonConfig,
    warm_up: VecDeque<u16>,
    start_live_view: VecDeque<u16>,
    device_ready: VecDeque<u16>,
    capture_init: VecDeque<u16>,
    open: bool,
    camera_mode: u32,
    live_view_active: bool,
    close_count: u32,
    pending_events: Vec<(u16, u32)>,
    raw_event_override: Option<Vec<u8>>,
    raw_prop_override: Option<(DevicePropCode, Vec<u8>)>,
    capture_delay_left: Option<u32>,
    sdram_handles: Vec<u32>,
    commands: Vec<RecordedCommand>,
    clock: fn() -> Instant,
}

impl fmt::Debug for SimNikonSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimNikonSession")
            .field("open", &self.open)
            .field("camera_mode", &self.camera_mode)
            .field("live_view_active", &self.live_view_active)
            .field("pending_events", &self.pending_events.len())
            .finish_non_exhaustive()
    }
}

impl SimNikonSession {
    /// Creates a new closed Nikon simulator with `config`.
    #[must_use]
    pub fn new(config: SimNikonConfig) -> Self {
        let warm_up = VecDeque::from(config.warm_up_codes.clone());
        let start_live_view = VecDeque::from(config.start_live_view_codes.clone());
        let device_ready = VecDeque::from(config.device_ready_codes.clone());
        let capture_init = VecDeque::from(config.capture_init_codes.clone());
        Self {
            config,
            warm_up,
            start_live_view,
            device_ready,
            capture_init,
            open: false,
            camera_mode: 0,
            live_view_active: false,
            close_count: 0,
            pending_events: Vec::new(),
            raw_event_override: None,
            raw_prop_override: None,
            capture_delay_left: None,
            sdram_handles: Vec::new(),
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

    /// Appends a `(code, param)` event record to the next `GetEvent` (`0x90C7`) response.
    pub fn push_event(&mut self, code: u16, param: u32) {
        self.pending_events.push((code, param));
    }

    /// Replaces the next `GetEvent` (`0x90C7`) response with raw unframed bytes.
    pub fn push_raw_events(&mut self, bytes: &[u8]) {
        self.raw_event_override = Some(bytes.to_vec());
    }

    /// Replaces the next `GetDevicePropValue` response for `prop` with raw bytes.
    pub fn push_raw_prop(&mut self, prop: DevicePropCode, bytes: &[u8]) {
        self.raw_prop_override = Some((prop, bytes.to_vec()));
    }

    /// Replaces the injected operation-wide failure after construction.
    #[cfg(test)]
    pub(crate) fn set_fail_operation(&mut self, failure: Option<(u16, SessionError)>) {
        self.config.fail_operation = failure;
    }

    /// Current `ChangeCameraMode` (`0x90C2`) state (`0` local, `1` host).
    #[must_use]
    pub const fn camera_mode(&self) -> u32 {
        self.camera_mode
    }

    /// Whether `StartLiveView` (`0x9201`) is currently active.
    #[must_use]
    pub const fn live_view_active(&self) -> bool {
        self.live_view_active
    }

    /// Object handles currently retained in camera SDRAM.
    #[must_use]
    pub fn sdram_handles(&self) -> &[u32] {
        &self.sdram_handles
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

    fn handle_get_prop(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        let code = params.first().copied().unwrap_or(0);
        if let Some((prop_code, raw)) = &self.raw_prop_override
            && code == u32::from(prop_code.0)
        {
            let data = raw.clone();
            self.raw_prop_override = None;
            return Ok(Outcome {
                data,
                params: Vec::new(),
            });
        }
        if code == u32::from(prop::LIVE_VIEW_PROHIBIT.0) {
            return Ok(Outcome {
                data: self.config.live_view_prohibit.to_le_bytes().to_vec(),
                params: Vec::new(),
            });
        }
        if code == u32::from(prop::BATTERY_LEVEL.0)
            && let Some(level) = self.config.battery_level
        {
            return Ok(Outcome {
                data: vec![level],
                params: Vec::new(),
            });
        }
        Err(response_error(
            ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
        ))
    }

    fn handle_get_event(&mut self) -> Outcome {
        if let Some(raw) = self.raw_event_override.take() {
            return Outcome {
                data: raw,
                params: Vec::new(),
            };
        }
        if let Some(delay) = self.capture_delay_left {
            if delay == 0 {
                self.capture_delay_left = None;
                self.pending_events
                    .push((self.config.capture_event_code, self.config.capture_handle));
            } else {
                self.capture_delay_left = Some(delay - 1);
            }
        }
        let count = u16::try_from(self.pending_events.len()).unwrap_or(u16::MAX);
        let mut data = count.to_le_bytes().to_vec();
        for (code, param) in self.pending_events.drain(..) {
            data.extend_from_slice(&code.to_le_bytes());
            data.extend_from_slice(&param.to_le_bytes());
        }
        Outcome {
            data,
            params: Vec::new(),
        }
    }

    fn handle_live_view(&mut self, max_bytes: usize) -> Result<Outcome, SessionError> {
        if let Some(code) = self.warm_up.pop_front() {
            return Err(response_error(code));
        }
        if !self.live_view_active {
            return Err(response_error(response::NOT_LIVE_VIEW));
        }
        let announced = self.config.live_view_raw.as_ref().map_or(
            self.config
                .live_view_header_len
                .saturating_add(self.config.live_view_jpeg.len()),
            Vec::len,
        );
        if announced > max_bytes {
            return Err(SessionError::DataTooLarge {
                announced,
                limit: max_bytes,
            });
        }
        let data = if let Some(raw) = &self.config.live_view_raw {
            raw.clone()
        } else {
            let mut buf = vec![0x33; self.config.live_view_header_len];
            buf.extend_from_slice(&self.config.live_view_jpeg);
            buf
        };
        Ok(Outcome {
            data,
            params: Vec::new(),
        })
    }

    fn handle_get_object_info(
        &self, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        let handle = params.first().copied().unwrap_or(0);
        if !self.sdram_handles.contains(&handle) {
            return Err(response_error(ResponseCode::INVALID_OBJECT_HANDLE.code()));
        }
        let data = if let Some(raw) = &self.config.raw_object_info {
            raw.clone()
        } else {
            let object_format = self.config.object_format.unwrap_or_else(|| {
                if self.config.still_bytes.starts_with(&[0xff, 0xd8]) {
                    FORMAT_EXIF_JPEG
                } else {
                    0
                }
            });
            let info = ObjectInfo {
                object_format,
                object_compressed_size: u32::try_from(self.config.still_bytes.len())
                    .unwrap_or(u32::MAX),
                ..ObjectInfo::default()
            };
            info.to_bytes().unwrap_or_default()
        };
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

    fn handle_get_object(&self, params: &[u32], max_bytes: usize) -> Result<Outcome, SessionError> {
        let handle = params.first().copied().unwrap_or(0);
        if !self.sdram_handles.contains(&handle) {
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

    fn handle_delete_sdram(&mut self, params: &[u32]) -> Result<Outcome, SessionError> {
        let handle = params.first().copied().unwrap_or(0);
        let Some(pos) = self.sdram_handles.iter().position(|&h| h == handle) else {
            return Err(response_error(ResponseCode::INVALID_OBJECT_HANDLE.code()));
        };
        self.sdram_handles.remove(pos);
        Ok(Outcome::default())
    }

    fn dispatch(
        &mut self, operation: u16, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        if !self.open {
            return Err(SessionError::NotOpen);
        }
        self.commands.push(RecordedCommand {
            operation,
            params: params.to_vec(),
        });
        let result = self.operation_result(operation, params, max_bytes);
        self.record_session_loss(result)
    }

    /// All injected transport failures model loss of the current session.
    fn record_session_loss<T>(
        &mut self, result: Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        if matches!(result, Err(SessionError::Transport(_))) {
            self.open = false;
        }
        result
    }

    fn operation_result(
        &mut self, operation: u16, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        if let Some((fail_op, err)) = &self.config.fail_operation
            && *fail_op == operation
        {
            return Err(err.clone());
        }
        if let Some((fail_op, fail_val, err)) = &self.config.fail_param
            && *fail_op == operation
            && params.first() == Some(fail_val)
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
            op::CHANGE_CAMERA_MODE => {
                self.camera_mode = params.first().copied().unwrap_or(0);
                Ok(Outcome::default())
            }
            op::GET_DEVICE_PROP_VALUE => self.handle_get_prop(params),
            op::START_LIVE_VIEW => {
                if let Some(code) = self.start_live_view.pop_front() {
                    return Err(response_error(code));
                }
                self.live_view_active = true;
                Ok(Outcome::default())
            }
            op::END_LIVE_VIEW => {
                self.live_view_active = false;
                Ok(Outcome::default())
            }
            op::DEVICE_READY => {
                if let Some(code) = self.device_ready.pop_front() {
                    return Err(response_error(code));
                }
                Ok(Outcome::default())
            }
            op::GET_EVENT => Ok(self.handle_get_event()),
            op::GET_LIVE_VIEW_IMG => self.handle_live_view(max_bytes),
            op::INITIATE_CAPTURE_REC_IN_SDRAM => {
                if let Some(code) = self.capture_init.pop_front() {
                    return Err(response_error(code));
                }
                self.sdram_handles.push(self.config.capture_handle);
                self.capture_delay_left = Some(self.config.capture_event_delay);
                Ok(Outcome::default())
            }
            op::GET_OBJECT_INFO => self.handle_get_object_info(params, max_bytes),
            op::GET_OBJECT => self.handle_get_object(params, max_bytes),
            op::DELETE_IMAGE_SDRAM | op::DELETE_OBJECT => self.handle_delete_sdram(params),
            _ => Err(response_error(ResponseCode::OPERATION_NOT_SUPPORTED.code())),
        }
    }
}

impl PtpSession for SimNikonSession {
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
        &mut self, operation: u16, params: &[u32], _data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        std::future::ready(self.dispatch(operation, params, usize::MAX))
    }

    fn receive_bounded(
        &mut self, operation: u16, params: &[u32], max_bytes: usize,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        let supported = matches!(
            operation,
            op::GET_LIVE_VIEW_IMG | op::GET_OBJECT | op::GET_OBJECT_INFO
        );
        std::future::ready(if supported {
            self.dispatch(operation, params, max_bytes)
        } else {
            Err(SessionError::BoundedReceiveUnsupported)
        })
    }

    fn transaction_within(
        &mut self, _limit: Duration, operation: u16, params: &[u32], _data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<Outcome, SessionError>> + Send {
        std::future::ready(self.dispatch(operation, params, usize::MAX))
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

fn response_error(code: u16) -> SessionError {
    SessionError::Response {
        code,
        params: Vec::new(),
    }
}
