//! In-memory V4L2 bus and Logitech Brio 4K (USB 2.0 & USB 3.0, RGB + IR) simulator.
//!
//! Models the real four-node Logitech Brio 4K (`046d:085e`) layout (`/dev/video0` RGB capture,
//! `/dev/video1` RGB `META_CAPTURE`, `/dev/video2` 340x340 `GREY` IR capture, `/dev/video3` IR
//! `META_CAPTURE`), tracks open descriptors and stream lifecycles, and supports fault injection
//! (`ENODEV` unplug/replug, `S_PARM` `ENOTTY`, `PermissionDenied`, `Busy`, corrupt/oversized
//! frames, and multi-camera ambiguity).
//!
//! References:
//! - [Linux V4L2 `uvcvideo` multi-node metadata layout](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-meta-uvc.html)

use std::collections::{HashMap, VecDeque};
use std::future::ready;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::V4l2Error;
use super::bus::{
    FormatDesc, FourCc, FrameInterval, FrameSizeDesc, NegotiatedFormat, Quantization,
    V4L2_CAP_META_CAPTURE, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE, V4l2Buffer, V4l2Bus,
    V4l2Device, V4l2DeviceInfo, V4l2Stream,
};
use super::controls::{V4l2ControlDesc, V4l2ControlKind, ctrl_id};
use super::xu::{
    BRIO_FOV_SELECTOR, LOGITECH_BRIO_VIDEO_PIPE_GUID, MS_CAMERA_CONTROL_XU_GUID,
    MSXU_FACE_AUTH_SELECTOR, UvcExtensionUnit, UvcXuRequest,
};
use crate::secret::Secret;

pub use super::xu::{BRIO_4K_PRODUCT_ID, LOGITECH_VENDOR_ID};

/// Minimal valid JPEG SOI + EOI payload emitted by simulated `MJPG` streams.
const SYNTHETIC_MJPEG_BYTES: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9];

/// Configuration for one simulated `/dev/videoN` node in [`SimV4l2Bus`].
#[derive(Debug, Clone)]
pub struct SimNodeConfig {
    /// Sanitized metadata returned by [`V4l2Bus::list_devices`].
    pub info: V4l2DeviceInfo,
    /// Pixel formats, sizes, and discrete frame intervals advertised by `query_formats`.
    pub formats: Vec<FormatDesc>,
    /// When `true`, `set_frame_interval` returns [`V4l2Error::Unsupported`] (`ENOTTY`).
    pub interval_unsupported: bool,
}

#[derive(Clone)]
struct MjpegFixture {
    bytes: Arc<[u8]>,
    dimensions: (u32, u32),
}

struct SimNodeState {
    config: SimNodeConfig,
    disconnected: bool,
    open_error: Option<V4l2Error>,
    open_error_skip: usize,
    format_error: Option<V4l2Error>,
    interval_error: Option<V4l2Error>,
    start_error: Option<V4l2Error>,
    stop_error: Option<V4l2Error>,
    query_control_error: Option<V4l2Error>,
    get_control_error: Option<V4l2Error>,
    set_control_error: Option<V4l2Error>,
    extension_units_error: Option<V4l2Error>,
    xu_error: Option<V4l2Error>,
    extension_units: Vec<UvcExtensionUnit>,
    xu_controls: HashMap<(u8, u8), SimXuControl>,
    xu_writes: Vec<(u8, u8, Vec<u8>)>,
    controls: HashMap<u32, (V4l2ControlDesc, i32)>,
    format_override: Option<NegotiatedFormat>,
    injected_frames: VecDeque<Result<V4l2Buffer, V4l2Error>>,
    injected_drains: VecDeque<Result<(), V4l2Error>>,
    fixture: Option<MjpegFixture>,
}

#[derive(Debug, Clone)]
struct SimXuControl {
    info: u8,
    cur: Vec<u8>,
    max: Vec<u8>,
    def: Vec<u8>,
}

impl SimXuControl {
    fn handle(&mut self, request: UvcXuRequest, data: &mut [u8]) -> Result<(), V4l2Error> {
        match request {
            UvcXuRequest::GetLen => {
                let len = u16::try_from(self.cur.len()).unwrap_or(u16::MAX);
                if data.len() != 2 {
                    return Err(V4l2Error::InvalidSelector("GET_LEN expects 2 bytes"));
                }
                data.copy_from_slice(&len.to_le_bytes());
                Ok(())
            }
            UvcXuRequest::GetInfo => {
                if data.len() != 1 {
                    return Err(V4l2Error::InvalidSelector("GET_INFO expects 1 byte"));
                }
                data.copy_from_slice(&[self.info]);
                Ok(())
            }
            UvcXuRequest::GetCur => copy_exact(&self.cur, data),
            UvcXuRequest::GetMax => copy_exact(&self.max, data),
            UvcXuRequest::GetDef => copy_exact(&self.def, data),
            UvcXuRequest::SetCur => {
                if (self.info & 0x02) == 0 {
                    return Err(V4l2Error::PermissionDenied);
                }
                if data.len() != self.cur.len() {
                    return Err(V4l2Error::InvalidSelector("SET_CUR length mismatch"));
                }
                self.cur.copy_from_slice(data);
                Ok(())
            }
            UvcXuRequest::GetMin | UvcXuRequest::GetRes => Err(V4l2Error::Unsupported),
        }
    }
}

fn copy_exact(src: &[u8], dst: &mut [u8]) -> Result<(), V4l2Error> {
    if src.len() != dst.len() {
        return Err(V4l2Error::InvalidSelector("XU response length mismatch"));
    }
    dst.copy_from_slice(src);
    Ok(())
}

impl SimNodeState {
    fn query_xu(
        &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
    ) -> Result<(), V4l2Error> {
        if self.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &self.xu_error {
            return Err(err.clone());
        }
        let Some(ctrl) = self.xu_controls.get_mut(&(unit, selector)) else {
            return Err(V4l2Error::Unsupported);
        };
        ctrl.handle(request, data)?;
        if request == UvcXuRequest::SetCur {
            self.xu_writes.push((unit, selector, data.to_vec()));
        }
        Ok(())
    }

    fn query_control(&self, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
        if self.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &self.query_control_error {
            return Err(err.clone());
        }
        Ok(self.controls.get(&id).map(|(desc, _)| *desc))
    }

    fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        if self.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &self.get_control_error {
            return Err(err.clone());
        }
        self.controls
            .get(&id)
            .map(|(_, val)| *val)
            .ok_or(V4l2Error::Unsupported)
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        if self.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &self.set_control_error {
            return Err(err.clone());
        }
        if id == ctrl_id::EXPOSURE_ABSOLUTE
            && self
                .controls
                .get(&ctrl_id::EXPOSURE_AUTO)
                .is_some_and(|(_, mode)| *mode != 1)
        {
            return Err(V4l2Error::PermissionDenied);
        }
        if id == ctrl_id::FOCUS_ABSOLUTE
            && self
                .controls
                .get(&ctrl_id::FOCUS_AUTO)
                .is_some_and(|(_, mode)| *mode != 0)
        {
            return Err(V4l2Error::PermissionDenied);
        }
        let Some((desc, current)) = self.controls.get_mut(&id) else {
            return Err(V4l2Error::Unsupported);
        };
        if desc.read_only {
            return Err(V4l2Error::PermissionDenied);
        }
        *current = desc.clamp_value(value);
        Ok(())
    }
}

impl std::fmt::Debug for SimNodeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimNodeState").finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct SimBusInner {
    order: Vec<PathBuf>,
    nodes: HashMap<PathBuf, Arc<Mutex<SimNodeState>>>,
    list_error: Option<V4l2Error>,
    open_handles: usize,
    active_streams: usize,
    stop_count: usize,
    drain_count: usize,
    frames_delivered: usize,
}

/// Cloneable handle to an in-memory simulated V4L2 bus.
///
/// Cloning shares the same underlying state so tests can inspect open handle counts and inject
/// hot-unplug (`ENODEV`) or replug events while a [`super::V4l2Camera`] owns another clone.
#[derive(Debug, Clone, Default)]
pub struct SimV4l2Bus {
    inner: Arc<Mutex<SimBusInner>>,
}

impl SimV4l2Bus {
    /// Create an empty simulated V4L2 bus with zero nodes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a simulated bus with one Logitech Brio 4K (`046d:085e`) attached over USB 2.0 on
    /// `/dev/video0..=3` (port `"1-2"`, synthetic serial `"BRIO-SYNTH-0001"`).
    ///
    /// Models the real USB 2.0 mode table where `YUYV 1280x720` is capped at `10 fps` and
    /// `YUYV 1920x1080` at `5 fps`, while `MJPG` sustains `30/60 fps`, plus the companion
    /// `META_CAPTURE` nodes (`/dev/video1`, `/dev/video3`) and `340x340@30 GREY` IR node
    /// (`/dev/video2`).
    #[must_use]
    pub fn brio_4k_usb2() -> Self {
        let bus = Self::new();
        bus.add_brio_4k_usb2(0, "1-2", "BRIO-SYNTH-0001");
        bus
    }

    /// Create a simulated bus with one Logitech Brio 4K (`046d:085e`) attached over USB 3.0 on
    /// `/dev/video0..=3` (port `"2-1"`, synthetic serial `"BRIO-SYNTH-0002"`).
    ///
    /// Models the USB 3.0 `SuperSpeed` mode table adding `NV12` up to `1920x1080@30` alongside
    /// `YUYV@30` and `MJPG` up to `3840x2160@30`, plus the companion `META_CAPTURE` nodes and
    /// `340x340@30` `GREY` IR node.
    #[must_use]
    pub fn brio_4k_usb3() -> Self {
        let bus = Self::new();
        bus.add_brio_4k_usb3(0, "2-1", "BRIO-SYNTH-0002");
        bus
    }

    fn lock(&self) -> MutexGuard<'_, SimBusInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_node_mut(&self, path: &Path, f: impl FnOnce(&mut SimNodeState)) {
        let node = self.lock().nodes.get(path).cloned();
        if let Some(node) = node {
            let mut guard = node.lock().unwrap_or_else(PoisonError::into_inner);
            f(&mut guard);
        }
    }

    /// Add one four-node Logitech Brio 4K USB 2.0 device starting at
    /// `/dev/video<base_video_index>`.
    pub fn add_brio_4k_usb2(&self, base_video_index: u32, usb_port: &str, serial: &str) {
        self.add_brio_nodes(base_video_index, usb_port, serial, false);
    }

    /// Add one four-node Logitech Brio 4K USB 3.0 device starting at
    /// `/dev/video<base_video_index>`.
    pub fn add_brio_4k_usb3(&self, base_video_index: u32, usb_port: &str, serial: &str) {
        self.add_brio_nodes(base_video_index, usb_port, serial, true);
    }

    fn add_brio_nodes(&self, base_video_index: u32, usb_port: &str, serial: &str, usb3: bool) {
        for node in build_brio_nodes(base_video_index, usb_port, serial, usb3) {
            let path = node.info.path.clone();
            let is_rgb = node.info.node_index == Some(0);
            let is_ir = node.info.node_index == Some(2);
            self.add_node(node);
            if is_rgb || is_ir {
                self.with_node_mut(&path, |state| {
                    state.extension_units = brio_extension_units();
                    state.xu_controls = brio_xu_controls();
                });
            }
            if is_rgb {
                self.set_controls(&path, brio_rgb_controls());
            }
        }
    }

    /// Set the JPEG for future device opens. Already-open devices retain their fixture.
    pub fn set_mjpeg_payload(&self, bytes: &Arc<[u8]>, dimensions: (u32, u32)) {
        let nodes: Vec<_> = self.lock().nodes.values().cloned().collect();
        for node in nodes {
            let mut state = node.lock().unwrap_or_else(PoisonError::into_inner);
            state.fixture = Some(MjpegFixture {
                bytes: Arc::clone(bytes),
                dimensions,
            });
        }
    }

    /// Add or replace a simulated `/dev/videoN` node on this bus.
    pub fn add_node(&self, config: SimNodeConfig) {
        let mut inner = self.lock();
        let path = config.info.path.clone();
        if !inner.nodes.contains_key(&path) {
            inner.order.push(path.clone());
        }
        inner.nodes.insert(
            path,
            Arc::new(Mutex::new(SimNodeState {
                config,
                disconnected: false,
                open_error: None,
                open_error_skip: 0,
                format_error: None,
                interval_error: None,
                start_error: None,
                stop_error: None,
                query_control_error: None,
                get_control_error: None,
                set_control_error: None,
                extension_units_error: None,
                xu_error: None,
                extension_units: Vec::new(),
                xu_controls: HashMap::new(),
                xu_writes: Vec::new(),
                controls: HashMap::new(),
                format_override: None,
                injected_frames: VecDeque::new(),
                injected_drains: VecDeque::new(),
                fixture: None,
            })),
        );
    }

    /// Append a duplicate path entry to enumeration order (testing deduplication in selection).
    pub fn duplicate_list_entry(&self, path: &Path) {
        self.lock().order.push(path.to_path_buf());
    }

    /// Inject an error to be returned by [`V4l2Bus::list_devices`].
    pub fn set_list_error(&self, err: Option<V4l2Error>) {
        self.lock().list_error = err;
    }

    /// Simulate hot-unplug (`ENODEV`) for every node on this bus.
    pub fn disconnect_all(&self) {
        let nodes: Vec<_> = self.lock().nodes.values().cloned().collect();
        for node in nodes {
            node.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .disconnected = true;
        }
    }

    /// Simulate hot-replug for every node on this bus.
    pub fn replug_all(&self) {
        let nodes: Vec<_> = self.lock().nodes.values().cloned().collect();
        for node in nodes {
            node.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .disconnected = false;
        }
    }

    /// Simulate hot-unplug (`ENODEV`) for one specific `/dev/videoN` node.
    pub fn disconnect_path(&self, path: &Path) {
        self.with_node_mut(path, |node| node.disconnected = true);
    }

    /// Simulate hot-replug for one specific `/dev/videoN` node.
    pub fn replug_path(&self, path: &Path) {
        self.with_node_mut(path, |node| node.disconnected = false);
    }

    /// Inject an open-time error (such as [`V4l2Error::PermissionDenied`] or [`V4l2Error::Busy`])
    /// for `path`.
    pub fn set_open_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| {
            node.open_error = err;
            node.open_error_skip = 0;
        });
    }

    /// Like [`Self::set_open_error`], but the first `successes` opens of `path` still succeed.
    ///
    /// Lets a test fail a later open of the same node after earlier opens succeed.
    pub fn set_open_error_after(&self, path: &Path, successes: usize, err: V4l2Error) {
        self.with_node_mut(path, |node| {
            node.open_error = Some(err);
            node.open_error_skip = successes;
        });
    }

    /// Inject an error from `set_format` on `path`.
    pub fn set_format_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.format_error = err);
    }

    /// Configure whether `set_frame_interval` returns [`V4l2Error::Unsupported`] (`ENOTTY`) on
    /// `path`.
    pub fn set_interval_unsupported(&self, path: &Path, unsupported: bool) {
        self.with_node_mut(path, |node| {
            node.config.interval_unsupported = unsupported;
        });
    }

    /// Inject a custom error from `set_frame_interval` on `path`.
    pub fn set_interval_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.interval_error = err);
    }

    /// Inject an error from `start_stream` on `path`.
    pub fn set_start_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.start_error = err);
    }

    /// Inject an error from `V4l2Stream::stop` on `path`.
    pub fn set_stop_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.stop_error = err);
    }

    /// Replace the V4L2 control descriptors and reset current values to their defaults on `path`.
    pub fn set_controls(&self, path: &Path, controls: impl IntoIterator<Item = V4l2ControlDesc>) {
        let map: HashMap<u32, (V4l2ControlDesc, i32)> = controls
            .into_iter()
            .map(|desc| (desc.id, (desc, desc.clamp_value(desc.default))))
            .collect();
        self.with_node_mut(path, |node| node.controls = map);
    }

    /// Read the current simulated value of V4L2 control `id` on `path`, if present.
    #[must_use]
    pub fn control_value(&self, path: &Path, id: u32) -> Option<i32> {
        let node = self.lock().nodes.get(path).cloned()?;
        let guard = node.lock().unwrap_or_else(PoisonError::into_inner);
        guard.controls.get(&id).map(|(_, val)| *val)
    }

    /// Inject an error from `V4l2Device::query_control` on `path`.
    pub fn set_query_control_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.query_control_error = err);
    }

    /// Inject an error from `get_control` (device or stream) on `path`.
    pub fn set_get_control_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.get_control_error = err);
    }

    /// Inject an error from `set_control` (device or stream) on `path`.
    pub fn set_set_control_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.set_control_error = err);
    }

    /// Replace the simulated UVC extension units advertised for `path`.
    pub fn set_extension_units(&self, path: &Path, units: Vec<UvcExtensionUnit>) {
        self.with_node_mut(path, |node| node.extension_units = units);
    }

    /// Inject an error from `V4l2Bus::extension_units` on `path`.
    pub fn set_extension_units_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.extension_units_error = err);
    }

    /// Configure one simulated UVC extension unit control `(unit, selector)` on `path`.
    pub fn set_xu_control(
        &self, path: &Path, unit: u8, selector: u8, info: u8, cur: Vec<u8>, max: Vec<u8>,
        def: Vec<u8>,
    ) {
        self.with_node_mut(path, |node| {
            node.xu_controls.insert(
                (unit, selector),
                SimXuControl {
                    info,
                    cur,
                    max,
                    def,
                },
            );
        });
    }

    /// Inject an error from `query_xu` on `path`.
    pub fn set_xu_error(&self, path: &Path, err: Option<V4l2Error>) {
        self.with_node_mut(path, |node| node.xu_error = err);
    }

    /// Return the current simulated XU payload bytes for `(unit, selector)` on `path`.
    #[must_use]
    pub fn xu_value(&self, path: &Path, unit: u8, selector: u8) -> Option<Vec<u8>> {
        let node = self.lock().nodes.get(path).cloned()?;
        let guard = node.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .xu_controls
            .get(&(unit, selector))
            .map(|c| c.cur.clone())
    }

    /// Return all `SET_CUR` payloads recorded on `path`.
    #[must_use]
    pub fn xu_writes(&self, path: &Path) -> Vec<(u8, u8, Vec<u8>)> {
        let Some(node) = self.lock().nodes.get(path).cloned() else {
            return Vec::new();
        };
        let guard = node.lock().unwrap_or_else(PoisonError::into_inner);
        guard.xu_writes.clone()
    }

    /// Override the [`NegotiatedFormat`] returned by `set_format` on `path` (for testing driver
    /// format adjustments or invalid driver responses).
    pub fn set_format_override(&self, path: &Path, negotiated: Option<NegotiatedFormat>) {
        self.with_node_mut(path, |node| node.format_override = negotiated);
    }

    /// Enqueue an explicit result for the next `next_frame` call on `path`.
    pub fn push_frame_result(&self, path: &Path, result: Result<V4l2Buffer, V4l2Error>) {
        self.with_node_mut(path, |node| node.injected_frames.push_back(result));
    }

    /// Enqueue an explicit result for the next `drain_one` call on `path`.
    pub fn push_drain_result(&self, path: &Path, result: Result<(), V4l2Error>) {
        self.with_node_mut(path, |node| node.injected_drains.push_back(result));
    }

    /// Current number of open device or stream handles on this bus (must reach `0` after cleanup).
    #[must_use]
    pub fn open_handles(&self) -> usize {
        self.lock().open_handles
    }

    /// Current number of active streaming handles on this bus.
    #[must_use]
    pub fn active_streams(&self) -> usize {
        self.lock().active_streams
    }

    /// Total number of explicit `V4l2Stream::stop` calls observed on this bus.
    #[must_use]
    pub fn stop_count(&self) -> usize {
        self.lock().stop_count
    }

    /// Total number of successful `drain_one` calls observed on this bus.
    #[must_use]
    pub fn drain_count(&self) -> usize {
        self.lock().drain_count
    }

    /// Total number of frames delivered by `next_frame` on this bus.
    #[must_use]
    pub fn frames_delivered(&self) -> usize {
        self.lock().frames_delivered
    }
}

impl V4l2Bus for SimV4l2Bus {
    type Device = SimV4l2Device;

    fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
        let inner = self.lock();
        if let Some(err) = &inner.list_error {
            return Err(err.clone());
        }
        let mut out = Vec::new();
        for node in inner.order.iter().filter_map(|path| inner.nodes.get(path)) {
            let state = node.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.disconnected {
                out.push(state.config.info.clone());
            }
        }
        Ok(out)
    }

    fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error> {
        let mut inner = self.lock();
        let Some(node) = inner.nodes.get(path).cloned() else {
            return Err(V4l2Error::NoDevice);
        };
        let fixture = {
            let mut state = node.lock().unwrap_or_else(PoisonError::into_inner);
            if state.disconnected {
                return Err(V4l2Error::Disconnected);
            }
            if let Some(err) = state.open_error.clone() {
                if state.open_error_skip == 0 {
                    return Err(err);
                }
                state.open_error_skip -= 1;
            }
            state.fixture.clone()
        };
        inner.open_handles += 1;
        Ok(SimV4l2Device {
            inner: Arc::clone(&self.inner),
            node,
            fixture,
            negotiated: None,
            transferred_to_stream: false,
        })
    }

    fn extension_units(&self, path: &Path) -> Result<Vec<UvcExtensionUnit>, V4l2Error> {
        let Some(node) = self.lock().nodes.get(path).cloned() else {
            return Err(V4l2Error::NoDevice);
        };
        let state = node.lock().unwrap_or_else(PoisonError::into_inner);
        if state.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &state.extension_units_error {
            return Err(err.clone());
        }
        Ok(state.extension_units.clone())
    }
}

/// An opened simulated V4L2 device handle.
pub struct SimV4l2Device {
    inner: Arc<Mutex<SimBusInner>>,
    node: Arc<Mutex<SimNodeState>>,
    fixture: Option<MjpegFixture>,
    negotiated: Option<NegotiatedFormat>,
    transferred_to_stream: bool,
}

impl Drop for SimV4l2Device {
    fn drop(&mut self) {
        if !self.transferred_to_stream {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.open_handles = inner.open_handles.saturating_sub(1);
        }
    }
}

impl V4l2Device for SimV4l2Device {
    type Stream = SimV4l2Stream;

    fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
        let state = self.node.lock().unwrap_or_else(PoisonError::into_inner);
        if state.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        let mut formats = state.config.formats.clone();
        if let Some(fixture) = &self.fixture {
            let (width, height) = fixture.dimensions;
            for format in &mut formats {
                if format.fourcc == FourCc::MJPG {
                    let intervals = format
                        .sizes
                        .iter()
                        .flat_map(|size| size.intervals.iter().copied())
                        .collect();
                    format.sizes = vec![FrameSizeDesc {
                        width,
                        height,
                        intervals,
                    }];
                }
            }
        }
        Ok(formats)
    }

    fn set_format(
        &mut self, fourcc: FourCc, width: u32, height: u32,
    ) -> Result<NegotiatedFormat, V4l2Error> {
        let state = self.node.lock().unwrap_or_else(PoisonError::into_inner);
        if state.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &state.format_error {
            return Err(err.clone());
        }
        if let Some(overridden) = &state.format_override {
            self.negotiated = Some(overridden.clone());
            return Ok(overridden.clone());
        }
        if !state.config.formats.iter().any(|f| f.fourcc == fourcc) {
            return Err(V4l2Error::UnsupportedFormat { fourcc });
        }
        let (bytes_per_line, size_image) = if fourcc.is_compressed() {
            let len = self
                .fixture
                .as_ref()
                .map_or(SYNTHETIC_MJPEG_BYTES.len(), |f| f.bytes.len());
            (0, u32::try_from(len).unwrap_or(0))
        } else {
            let bytes = fourcc.expected_raw_bytes(width, height).unwrap_or(0);
            let bpl = bytes.checked_div(height as usize).unwrap_or(0);
            (
                u32::try_from(bpl).unwrap_or(0),
                u32::try_from(bytes).unwrap_or(0),
            )
        };
        let (width, height) = if fourcc.is_compressed() {
            self.fixture
                .as_ref()
                .map_or((width, height), |f| f.dimensions)
        } else {
            (width, height)
        };
        let negotiated = NegotiatedFormat {
            fourcc,
            width,
            height,
            bytes_per_line,
            size_image,
            quantization: Quantization::Full,
            interval: None,
        };
        self.negotiated = Some(negotiated.clone());
        Ok(negotiated)
    }

    fn set_frame_interval(&mut self, interval: FrameInterval) -> Result<FrameInterval, V4l2Error> {
        let state = self.node.lock().unwrap_or_else(PoisonError::into_inner);
        if state.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        if let Some(err) = &state.interval_error {
            return Err(err.clone());
        }
        if state.config.interval_unsupported {
            return Err(V4l2Error::Unsupported);
        }
        Ok(interval)
    }

    fn start_stream(mut self, buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
        if buffer_count == 0 {
            return Err(V4l2Error::InvalidSelector("buffer_count must be positive"));
        }
        let negotiated = self.negotiated.clone().ok_or(V4l2Error::InvalidFrame(
            "format not negotiated before stream",
        ))?;
        {
            let state = self.node.lock().unwrap_or_else(PoisonError::into_inner);
            if state.disconnected {
                return Err(V4l2Error::Disconnected);
            }
            if let Some(err) = &state.start_error {
                return Err(err.clone());
            }
        }
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_streams += 1;
        self.transferred_to_stream = true;
        Ok(SimV4l2Stream {
            inner: Arc::clone(&self.inner),
            node: Arc::clone(&self.node),
            negotiated,
            fixture: self.fixture.take(),
            sequence: 0,
            stopped: false,
        })
    }

    fn query_control(&self, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .query_control(id)
    }

    fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_control(id)
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_control(id, value)
    }

    fn query_xu(
        &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
    ) -> Result<(), V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .query_xu(unit, selector, request, data)
    }
}

/// An active simulated V4L2 capture stream.
pub struct SimV4l2Stream {
    inner: Arc<Mutex<SimBusInner>>,
    node: Arc<Mutex<SimNodeState>>,
    negotiated: NegotiatedFormat,
    fixture: Option<MjpegFixture>,
    sequence: u32,
    stopped: bool,
}

impl SimV4l2Stream {
    fn synthesize_payload(&self, sequence: u32) -> Arc<[u8]> {
        if self.negotiated.fourcc.is_compressed() {
            return self.fixture.as_ref().map_or_else(
                || Arc::from(SYNTHETIC_MJPEG_BYTES),
                |f| Arc::clone(&f.bytes),
            );
        }
        let len = self
            .negotiated
            .fourcc
            .expected_raw_bytes(self.negotiated.width, self.negotiated.height)
            .unwrap_or(0);
        let fill = u8::try_from(sequence & 0xFF).unwrap_or(0);
        Arc::from(vec![fill; len])
    }

    fn release_handles(&mut self, explicit_stop: bool) {
        if !self.stopped {
            self.stopped = true;
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.active_streams = inner.active_streams.saturating_sub(1);
            inner.open_handles = inner.open_handles.saturating_sub(1);
            if explicit_stop {
                inner.stop_count += 1;
            }
        }
    }
    fn step_stream<T>(
        &mut self, pop_injected: impl FnOnce(&mut SimNodeState) -> Option<Result<T, V4l2Error>>,
        synthesize: impl FnOnce(&mut Self) -> T, on_success: impl FnOnce(&mut SimBusInner),
    ) -> Result<T, V4l2Error> {
        let mut state = self.node.lock().unwrap_or_else(PoisonError::into_inner);
        if state.disconnected {
            return Err(V4l2Error::Disconnected);
        }
        let result = if let Some(injected) = pop_injected(&mut state) {
            injected
        } else {
            drop(state);
            Ok(synthesize(self))
        };
        if result.is_ok() {
            on_success(&mut self.inner.lock().unwrap_or_else(PoisonError::into_inner));
        }
        result
    }
}

impl Drop for SimV4l2Stream {
    fn drop(&mut self) {
        self.release_handles(false);
    }
}

impl V4l2Stream for SimV4l2Stream {
    fn next_frame(&mut self) -> impl Future<Output = Result<V4l2Buffer, V4l2Error>> + Send {
        let result = self.step_stream(
            |state| state.injected_frames.pop_front(),
            |stream| {
                let seq = stream.sequence;
                stream.sequence = stream.sequence.wrapping_add(1);
                V4l2Buffer {
                    bytes: stream.synthesize_payload(seq),
                    sequence: seq,
                    timestamp_us: u64::from(seq) * 33_333,
                }
            },
            |inner| inner.frames_delivered += 1,
        );
        ready(result)
    }

    fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send {
        let result = self.step_stream(
            |state| state.injected_drains.pop_front(),
            |stream| {
                stream.sequence = stream.sequence.wrapping_add(1);
            },
            |inner| inner.drain_count += 1,
        );
        ready(result)
    }

    fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_control(id)
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        self.node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_control(id, value)
    }

    fn stop(mut self) -> Result<(), V4l2Error> {
        self.release_handles(true);
        let stop_err = self
            .node
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stop_error
            .clone();
        match stop_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn fps(den: u32) -> FrameInterval {
    FrameInterval {
        numerator: 1,
        denominator: den,
    }
}

fn frame_size(width: u32, height: u32, rates: &[u32]) -> FrameSizeDesc {
    FrameSizeDesc {
        width,
        height,
        intervals: rates.iter().copied().map(fps).collect(),
    }
}

/// Build the advertised RGB capture formats for a simulated Logitech Brio 4K (`usb3` enables
/// `NV12`, 60 fps `1080p MJPG`, and 30 fps `720p`/`1080p YUYV`).
pub(crate) fn brio_rgb_formats(usb3: bool) -> Vec<FormatDesc> {
    let mjpg_1080_rates: &[u32] = if usb3 { &[30, 60] } else { &[30] };
    let mut rgb_formats = vec![FormatDesc {
        fourcc: FourCc::MJPG,
        description: "Motion-JPEG".into(),
        sizes: vec![
            frame_size(640, 480, &[30]),
            frame_size(1280, 720, &[30, 60]),
            frame_size(1920, 1080, mjpg_1080_rates),
            frame_size(3840, 2160, &[30]),
        ],
    }];
    if usb3 {
        rgb_formats.push(FormatDesc {
            fourcc: FourCc::NV12,
            description: "Y/UV 4:2:0".into(),
            sizes: vec![
                frame_size(640, 480, &[30]),
                frame_size(1280, 720, &[30]),
                frame_size(1920, 1080, &[30]),
                frame_size(3840, 2160, &[5]),
            ],
        });
    }
    rgb_formats.push(FormatDesc {
        fourcc: FourCc::YUYV,
        description: "YUYV 4:2:2".into(),
        sizes: if usb3 {
            vec![
                frame_size(640, 480, &[30]),
                frame_size(1280, 720, &[30]),
                frame_size(1920, 1080, &[30]),
                frame_size(3840, 2160, &[5]),
            ]
        } else {
            vec![
                frame_size(640, 480, &[30]),
                frame_size(1280, 720, &[10]),
                frame_size(1920, 1080, &[5]),
            ]
        },
    });
    rgb_formats
}

fn ctrl_desc(
    id: u32, kind: V4l2ControlKind, min: i32, max: i32, step: i32, default: i32,
) -> V4l2ControlDesc {
    V4l2ControlDesc::new(id, kind, min, max, step, default, false)
}

/// Realistic Logitech Brio 4K (`046d:085e`) UVC control descriptors on `/dev/video0`.
pub(crate) fn brio_rgb_controls() -> Vec<V4l2ControlDesc> {
    vec![
        ctrl_desc(
            ctrl_id::BRIGHTNESS,
            V4l2ControlKind::Integer,
            0,
            255,
            1,
            128,
        ),
        ctrl_desc(ctrl_id::CONTRAST, V4l2ControlKind::Integer, 0, 255, 1, 128),
        ctrl_desc(
            ctrl_id::AUTO_WHITE_BALANCE,
            V4l2ControlKind::Boolean,
            0,
            1,
            1,
            1,
        ),
        ctrl_desc(
            ctrl_id::POWER_LINE_FREQUENCY,
            V4l2ControlKind::Menu,
            0,
            2,
            1,
            2,
        ),
        ctrl_desc(
            ctrl_id::BACKLIGHT_COMPENSATION,
            V4l2ControlKind::Integer,
            0,
            1,
            1,
            1,
        ),
        ctrl_desc(ctrl_id::EXPOSURE_AUTO, V4l2ControlKind::Menu, 0, 3, 1, 3),
        ctrl_desc(
            ctrl_id::EXPOSURE_ABSOLUTE,
            V4l2ControlKind::Integer,
            3,
            2047,
            1,
            250,
        ),
        ctrl_desc(
            ctrl_id::PAN_ABSOLUTE,
            V4l2ControlKind::Integer,
            -36_000,
            36_000,
            3_600,
            0,
        ),
        ctrl_desc(
            ctrl_id::TILT_ABSOLUTE,
            V4l2ControlKind::Integer,
            -36_000,
            36_000,
            3_600,
            0,
        ),
        ctrl_desc(
            ctrl_id::FOCUS_ABSOLUTE,
            V4l2ControlKind::Integer,
            0,
            255,
            5,
            0,
        ),
        ctrl_desc(ctrl_id::FOCUS_AUTO, V4l2ControlKind::Boolean, 0, 1, 1, 1),
        ctrl_desc(
            ctrl_id::ZOOM_ABSOLUTE,
            V4l2ControlKind::Integer,
            100,
            500,
            1,
            100,
        ),
    ]
}

/// Simulated Logitech Brio 4K UVC extension units (unit 10 FOV, unit 12 MSXU Face Auth).
fn brio_extension_units() -> Vec<UvcExtensionUnit> {
    vec![
        UvcExtensionUnit {
            unit_id: 10,
            guid: LOGITECH_BRIO_VIDEO_PIPE_GUID,
            num_controls: 8,
            controls_bitmap: vec![0x10], // selector 0x05
        },
        UvcExtensionUnit {
            unit_id: 12,
            guid: MS_CAMERA_CONTROL_XU_GUID,
            num_controls: 16,
            controls_bitmap: vec![0x20, 0x00], // selector 0x06
        },
    ]
}

/// Default simulated XU control state matching live Logitech Brio 4K firmware (D1-only Face Auth).
fn brio_xu_controls() -> HashMap<(u8, u8), SimXuControl> {
    let mut map = HashMap::new();
    map.insert(
        (10, BRIO_FOV_SELECTOR),
        SimXuControl {
            info: 0x03, // GET_CUR | SET_CUR
            cur: vec![0x00],
            max: vec![0x02],
            def: vec![0x00],
        },
    );
    let fa_default = vec![1, 2, 0x02, 0, 0, 0, 0, 0, 0];
    map.insert(
        (12, MSXU_FACE_AUTH_SELECTOR),
        SimXuControl {
            info: 0x03,
            cur: fa_default.clone(),
            max: fa_default.clone(),
            def: fa_default,
        },
    );
    map
}

/// Build the four `/dev/video*` nodes for a simulated Logitech Brio 4K (`046d:085e`).
fn build_brio_nodes(
    base_video_index: u32, usb_port: &str, serial: &str, usb3: bool,
) -> Vec<SimNodeConfig> {
    let bus_info = format!("usb-0000:00:14.0-{usb_port}");
    let make_info = |offset: u32, device_caps: u32| V4l2DeviceInfo {
        path: PathBuf::from(format!("/dev/video{}", base_video_index + offset)),
        driver: "uvcvideo".into(),
        card: "Logitech BRIO".into(),
        bus_info: bus_info.clone(),
        device_caps,
        vendor_id: Some(LOGITECH_VENDOR_ID),
        product_id: Some(BRIO_4K_PRODUCT_ID),
        serial: Some(Secret::new(serial.to_owned())),
        usb_port: Some(usb_port.to_owned()),
        node_index: Some(offset),
    };

    let capture_caps = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
    let meta_caps = V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING;
    let rgb_formats = brio_rgb_formats(usb3);

    let ir_formats = vec![FormatDesc {
        fourcc: FourCc::GREY,
        description: "8-bit Greyscale".into(),
        sizes: vec![frame_size(340, 340, &[30])],
    }];

    vec![
        SimNodeConfig {
            info: make_info(0, capture_caps),
            formats: rgb_formats,
            interval_unsupported: false,
        },
        SimNodeConfig {
            info: make_info(1, meta_caps),
            formats: Vec::new(),
            interval_unsupported: false,
        },
        SimNodeConfig {
            info: make_info(2, capture_caps),
            formats: ir_formats,
            interval_unsupported: false,
        },
        SimNodeConfig {
            info: make_info(3, meta_caps),
            formats: Vec::new(),
            interval_unsupported: false,
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::transport::v4l2::bus::{IdlePolicy, PixelFormatPreference, StreamKind};
    use crate::transport::v4l2::camera::{V4l2Camera, V4l2CameraConfig};
    use crate::transport::v4l2::sysfs::{SelectFilter, select_device};

    #[tokio::test]
    async fn brio_usb2_rgb_and_ir_end_to_end_and_meta_capture_filtered() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let all = bus.list_devices().expect("list");
        assert_eq!(all.len(), 4);
        assert!(all[0].is_video_capture());
        assert!(all[1].is_meta_capture());
        assert!(!all[1].is_video_capture());
        assert!(all[2].is_video_capture());
        assert!(all[3].is_meta_capture());

        // RGB default on USB 2.0 selects /dev/video0 MJPG 1280x720@30 (avoids 10fps YUYV).
        let mut cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                mjpeg_enabled: false,
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open rgb");
        assert_eq!(cam.device_info().path, Path::new("/dev/video0"));
        assert_eq!(cam.negotiated_format().fourcc, FourCc::MJPG);
        assert_eq!(
            (
                cam.negotiated_format().width,
                cam.negotiated_format().height
            ),
            (1280, 720)
        );
        assert_eq!(cam.idle_policy(), IdlePolicy::Stop);
        assert!(cam.is_streaming());
        assert_eq!(cam.bus().open_handles(), 1);
        assert_eq!(bus.active_streams(), 1);

        let frame = cam.next_frame().await.expect("rgb frame");
        assert_eq!(frame.fourcc, FourCc::MJPG);
        assert!(frame.bytes.starts_with(&[0xFF, 0xD8]));
        assert_eq!(bus.frames_delivered(), 1);

        // IdlePolicy::Stop closes stream and fd cleanly; next_frame reopens transparently.
        cam.enter_idle().expect("enter idle");
        assert!(!cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(bus.active_streams(), 0);
        assert_eq!(bus.stop_count(), 1);
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::NotStreaming));
        cam.stop_streaming().expect("idempotent stop");

        // Unplug while idle makes resume fail cleanly on next_frame; replug restores resume.
        bus.disconnect_path(Path::new("/dev/video0"));
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Disconnected));
        bus.replug_path(Path::new("/dev/video0"));

        let frame2 = cam.next_frame().await.expect("resumed frame");
        assert_eq!(frame2.fourcc, FourCc::MJPG);
        assert_eq!(bus.open_handles(), 1);
        cam.close().expect("close rgb");
        assert_eq!(bus.open_handles(), 0);

        // IR stream selects /dev/video2 GREY 340x340@30.
        let mut ir_cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    stream: StreamKind::Ir,
                    ..SelectFilter::default()
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open ir");
        assert_eq!(ir_cam.device_info().path, Path::new("/dev/video2"));
        assert_eq!(ir_cam.negotiated_format().fourcc, FourCc::GREY);
        assert_eq!(
            (
                ir_cam.negotiated_format().width,
                ir_cam.negotiated_format().height
            ),
            (340, 340)
        );
        let ir_frame = ir_cam.next_frame().await.expect("ir frame");
        assert_eq!(ir_frame.bytes.len(), 340 * 340);
        ir_cam.close().expect("close ir");
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn idle_resume_rejects_reused_node() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut camera =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open camera");
        camera.enter_idle().expect("stop stream");
        bus.add_brio_4k_usb2(0, "1-2", "REPLACEMENT-SYNTHETIC");
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Disconnected));
        assert_eq!(bus.active_streams(), 0);
    }

    /// Bus that fails exactly the `fail_at`-th `open` (counted from zero) with `Busy`.
    #[derive(Clone)]
    struct FailNthOpen {
        bus: SimV4l2Bus,
        opens: Arc<std::sync::atomic::AtomicUsize>,
        fail_at: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FailNthOpen {
        fn new(bus: SimV4l2Bus) -> Self {
            Self {
                bus,
                opens: Arc::default(),
                fail_at: Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX)),
            }
        }

        fn opens(&self) -> usize {
            self.opens.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn fail_at(&self, nth: usize) {
            self.fail_at.store(nth, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl V4l2Bus for FailNthOpen {
        type Device = <SimV4l2Bus as V4l2Bus>::Device;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            self.bus.list_devices()
        }

        fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error> {
            let nth = self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if nth == self.fail_at.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(V4l2Error::Busy);
            }
            self.bus.open(path)
        }
    }

    #[test]
    fn open_reuses_selected_handle_and_reports_open_failure() {
        // Brio USB2 exposes two capture nodes (RGB `/dev/video0` and IR `/dev/video2`).
        // `V4l2Camera::open` opens each capture node at most once without reopening the match.
        let probe = FailNthOpen::new(SimV4l2Bus::brio_4k_usb2());
        let camera = V4l2Camera::open(probe.clone(), V4l2CameraConfig::default()).expect("open");
        assert_eq!(probe.opens(), 2);
        drop(camera);

        // Failing the RGB capture node's open propagates `Busy` with zero leaked handles.
        let bus = FailNthOpen::new(SimV4l2Bus::brio_4k_usb2());
        bus.fail_at(0);
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::Busy)
        );
        assert_eq!(bus.bus.open_handles(), 0);

        // Failing only the unrelated IR sibling probe still reuses the matched RGB handle.
        let sibling_busy = FailNthOpen::new(SimV4l2Bus::brio_4k_usb2());
        sibling_busy.fail_at(1);
        let cam =
            V4l2Camera::open(sibling_busy.clone(), V4l2CameraConfig::default()).expect("rgb open");
        assert_eq!(sibling_busy.bus.open_handles(), 1);
        drop(cam);
        assert_eq!(sibling_busy.bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn idle_resume_reuses_selected_handle_and_reports_open_failure() {
        let bus = FailNthOpen::new(SimV4l2Bus::brio_4k_usb2());
        let mut camera = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open");
        camera.enter_idle().expect("stop stream");
        let before = bus.opens();

        let probe = FailNthOpen::new(SimV4l2Bus::brio_4k_usb2());
        let mut counted =
            V4l2Camera::open(probe.clone(), V4l2CameraConfig::default()).expect("counted");
        counted.enter_idle().expect("stop counted");
        let base = probe.opens();
        counted.next_frame().await.expect("counted resume");
        assert_eq!(probe.opens() - base, 2);

        bus.fail_at(before);
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Busy));
        assert!(!camera.is_streaming());
        assert_eq!(bus.bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn sim_session_open_failure_on_open_and_idle_resume() {
        let path = Path::new("/dev/video0");
        for skip in 0..8 {
            let bus = SimV4l2Bus::brio_4k_usb2();
            bus.set_open_error_after(path, skip, V4l2Error::Busy);
            let opened = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default());
            assert_eq!(bus.open_handles(), usize::from(opened.is_ok()));
            drop(opened);
            let bus = SimV4l2Bus::brio_4k_usb2();
            let mut camera = idle_camera(&bus);
            bus.set_open_error_after(path, skip, V4l2Error::Busy);
            let resumed = camera.next_frame().await;
            assert_eq!(camera.is_streaming(), resumed.is_ok());
            assert!(resumed.is_ok() || resumed == Err(V4l2Error::Busy));
            if skip == 7 {
                assert!(resumed.is_ok());
            }
        }
    }

    fn idle_camera(bus: &SimV4l2Bus) -> V4l2Camera<SimV4l2Bus> {
        let mut camera =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open camera");
        camera.enter_idle().expect("stop stream");
        camera
    }

    fn add_brio_with_serial(bus: &SimV4l2Bus, serial: Option<&str>) {
        for mut node in build_brio_nodes(0, "1-2", "ORIGINAL-SYNTHETIC", false) {
            node.info.serial = serial.map(|value| Secret::new(value.into()));
            bus.add_node(node);
        }
    }

    #[tokio::test]
    async fn idle_resume_maps_vanished_device_to_disconnected() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut camera = idle_camera(&bus);
        bus.disconnect_all();
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Disconnected));
        assert_eq!(bus.active_streams(), 0);
    }

    #[tokio::test]
    async fn idle_resume_passes_through_selection_errors() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut camera = idle_camera(&bus);
        bus.set_list_error(Some(V4l2Error::Busy));
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Busy));
        assert!(!camera.is_streaming());
    }

    #[tokio::test]
    async fn idle_resume_accepts_matching_absent_serials() {
        let bus = SimV4l2Bus::new();
        add_brio_with_serial(&bus, None);
        let mut camera = idle_camera(&bus);
        camera.next_frame().await.expect("resume without serials");
        assert!(camera.is_streaming());
    }

    #[tokio::test]
    async fn idle_resume_rejects_serial_appearing_or_vanishing() {
        let bus = SimV4l2Bus::new();
        add_brio_with_serial(&bus, None);
        let mut camera = idle_camera(&bus);
        add_brio_with_serial(&bus, Some("NEW-SYNTHETIC"));
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Disconnected));

        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut camera = idle_camera(&bus);
        add_brio_with_serial(&bus, None);
        assert_eq!(camera.next_frame().await, Err(V4l2Error::Disconnected));
    }

    #[tokio::test]
    async fn supplied_mjpeg_is_advertised_and_repeated() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        assert!(format!("{bus:?}").contains("SimNodeState"));
        let jpeg: Arc<[u8]> = Arc::from(crate::supervisor::testing::jpeg(32, 32));
        bus.set_mjpeg_payload(&jpeg, (32, 32));
        let mut camera = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                preferred_format: super::super::PixelFormatPreference::Mjpeg,
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open");
        let replacement = Arc::from(crate::supervisor::testing::jpeg(64, 64));
        bus.set_mjpeg_payload(&replacement, (64, 64));
        let raw = V4l2Camera::open(
            bus,
            V4l2CameraConfig {
                requested_dims: Some((640, 480)),
                ..V4l2CameraConfig::default()
            },
        )
        .expect("raw mode");
        assert_eq!(raw.negotiated_format().fourcc, FourCc::YUYV);
        raw.close().expect("close raw");
        assert_eq!(
            usize::try_from(camera.negotiated_format().size_image).expect("size"),
            jpeg.len()
        );
        assert_eq!(
            (
                camera.negotiated_format().width,
                camera.negotiated_format().height
            ),
            (32, 32)
        );
        for _ in 0..2 {
            assert_eq!(camera.next_frame().await.expect("frame").bytes, jpeg);
        }
        camera.close().expect("close");
    }

    #[tokio::test]
    async fn brio_usb3_nv12_keep_warm_and_s_parm_enotty_tolerance() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        bus.set_interval_unsupported(Path::new("/dev/video0"), true);

        let mut cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                requested_dims: Some((1920, 1080)),
                mjpeg_enabled: false,
                idle_policy: IdlePolicy::KeepWarm,
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open usb3 nv12");
        assert_eq!(cam.negotiated_format().fourcc, FourCc::NV12);
        assert_eq!(cam.negotiated_format().interval, None);
        assert_eq!(cam.idle_policy(), IdlePolicy::KeepWarm);

        let frame = cam.next_frame().await.expect("nv12 frame");
        assert_eq!(frame.bytes.len(), 1920 * 1080 * 3 / 2);

        // KeepWarm leaves stream active on enter_idle and drains frames without copying pixels.
        cam.enter_idle().expect("keep warm");
        assert!(cam.is_streaming());
        cam.drain_idle_frame().await.expect("drain 1");
        cam.drain_idle_frame().await.expect("drain 2");
        assert_eq!(bus.drain_count(), 2);

        // Injected non-disconnect drain error propagates without closing stream.
        bus.push_drain_result(Path::new("/dev/video0"), Ok(()));
        cam.drain_idle_frame().await.expect("injected ok drain");
        bus.push_drain_result(
            Path::new("/dev/video0"),
            Err(V4l2Error::Io(io::ErrorKind::TimedOut)),
        );
        assert_eq!(
            cam.drain_idle_frame().await,
            Err(V4l2Error::Io(io::ErrorKind::TimedOut))
        );
        assert!(cam.is_streaming());

        // Disconnect during drain_idle_frame stops stream and drops fd cleanly.
        bus.disconnect_path(Path::new("/dev/video0"));
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(bus.active_streams(), 0);
        bus.replug_path(Path::new("/dev/video0"));
        cam.close().expect("close after disconnect");
    }

    #[tokio::test]
    async fn enodev_disconnect_stops_cleanly_and_allows_replug_reopen() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut cam = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open");
        assert_eq!(bus.open_handles(), 1);
        let _ = cam.next_frame().await.expect("first frame");

        // Unplug mid-stream: next_frame returns Disconnected and releases the fd immediately.
        bus.disconnect_all();
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(bus.active_streams(), 0);
        assert_eq!(bus.stop_count(), 1);

        // Re-opening while unplugged fails cleanly with NoDevice.
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::NoDevice)
        );

        // Replug and reopen cleanly.
        bus.replug_all();
        let mut reopened =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("reopen");
        let frame = reopened.next_frame().await.expect("after replug");
        assert_eq!(frame.fourcc, FourCc::MJPG);
        reopened.close().expect("close");
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn multi_device_ambiguity_and_selector_disambiguation() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.add_brio_4k_usb3(4, "2-1", "BRIO-SYNTH-0002");

        // Invalid selector fails fast inside select_device.
        assert!(matches!(
            select_device(
                &bus,
                &SelectFilter {
                    usb_port: Some(String::new()),
                    ..SelectFilter::default()
                }
            ),
            Err(V4l2Error::InvalidSelector(_))
        ));

        // Duplicate entry of the exact same path is deduplicated (not ambiguous with itself).
        let single_bus = SimV4l2Bus::brio_4k_usb2();
        single_bus.duplicate_list_entry(Path::new("/dev/video0"));
        assert_eq!(
            select_device(
                &single_bus,
                &SelectFilter {
                    vendor_id: Some(LOGITECH_VENDOR_ID),
                    product_id: Some(BRIO_4K_PRODUCT_ID),
                    ..SelectFilter::default()
                }
            )
            .expect("dedup with vid/pid")
            .info
            .path,
            Path::new("/dev/video0")
        );

        // Two Brios attached with no disambiguator fail closed with Ambiguous { count: 2 }.
        assert_eq!(
            select_device(&bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Ambiguous { count: 2 })
        );
        assert_eq!(
            select_device(
                &bus,
                &SelectFilter {
                    stream: StreamKind::Ir,
                    ..SelectFilter::default()
                }
            )
            .err(),
            Some(V4l2Error::Ambiguous { count: 2 })
        );

        // Disambiguate by usb_port, serial, or device_path.
        let by_port = select_device(
            &bus,
            &SelectFilter {
                usb_port: Some("2-1".into()),
                ..SelectFilter::default()
            },
        )
        .expect("by port");
        assert_eq!(by_port.info.path, Path::new("/dev/video4"));

        let by_serial = select_device(
            &bus,
            &SelectFilter {
                serial: Some(Secret::new("BRIO-SYNTH-0001".into())),
                stream: StreamKind::Ir,
                ..SelectFilter::default()
            },
        )
        .expect("by serial ir");
        assert_eq!(by_serial.info.path, Path::new("/dev/video2"));

        let by_path = select_device(
            &bus,
            &SelectFilter {
                device_path: Some(PathBuf::from("/dev/video6")),
                stream: StreamKind::Ir,
                ..SelectFilter::default()
            },
        )
        .expect("by path ir");
        assert_eq!(by_path.info.path, Path::new("/dev/video6"));

        // Two RGB nodes sharing the same physical device also fail closed with Ambiguous.
        let same_phys = SimV4l2Bus::brio_4k_usb2();
        same_phys.add_brio_4k_usb2(4, "1-2", "BRIO-SYNTH-0001");
        assert_eq!(
            select_device(&same_phys, &SelectFilter::default()).err(),
            Some(V4l2Error::Ambiguous { count: 2 })
        );
    }

    #[tokio::test]
    async fn camera_open_and_stream_error_paths_leave_zero_leaked_handles() {
        let bus = SimV4l2Bus::brio_4k_usb2();

        // Invalid buffer count and unsupported explicit format rejected cleanly.
        assert!(matches!(
            V4l2Camera::open(
                bus.clone(),
                V4l2CameraConfig {
                    buffer_count: 1,
                    ..V4l2CameraConfig::default()
                }
            )
            .err(),
            Some(V4l2Error::InvalidSelector(_))
        ));
        assert_eq!(
            V4l2Camera::open(
                bus.clone(),
                V4l2CameraConfig {
                    preferred_format: PixelFormatPreference::Nv12,
                    ..V4l2CameraConfig::default()
                }
            )
            .err(),
            Some(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::NV12
            })
        );

        // Open, list, format, interval, start, and stop errors propagate cleanly.
        bus.set_open_error(Path::new("/dev/video0"), Some(V4l2Error::PermissionDenied));
        bus.set_open_error(Path::new("/dev/video2"), Some(V4l2Error::Busy));
        assert_eq!(
            select_device(&bus, &SelectFilter::default()).err(),
            Some(V4l2Error::PermissionDenied)
        );
        bus.set_open_error(Path::new("/dev/video0"), None);
        bus.set_open_error(Path::new("/dev/video2"), None);

        bus.set_list_error(Some(V4l2Error::Io(io::ErrorKind::Other)));
        assert_eq!(
            select_device(&bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Io(io::ErrorKind::Other))
        );
        bus.set_list_error(None);

        bus.set_format_error(
            Path::new("/dev/video0"),
            Some(V4l2Error::Io(io::ErrorKind::InvalidInput)),
        );
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::Io(io::ErrorKind::InvalidInput))
        );
        bus.set_format_error(Path::new("/dev/video0"), None);

        bus.set_interval_error(
            Path::new("/dev/video0"),
            Some(V4l2Error::Io(io::ErrorKind::InvalidInput)),
        );
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::Io(io::ErrorKind::InvalidInput))
        );
        bus.set_interval_error(Path::new("/dev/video0"), None);

        bus.set_start_error(Path::new("/dev/video0"), Some(V4l2Error::Busy));
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::Busy)
        );
        bus.set_start_error(Path::new("/dev/video0"), None);
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn camera_no_interval_override_injected_frames_and_stop_error() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.set_format_override(
            Path::new("/dev/video0"),
            Some(NegotiatedFormat {
                fourcc: FourCc::GREY,
                width: 340,
                height: 340,
                bytes_per_line: 340,
                size_image: 115_600,
                quantization: Quantization::Full,
                interval: None,
            }),
        );
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::GREY
            })
        );
        bus.set_format_override(Path::new("/dev/video0"), None);

        // Node advertising no frame intervals skips set_frame_interval cleanly.
        let no_iv_bus = SimV4l2Bus::new();
        no_iv_bus.add_node(SimNodeConfig {
            info: V4l2DeviceInfo {
                path: PathBuf::from("/dev/video10"),
                driver: "hdmi".into(),
                card: "HDMI Capture".into(),
                bus_info: "usb-hdmi-1".into(),
                device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                vendor_id: None,
                product_id: None,
                serial: None,
                usb_port: None,
                node_index: Some(0),
            },
            formats: vec![FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: vec![FrameSizeDesc {
                    width: 1280,
                    height: 720,
                    intervals: Vec::new(),
                }],
            }],
            interval_unsupported: false,
        });
        let no_iv_cam =
            V4l2Camera::open(no_iv_bus.clone(), V4l2CameraConfig::default()).expect("no interval");
        assert_eq!(no_iv_cam.negotiated_format().interval, None);
        no_iv_bus.set_stop_error(
            Path::new("/dev/video10"),
            Some(V4l2Error::Io(io::ErrorKind::Other)),
        );
        assert_eq!(no_iv_cam.close(), Err(V4l2Error::Io(io::ErrorKind::Other)));
        assert_eq!(no_iv_bus.open_handles(), 0);

        // Injected frame error, corrupt frame, and Drop cleanup.
        let mut cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                preferred_format: PixelFormatPreference::Mjpeg,
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open mjpeg");
        bus.push_frame_result(
            Path::new("/dev/video0"),
            Err(V4l2Error::Io(io::ErrorKind::TimedOut)),
        );
        assert_eq!(
            cam.next_frame().await,
            Err(V4l2Error::Io(io::ErrorKind::TimedOut))
        );
        bus.push_frame_result(
            Path::new("/dev/video0"),
            Ok(V4l2Buffer {
                bytes: Arc::from([0x00, 0x01]),
                sequence: 9,
                timestamp_us: 99,
            }),
        );
        assert!(matches!(
            cam.next_frame().await,
            Err(V4l2Error::InvalidFrame(_))
        ));
        drop(cam);
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(bus.active_streams(), 0);
    }

    #[test]
    fn low_level_sim_device_and_bus_edge_cases() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        // Mutating an unknown path is a safe no-op.
        bus.disconnect_path(Path::new("/dev/video99"));
        assert!(matches!(
            bus.open(Path::new("/dev/video99")),
            Err(V4l2Error::NoDevice)
        ));
        bus.disconnect_path(Path::new("/dev/video0"));
        assert!(matches!(
            bus.open(Path::new("/dev/video0")),
            Err(V4l2Error::Disconnected)
        ));
        bus.replug_path(Path::new("/dev/video0"));

        let mut dev = bus.open(Path::new("/dev/video0")).expect("open raw");
        assert!(matches!(
            dev.set_format(FourCc::NV12, 1280, 720),
            Err(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::NV12
            })
        ));
        assert!(matches!(
            dev.start_stream(0),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let dev2 = bus.open(Path::new("/dev/video0")).expect("open raw 2");
        assert!(matches!(
            dev2.start_stream(4),
            Err(V4l2Error::InvalidFrame(_))
        ));

        let mut dev3 = bus.open(Path::new("/dev/video0")).expect("open raw 3");
        let _ = dev3.set_format(FourCc::MJPG, 1280, 720).expect("set fmt");
        bus.disconnect_path(Path::new("/dev/video0"));
        assert_eq!(dev3.query_formats(), Err(V4l2Error::Disconnected));
        assert_eq!(
            dev3.set_format(FourCc::MJPG, 1280, 720),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            dev3.set_frame_interval(fps(30)),
            Err(V4l2Error::Disconnected)
        );
        assert!(matches!(dev3.start_stream(4), Err(V4l2Error::Disconnected)));
        assert_eq!(bus.open_handles(), 0);

        // Re-adding an existing node updates it in place without duplicating order.
        let count_before = bus.list_devices().expect("list").len();
        bus.replug_path(Path::new("/dev/video0"));
        bus.add_brio_4k_usb2(0, "1-2", "BRIO-SYNTH-0001");
        assert_eq!(bus.list_devices().expect("list").len(), count_before + 1);
    }

    #[test]
    fn brio_controls_probe_route_clamp_and_inject_faults() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        assert_eq!(bus.control_value(path, ctrl_id::ZOOM_ABSOLUTE), Some(100));
        assert_eq!(bus.control_value(path, 0xFFFF_FFFF), None);
        assert_eq!(
            bus.control_value(Path::new("/dev/video-missing"), ctrl_id::BRIGHTNESS),
            None
        );

        let mut cam = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open");
        assert_eq!(cam.controls().len(), 12);
        assert_eq!(cam.get_control(ctrl_id::ZOOM_ABSOLUTE), Ok(100));
        assert_eq!(cam.get_control(0xFFFF_FFFF), Err(V4l2Error::Unsupported));

        // Inactive manual controls fail with PermissionDenied while in auto mode and succeed once
        // switched to manual mode.
        assert_eq!(
            cam.set_control(ctrl_id::EXPOSURE_ABSOLUTE, 100),
            Err(V4l2Error::PermissionDenied)
        );
        assert_eq!(
            cam.set_control(ctrl_id::FOCUS_ABSOLUTE, 100),
            Err(V4l2Error::PermissionDenied)
        );
        cam.set_control(ctrl_id::EXPOSURE_AUTO, 1)
            .expect("manual exposure");
        cam.set_control(ctrl_id::EXPOSURE_ABSOLUTE, 100)
            .expect("write exposure");
        cam.set_control(ctrl_id::FOCUS_AUTO, 0)
            .expect("manual focus");
        cam.set_control(ctrl_id::FOCUS_ABSOLUTE, 100)
            .expect("write focus");

        // Streaming set_control clamps to range and aligns to step.
        cam.set_control(ctrl_id::PAN_ABSOLUTE, 5_000)
            .expect("set pan");
        assert_eq!(cam.get_control(ctrl_id::PAN_ABSOLUTE), Ok(3_600));
        assert_eq!(cam.set_control(0xFFFF_FFFF, 1), Err(V4l2Error::Unsupported));

        // Stopped under IdlePolicy::Stop routes through transient open without leaking handles.
        cam.enter_idle().expect("stop");
        assert!(!cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(cam.get_control(ctrl_id::PAN_ABSOLUTE), Ok(3_600));
        cam.set_control(ctrl_id::ZOOM_ABSOLUTE, 999)
            .expect("stopped set zoom");
        assert_eq!(cam.get_control(ctrl_id::ZOOM_ABSOLUTE), Ok(500));
        assert_eq!(bus.open_handles(), 0);

        // Transient open errors while stopped propagate cleanly from get_control and set_control.
        bus.set_open_error(path, Some(V4l2Error::Busy));
        assert_eq!(
            cam.get_control(ctrl_id::ZOOM_ABSOLUTE),
            Err(V4l2Error::Busy)
        );
        assert_eq!(
            cam.set_control(ctrl_id::ZOOM_ABSOLUTE, 200),
            Err(V4l2Error::Busy)
        );
        bus.set_open_error(path, None);

        // Fault injection on get/set/query controls and read-only enforcement.
        bus.set_get_control_error(path, Some(V4l2Error::Io(io::ErrorKind::TimedOut)));
        assert_eq!(
            cam.get_control(ctrl_id::ZOOM_ABSOLUTE),
            Err(V4l2Error::Io(io::ErrorKind::TimedOut))
        );
        bus.set_get_control_error(path, None);

        bus.set_set_control_error(path, Some(V4l2Error::Busy));
        assert_eq!(
            cam.set_control(ctrl_id::ZOOM_ABSOLUTE, 200),
            Err(V4l2Error::Busy)
        );
        bus.set_set_control_error(path, None);
        cam.close().expect("close");
    }

    #[test]
    fn brio_controls_disconnect_and_hot_replug_checks() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut cam = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open");
        cam.enter_idle().expect("stop");

        // Idle unplug rejects get_control/set_control with Disconnected without leaking handles.
        bus.disconnect_all();
        assert_eq!(
            cam.get_control(ctrl_id::ZOOM_ABSOLUTE),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            cam.set_control(ctrl_id::ZOOM_ABSOLUTE, 200),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(bus.open_handles(), 0);

        // Idle hot-replug swap at `/dev/video0` rejects both get_control and set_control with
        // Disconnected before reading or mutating controls on the replacement camera.
        bus.add_brio_4k_usb2(0, "1-2", "REPLACEMENT-SYNTH");
        bus.set_get_control_error(path, Some(V4l2Error::Busy));
        bus.set_set_control_error(path, Some(V4l2Error::Busy));
        assert_eq!(
            cam.get_control(ctrl_id::ZOOM_ABSOLUTE),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            cam.set_control(ctrl_id::ZOOM_ABSOLUTE, 250),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(bus.control_value(path, ctrl_id::ZOOM_ABSOLUTE), Some(100));
        assert_eq!(bus.open_handles(), 0);
        bus.set_get_control_error(path, None);
        bus.set_set_control_error(path, None);
        cam.close().expect("close");
    }

    #[test]
    fn brio_controls_read_only_and_stream_disconnect_checks() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        bus.set_controls(
            path,
            [V4l2ControlDesc::new(
                ctrl_id::BRIGHTNESS,
                V4l2ControlKind::Integer,
                0,
                255,
                1,
                128,
                true,
            )],
        );
        let mut cam = V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open");
        assert_eq!(
            cam.set_control(ctrl_id::BRIGHTNESS, 10),
            Err(V4l2Error::PermissionDenied)
        );

        // Disconnected device/stream errors clean up streams and report Disconnected.
        let mut dev = bus.open(path).expect("open dev");
        bus.disconnect_path(path);
        assert_eq!(
            dev.query_control(ctrl_id::BRIGHTNESS),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            dev.get_control(ctrl_id::BRIGHTNESS),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            dev.set_control(ctrl_id::BRIGHTNESS, 10),
            Err(V4l2Error::Disconnected)
        );
        drop(dev);
        cam.close().expect("close");

        bus.replug_path(path);
        let mut stream_cam =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open stream");
        bus.disconnect_path(path);
        assert_eq!(
            stream_cam.get_control(ctrl_id::BRIGHTNESS),
            Err(V4l2Error::Disconnected)
        );
        assert!(!stream_cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);

        bus.replug_path(path);
        let mut stream_cam2 =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("open stream 2");
        bus.disconnect_path(path);
        assert_eq!(
            stream_cam2.set_control(ctrl_id::BRIGHTNESS, 10),
            Err(V4l2Error::Disconnected)
        );
        assert!(!stream_cam2.is_streaming());
        assert_eq!(bus.open_handles(), 0);

        bus.replug_path(path);
        bus.set_query_control_error(path, Some(V4l2Error::PermissionDenied));
        assert_eq!(
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).err(),
            Some(V4l2Error::PermissionDenied)
        );
        bus.set_query_control_error(path, None);
        bus.set_query_control_error(path, Some(V4l2Error::Unsupported));
        let empty_ctrl_cam =
            V4l2Camera::open(bus.clone(), V4l2CameraConfig::default()).expect("ignore unsupported");
        assert!(empty_ctrl_cam.controls().is_empty());
        empty_ctrl_cam.close().expect("close");
    }

    #[tokio::test]
    async fn idle_resume_propagates_start_opened_stream_failure() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let path = Path::new("/dev/video0");
        let mut camera = idle_camera(&bus);
        bus.set_query_control_error(path, Some(V4l2Error::PermissionDenied));
        assert_eq!(camera.next_frame().await, Err(V4l2Error::PermissionDenied));
        assert!(!camera.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        bus.set_query_control_error(path, None);
        camera.close().expect("close");
    }

    #[tokio::test]
    async fn hardware_presets_apply_on_open_and_reopen_after_idle_stop() {
        use crate::transport::v4l2::xu::{BrioFov, IrEmitterMode, V4l2HardwarePresets};

        let bus = SimV4l2Bus::brio_4k_usb2();
        let rgb = Path::new("/dev/video0");
        let ir = Path::new("/dev/video2");

        // RGB camera applies FOV 65 and HDR off on open, and re-applies on idle resume.
        let mut rgb_cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                idle_policy: IdlePolicy::Stop,
                presets: V4l2HardwarePresets {
                    fov: Some(BrioFov::Narrow65),
                    hdr: Some(false),
                    ir_emitter: None,
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open rgb with presets");
        assert_eq!(bus.xu_value(rgb, 10, BRIO_FOV_SELECTOR), Some(vec![0x02]));
        assert_eq!(
            bus.control_value(rgb, ctrl_id::BACKLIGHT_COMPENSATION),
            Some(0)
        );
        assert_eq!(bus.xu_writes(rgb).len(), 1);
        rgb_cam.enter_idle().expect("idle stop");
        let _ = rgb_cam.next_frame().await.expect("resume");
        assert_eq!(bus.xu_writes(rgb).len(), 2);
        rgb_cam.close().expect("close rgb");

        // IR camera applies Face Auth On and ignores Off safely (D1-only firmware).
        let ir_off = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    stream: StreamKind::Ir,
                    ..SelectFilter::default()
                },
                presets: V4l2HardwarePresets {
                    ir_emitter: Some(IrEmitterMode::Off),
                    ..V4l2HardwarePresets::default()
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open ir off");
        assert_eq!(bus.xu_writes(ir), Vec::new());
        ir_off.close().expect("close ir off");

        let ir_on = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    stream: StreamKind::Ir,
                    ..SelectFilter::default()
                },
                presets: V4l2HardwarePresets {
                    ir_emitter: Some(IrEmitterMode::On),
                    ..V4l2HardwarePresets::default()
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open ir on");
        assert_eq!(bus.xu_writes(ir).len(), 1);
        ir_on.close().expect("close ir on");
    }

    #[test]
    fn sim_xu_error_and_helper_branches() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let rgb = Path::new("/dev/video0");
        assert_eq!(
            bus.extension_units(Path::new("/dev/video99")),
            Err(V4l2Error::NoDevice)
        );
        bus.set_extension_units(rgb, Vec::new());
        assert_eq!(bus.extension_units(rgb), Ok(Vec::new()));
        assert_eq!(bus.xu_value(Path::new("/dev/video99"), 10, 5), None);
        assert_eq!(bus.xu_writes(Path::new("/dev/video99")), Vec::new());
        bus.set_xu_control(rgb, 10, 5, 0x01, vec![0], vec![2], vec![0]);
        let mut dev = bus.open(rgb).expect("open dev");
        assert!(
            dev.query_xu(10, 5, UvcXuRequest::GetLen, &mut [0; 1])
                .is_err()
        );
        assert!(
            dev.query_xu(10, 5, UvcXuRequest::GetInfo, &mut [0; 2])
                .is_err()
        );
        assert!(
            dev.query_xu(10, 5, UvcXuRequest::GetCur, &mut [0; 2])
                .is_err()
        );
        let mut def = [0_u8; 1];
        assert_eq!(dev.query_xu(10, 5, UvcXuRequest::GetDef, &mut def), Ok(()));
        assert_eq!(
            dev.query_xu(10, 5, UvcXuRequest::SetCur, &mut [1]),
            Err(V4l2Error::PermissionDenied)
        );
        assert_eq!(
            dev.query_xu(10, 5, UvcXuRequest::GetMin, &mut [0]),
            Err(V4l2Error::Unsupported)
        );
        assert_eq!(
            dev.query_xu(99, 1, UvcXuRequest::GetLen, &mut [0; 2]),
            Err(V4l2Error::Unsupported)
        );
        bus.set_xu_control(rgb, 10, 5, 0x03, vec![0], vec![2], vec![0]);
        assert!(
            dev.query_xu(10, 5, UvcXuRequest::SetCur, &mut [1, 2])
                .is_err()
        );
        bus.set_xu_error(rgb, Some(V4l2Error::Busy));
        assert_eq!(
            dev.query_xu(10, 5, UvcXuRequest::GetLen, &mut [0; 2]),
            Err(V4l2Error::Busy)
        );
        bus.set_xu_error(rgb, None);
        bus.disconnect_path(rgb);
        assert_eq!(bus.extension_units(rgb), Err(V4l2Error::Disconnected));
        assert_eq!(
            dev.query_xu(10, 5, UvcXuRequest::GetLen, &mut [0; 2]),
            Err(V4l2Error::Disconnected)
        );
    }

    #[tokio::test]
    async fn camera_open_and_idle_resume_propagate_preset_disconnects() {
        use crate::transport::v4l2::xu::{BrioFov, V4l2HardwarePresets};

        let bus = SimV4l2Bus::brio_4k_usb2();
        let rgb = Path::new("/dev/video0");
        let cfg = V4l2CameraConfig {
            idle_policy: IdlePolicy::Stop,
            presets: V4l2HardwarePresets {
                fov: Some(BrioFov::Wide90),
                ..V4l2HardwarePresets::default()
            },
            ..V4l2CameraConfig::default()
        };

        // `open` fails when `extension_units_for` returns Disconnected.
        bus.set_extension_units_error(rgb, Some(V4l2Error::Disconnected));
        assert_eq!(
            V4l2Camera::open(bus.clone(), cfg.clone()).err(),
            Some(V4l2Error::Disconnected)
        );
        assert_eq!(bus.open_handles(), 0);
        bus.set_extension_units_error(rgb, None);

        // `open` fails when `apply_hardware_presets` returns Disconnected.
        bus.set_xu_error(rgb, Some(V4l2Error::Disconnected));
        assert_eq!(
            V4l2Camera::open(bus.clone(), cfg.clone()).err(),
            Some(V4l2Error::Disconnected)
        );
        assert_eq!(bus.open_handles(), 0);
        bus.set_xu_error(rgb, None);

        // `next_frame` reopen after IdlePolicy::Stop fails when `extension_units_for` disconnects.
        let mut cam = V4l2Camera::open(bus.clone(), cfg).expect("open rgb");
        cam.enter_idle().expect("idle stop");
        bus.set_extension_units_error(rgb, Some(V4l2Error::Disconnected));
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        bus.set_extension_units_error(rgb, None);
        cam.close().expect("close rgb");
    }
}
