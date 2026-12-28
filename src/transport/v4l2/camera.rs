//! High-level portable V4L2 camera lifecycle over any [`V4l2Bus`].
//!
//! Coordinates device selection, mode/FPS negotiation, graceful `VIDIOC_S_PARM` tolerance,
//! idle streaming policies (`Stop` vs `KeepWarm`), bounded frame validation, and clean stream
//! teardown (`STREAMOFF` + fd drop) on `ENODEV` disconnect so hot-replug never leaks descriptors.
//!
//! References:
//! - [Linux V4L2 Streaming I/O (`VIDIOC_REQBUFS`, `VIDIOC_STREAMON`, `VIDIOC_STREAMOFF`)](https://docs.kernel.org/userspace-api/media/v4l/mmap.html)

use std::io;
use std::path::Path;

use super::V4l2Error;
use super::bus::{
    IdlePolicy, NegotiatedFormat, PixelFormatPreference, RawV4l2Frame, StreamKind, V4l2Bus,
    V4l2Device, V4l2DeviceInfo, V4l2Stream,
};
use super::controls::{STANDARD_CONTROL_IDS, V4l2ControlTable};
use super::negotiate::{
    NegotiateRequest, NegotiatedPlan, negotiate_mode, validate_frame, validate_negotiated_format,
};
use super::select::{SelectFilter, SelectedDevice, select_device};
use super::xu::{UvcExtensionUnit, V4l2HardwarePresets, apply_hardware_presets};

/// Default number of V4L2 `mmap` buffers requested from the driver.
pub const DEFAULT_BUFFER_COUNT: u32 = 4;

/// Minimum allowed V4L2 `mmap` buffer count.
pub const MIN_BUFFER_COUNT: u32 = 2;

/// Maximum allowed V4L2 `mmap` buffer count.
pub const MAX_BUFFER_COUNT: u32 = 16;

/// Configuration for opening a [`V4l2Camera`].
#[derive(Debug, Clone)]
pub struct V4l2CameraConfig {
    /// Device selection filter (`vendor_id`, `product_id`, `serial`, `usb_port`, `device_path`,
    /// `stream`).
    pub filter: SelectFilter,
    /// Optional requested capture dimensions `(width, height)`.
    pub requested_dims: Option<(u32, u32)>,
    /// Target frame rate in frames per second (`>= 1`).
    pub requested_fps: u32,
    /// Preferred capture pixel format (`Auto` or an explicit `FourCC`).
    pub preferred_format: PixelFormatPreference,
    /// Whether the MJPEG stream is enabled (affects `Auto` format priority).
    pub mjpeg_enabled: bool,
    /// Behavior when no subscribers demand frames (`Stop` or `KeepWarm`).
    pub idle_policy: IdlePolicy,
    /// Number of `mmap` streaming buffers to request (`2..=16`, default `4`).
    pub buffer_count: u32,
    /// Optional UVC/V4L2 hardware presets (FOV, HDR, IR emitter) applied on open and resume.
    pub presets: V4l2HardwarePresets,
}

impl Default for V4l2CameraConfig {
    fn default() -> Self {
        Self {
            filter: SelectFilter::default(),
            requested_dims: None,
            requested_fps: 15,
            preferred_format: PixelFormatPreference::Auto,
            mjpeg_enabled: true,
            idle_policy: IdlePolicy::Stop,
            buffer_count: DEFAULT_BUFFER_COUNT,
            presets: V4l2HardwarePresets::default(),
        }
    }
}

/// High-level V4L2 camera session managing selection, format negotiation, streaming, and cleanup.
pub struct V4l2Camera<B: V4l2Bus> {
    bus: B,
    config: V4l2CameraConfig,
    info: V4l2DeviceInfo,
    plan: NegotiatedPlan,
    negotiated: NegotiatedFormat,
    controls: V4l2ControlTable,
    stream: Option<<B::Device as V4l2Device>::Stream>,
}

fn probe_controls<D: V4l2Device>(device: &D) -> Result<V4l2ControlTable, V4l2Error> {
    let mut table = V4l2ControlTable::new();
    for id in STANDARD_CONTROL_IDS {
        match device.query_control(id) {
            Ok(Some(desc)) => table.insert(desc),
            Ok(None) | Err(V4l2Error::Unsupported) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(table)
}

fn extension_units_for<B: V4l2Bus>(
    bus: &B, path: &Path, presets: V4l2HardwarePresets,
) -> Result<Vec<UvcExtensionUnit>, V4l2Error> {
    if presets.is_empty() {
        return Ok(Vec::new());
    }
    bus.extension_units(path)
}

/// Apply `plan` format and optional interval to an opened device, validate the negotiated mode,
/// probe standard controls, apply optional hardware presets, and start streaming with
/// `buffer_count` buffers.
fn start_opened_stream<D: V4l2Device>(
    mut device: D, plan: NegotiatedPlan, stream_kind: StreamKind, buffer_count: u32,
    info: &V4l2DeviceInfo, units: &[UvcExtensionUnit], presets: V4l2HardwarePresets,
) -> Result<(NegotiatedFormat, V4l2ControlTable, D::Stream), V4l2Error> {
    let mut negotiated = device.set_format(plan.fourcc, plan.width, plan.height)?;
    validate_negotiated_format(&negotiated, stream_kind)?;
    if let Some(interval) = plan.interval {
        match device.set_frame_interval(interval) {
            Ok(applied) => negotiated.interval = Some(applied),
            Err(V4l2Error::Unsupported) => negotiated.interval = None,
            Err(err) => return Err(err),
        }
    }
    let controls = probe_controls(&device)?;
    if !presets.is_empty() {
        apply_hardware_presets(&mut device, info, &controls, units, presets)?;
    }
    let stream = device.start_stream(buffer_count)?;
    Ok((negotiated, controls, stream))
}

fn finish_blocking<T>(
    joined: Result<Result<T, V4l2Error>, tokio::task::JoinError>,
) -> Result<T, V4l2Error> {
    match joined {
        Ok(result) => result,
        Err(_) => Err(V4l2Error::Io(io::ErrorKind::Other)),
    }
}

fn open_verified_selected<B: V4l2Bus>(
    bus: &B, config: &V4l2CameraConfig, info: &V4l2DeviceInfo,
) -> Result<(SelectedDevice, B::Device), V4l2Error> {
    let selected = select_device(bus, &config.filter).map_err(|err| {
        if err == V4l2Error::NoDevice {
            V4l2Error::Disconnected
        } else {
            err
        }
    })?;
    let same_serial = match (&info.serial, &selected.info.serial) {
        (Some(original), Some(current)) => original.constant_time_eq(current),
        (None, None) => true,
        _ => false,
    };
    if !same_serial
        || info.usb_port != selected.info.usb_port
        || info.vendor_id != selected.info.vendor_id
        || info.product_id != selected.info.product_id
        || info.bus_info != selected.info.bus_info
    {
        return Err(V4l2Error::Disconnected);
    }
    let device = bus.open(&selected.info.path)?;
    Ok((selected, device))
}

fn open_verified<B: V4l2Bus>(
    bus: &B, config: &V4l2CameraConfig, info: &V4l2DeviceInfo,
) -> Result<B::Device, V4l2Error> {
    open_verified_selected(bus, config, info).map(|(_, device)| device)
}

impl<B: V4l2Bus> V4l2Camera<B> {
    /// Select a matching V4L2 capture node, negotiate format and frame rate, and start streaming.
    ///
    /// Tolerates `VIDIOC_S_PARM` returning [`V4l2Error::Unsupported`] (e.g. `ENOTTY` on HDMI
    /// capture dongles or drivers with fixed frame intervals).
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] if validation, selection, negotiation, format configuration, or
    /// stream startup fails.
    pub fn open(bus: B, config: V4l2CameraConfig) -> Result<Self, V4l2Error> {
        if !(MIN_BUFFER_COUNT..=MAX_BUFFER_COUNT).contains(&config.buffer_count) {
            return Err(V4l2Error::InvalidSelector(
                "buffer_count must be between 2 and 16",
            ));
        }
        let selected = select_device(&bus, &config.filter)?;
        let request = NegotiateRequest {
            requested_dims: config.requested_dims,
            requested_fps: config.requested_fps,
            preferred_format: config.preferred_format,
            mjpeg_enabled: config.mjpeg_enabled,
            stream_kind: config.filter.stream,
        };
        let plan = negotiate_mode(&selected.formats, &request)?;
        let units = extension_units_for(&bus, &selected.info.path, config.presets)?;
        let device = bus.open(&selected.info.path)?;
        let (negotiated, controls, stream) = start_opened_stream(
            device,
            plan,
            config.filter.stream,
            config.buffer_count,
            &selected.info,
            &units,
            config.presets,
        )?;
        Ok(Self {
            bus,
            config,
            info: selected.info,
            plan,
            negotiated,
            controls,
            stream: Some(stream),
        })
    }

    /// Borrow the underlying [`V4l2Bus`].
    #[must_use]
    pub const fn bus(&self) -> &B {
        &self.bus
    }

    /// Sanitized metadata of the selected V4L2 capture node.
    #[must_use]
    pub const fn device_info(&self) -> &V4l2DeviceInfo {
        &self.info
    }

    /// Active format and frame interval confirmed by the driver.
    #[must_use]
    pub const fn negotiated_format(&self) -> &NegotiatedFormat {
        &self.negotiated
    }

    /// Configured idle streaming policy (`Stop` or `KeepWarm`).
    #[must_use]
    pub const fn idle_policy(&self) -> IdlePolicy {
        self.config.idle_policy
    }

    /// Whether the underlying V4L2 stream is currently active.
    #[must_use]
    pub const fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Standard V4L2/UVC controls discovered on this capture node during `open`.
    #[must_use]
    pub const fn controls(&self) -> &V4l2ControlTable {
        &self.controls
    }

    /// Asynchronously open a V4L2 camera by offloading [`Self::open`] onto Tokio's blocking pool.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] if validation, selection, negotiation, format configuration, stream
    /// startup, or the blocking task fails.
    pub(crate) async fn open_async(bus: B, config: V4l2CameraConfig) -> Result<Self, V4l2Error> {
        finish_blocking(tokio::task::spawn_blocking(move || Self::open(bus, config)).await)
    }

    fn clone_reopen_context(&self) -> (B, V4l2CameraConfig, V4l2DeviceInfo) {
        (self.bus.clone(), self.config.clone(), self.info.clone())
    }

    async fn run_stream_control_async<T: Send + 'static>(
        &mut self, mut stream: <B::Device as V4l2Device>::Stream,
        op: impl FnOnce(&mut <B::Device as V4l2Device>::Stream) -> Result<T, V4l2Error> + Send + 'static,
    ) -> Result<T, V4l2Error> {
        let joined = tokio::task::spawn_blocking(move || {
            let result = op(&mut stream);
            if matches!(result, Err(V4l2Error::Disconnected)) {
                let _ = stream.stop();
                Ok((None, result))
            } else {
                Ok((Some(stream), result))
            }
        })
        .await;
        let (stream, result) = finish_blocking(joined)?;
        self.stream = stream;
        result
    }

    fn finish_stream_control<T>(&mut self, result: Result<T, V4l2Error>) -> Result<T, V4l2Error> {
        if matches!(result, Err(V4l2Error::Disconnected)) {
            let _ = self.stop_streaming();
        }
        result
    }

    /// Read the current integer value of V4L2 control `id`.
    ///
    /// Routes through the active stream when streaming, or re-verifies device identity and opens a
    /// transient device handle when stopped under [`IdlePolicy::Stop`]. Immediately stops and drops
    /// the stream on [`V4l2Error::Disconnected`].
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, or I/O failure.
    pub fn get_control(&mut self, id: u32) -> Result<i32, V4l2Error> {
        if let Some(stream) = &self.stream {
            let result = stream.get_control(id);
            self.finish_stream_control(result)
        } else {
            open_verified(&self.bus, &self.config, &self.info)?.get_control(id)
        }
    }

    /// Asynchronously read the current integer value of V4L2 control `id` on the blocking pool.
    ///
    /// Leaves the stream stopped on [`V4l2Error::Disconnected`] or blocking-task failure.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, or I/O failure.
    pub(crate) async fn get_control_async(&mut self, id: u32) -> Result<i32, V4l2Error> {
        if let Some(stream) = self.stream.take() {
            self.run_stream_control_async(stream, move |active| active.get_control(id))
                .await
        } else {
            let (bus, config, info) = self.clone_reopen_context();
            finish_blocking(
                tokio::task::spawn_blocking(move || {
                    open_verified(&bus, &config, &info)?.get_control(id)
                })
                .await,
            )
        }
    }

    /// Write a new integer value for V4L2 control `id`.
    ///
    /// Routes through the active stream when streaming, or re-verifies device identity and opens a
    /// transient device handle when stopped under [`IdlePolicy::Stop`]. Immediately stops and drops
    /// the stream on [`V4l2Error::Disconnected`].
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, or I/O failure.
    pub fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        if let Some(stream) = &mut self.stream {
            let result = stream.set_control(id, value);
            self.finish_stream_control(result)
        } else {
            open_verified(&self.bus, &self.config, &self.info)?.set_control(id, value)
        }
    }

    /// Asynchronously write a new integer value for V4L2 control `id` on the blocking pool.
    ///
    /// Leaves the stream stopped on [`V4l2Error::Disconnected`] or blocking-task failure.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, or I/O failure.
    pub(crate) async fn set_control_async(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        if let Some(stream) = self.stream.take() {
            self.run_stream_control_async(stream, move |active| active.set_control(id, value))
                .await
        } else {
            let (bus, config, info) = self.clone_reopen_context();
            finish_blocking(
                tokio::task::spawn_blocking(move || {
                    open_verified(&bus, &config, &info)?.set_control(id, value)
                })
                .await,
            )
        }
    }

    /// Fetch and validate the next frame from the camera.
    ///
    /// If streaming was previously stopped under [`IdlePolicy::Stop`], this transparently reopens
    /// the device and restarts streaming on Tokio's blocking pool before reading. On
    /// [`V4l2Error::Disconnected`], the active stream is immediately stopped and dropped off the
    /// async executor thread so the underlying file descriptor is never leaked across hot-replug.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] on disconnect, I/O error, or invalid/oversized frame.
    pub async fn next_frame(&mut self) -> Result<RawV4l2Frame, V4l2Error> {
        let stream = if let Some(ref mut active) = self.stream {
            active
        } else {
            let (bus, config, info) = self.clone_reopen_context();
            let plan = self.plan;
            let (info, negotiated, controls, active) = finish_blocking(
                tokio::task::spawn_blocking(move || {
                    let (selected, device) = open_verified_selected(&bus, &config, &info)?;
                    let units = extension_units_for(&bus, &selected.info.path, config.presets)?;
                    let (negotiated, controls, active) = start_opened_stream(
                        device,
                        plan,
                        config.filter.stream,
                        config.buffer_count,
                        &selected.info,
                        &units,
                        config.presets,
                    )?;
                    Ok((selected.info, negotiated, controls, active))
                })
                .await,
            )?;
            self.negotiated = negotiated;
            self.controls = controls;
            self.info = info;
            self.stream.insert(active)
        };
        match stream.next_frame().await {
            Ok(buffer) => validate_frame(&self.negotiated, buffer),
            Err(V4l2Error::Disconnected) => {
                let _ = self.stop_streaming_async().await;
                Err(V4l2Error::Disconnected)
            }
            Err(err) => Err(err),
        }
    }

    /// Apply the configured [`IdlePolicy`] when the last subscriber disconnects.
    ///
    /// - [`IdlePolicy::Stop`]: stops streaming (`STREAMOFF`) and drops the device fd.
    /// - [`IdlePolicy::KeepWarm`]: leaves the stream running for [`Self::drain_idle_frame`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] under [`IdlePolicy::Stop`].
    pub fn enter_idle(&mut self) -> Result<(), V4l2Error> {
        match self.config.idle_policy {
            IdlePolicy::Stop => self.stop_streaming(),
            IdlePolicy::KeepWarm => Ok(()),
        }
    }

    /// Asynchronously apply the configured [`IdlePolicy`], stopping streams off-thread under
    /// [`IdlePolicy::Stop`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or the blocking task under
    /// [`IdlePolicy::Stop`].
    pub(crate) async fn enter_idle_async(&mut self) -> Result<(), V4l2Error> {
        match self.config.idle_policy {
            IdlePolicy::Stop => self.stop_streaming_async().await,
            IdlePolicy::KeepWarm => Ok(()),
        }
    }

    /// Dequeue and re-queue one frame without copying pixel bytes while keeping the stream warm.
    ///
    /// On [`V4l2Error::Disconnected`], immediately stops and drops the stream off the async
    /// executor thread so no fd leaks.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::NotStreaming`] if the stream is stopped, or any stream error.
    pub async fn drain_idle_frame(&mut self) -> Result<(), V4l2Error> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(V4l2Error::NotStreaming);
        };
        match stream.drain_one().await {
            Ok(()) => Ok(()),
            Err(V4l2Error::Disconnected) => {
                let _ = self.stop_streaming_async().await;
                Err(V4l2Error::Disconnected)
            }
            Err(err) => Err(err),
        }
    }

    /// Explicitly stop streaming (`STREAMOFF`) and drop the underlying descriptor.
    ///
    /// Idempotent when already stopped.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`].
    pub fn stop_streaming(&mut self) -> Result<(), V4l2Error> {
        if let Some(stream) = self.stream.take() {
            stream.stop()?;
        }
        Ok(())
    }

    /// Asynchronously stop streaming (`STREAMOFF`) and drop the underlying descriptor on Tokio's
    /// blocking pool.
    ///
    /// Idempotent when already stopped.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or the blocking task.
    pub(crate) async fn stop_streaming_async(&mut self) -> Result<(), V4l2Error> {
        let Some(stream) = self.stream.take() else {
            return Ok(());
        };
        finish_blocking(tokio::task::spawn_blocking(move || stream.stop()).await)
    }

    /// Consume the camera handle, stopping streaming and closing any open descriptor cleanly.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`].
    pub fn close(mut self) -> Result<(), V4l2Error> {
        self.stop_streaming()
    }

    /// Consume the camera handle, stopping streaming and closing any open descriptor on Tokio's
    /// blocking pool.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or the blocking task.
    pub(crate) async fn close_async(mut self) -> Result<(), V4l2Error> {
        self.stop_streaming_async().await
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::thread::ThreadId;

    use super::*;
    use crate::transport::v4l2::bus::{
        FormatDesc, FourCc, FrameInterval, FrameSizeDesc, Quantization, V4L2_CAP_STREAMING,
        V4L2_CAP_VIDEO_CAPTURE, V4l2Buffer,
    };

    #[derive(Default)]
    struct ThreadState {
        threads: Vec<ThreadId>,
        control_value: i32,
        open_err: Option<V4l2Error>,
        get_ctrl_err: Option<V4l2Error>,
        set_ctrl_err: Option<V4l2Error>,
        panic_on_get_ctrl: bool,
        next_frame_err: Option<V4l2Error>,
        drain_err: Option<V4l2Error>,
        stop_count: usize,
    }

    #[derive(Clone)]
    struct ThreadCheckBus {
        info: V4l2DeviceInfo,
        state: Arc<Mutex<ThreadState>>,
    }

    impl ThreadCheckBus {
        fn new() -> Self {
            Self {
                info: V4l2DeviceInfo {
                    path: PathBuf::from("/dev/video0"),
                    driver: "uvcvideo".into(),
                    card: "ThreadCheck".into(),
                    bus_info: "usb-0000:00:14.0-1".into(),
                    device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                    vendor_id: Some(0x046d),
                    product_id: Some(0x085e),
                    serial: None,
                    usb_port: Some("1-1".into()),
                    node_index: Some(0),
                },
                state: Arc::default(),
            }
        }

        fn record(&self) {
            self.state
                .lock()
                .unwrap()
                .threads
                .push(std::thread::current().id());
        }

        fn take_threads(&self) -> Vec<ThreadId> {
            std::mem::take(&mut self.state.lock().unwrap().threads)
        }

        fn get_control(&self) -> Result<i32, V4l2Error> {
            let mut state = self.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            let should_panic = state.panic_on_get_ctrl;
            let err = state.get_ctrl_err.take();
            let value = state.control_value;
            drop(state);
            assert!(!should_panic, "simulated blocking panic");
            match err {
                Some(err) => Err(err),
                None => Ok(value),
            }
        }

        fn set_control(&self, value: i32) -> Result<(), V4l2Error> {
            let mut state = self.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            if let Some(err) = state.set_ctrl_err.take() {
                Err(err)
            } else {
                state.control_value = value;
                Ok(())
            }
        }
    }

    struct ThreadCheckDevice(ThreadCheckBus);
    struct ThreadCheckStream(ThreadCheckBus);

    impl V4l2Bus for ThreadCheckBus {
        type Device = ThreadCheckDevice;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            self.record();
            Ok(vec![self.info.clone()])
        }

        fn open(&self, _path: &Path) -> Result<Self::Device, V4l2Error> {
            let mut state = self.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            if let Some(err) = state.open_err.take() {
                return Err(err);
            }
            drop(state);
            Ok(ThreadCheckDevice(self.clone()))
        }
    }

    impl V4l2Device for ThreadCheckDevice {
        type Stream = ThreadCheckStream;

        fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
            self.0.record();
            Ok(vec![FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: vec![FrameSizeDesc {
                    width: 640,
                    height: 480,
                    intervals: vec![FrameInterval {
                        numerator: 1,
                        denominator: 30,
                    }],
                }],
            }])
        }

        fn set_format(
            &mut self, fourcc: FourCc, width: u32, height: u32,
        ) -> Result<NegotiatedFormat, V4l2Error> {
            self.0.record();
            Ok(NegotiatedFormat {
                fourcc,
                width,
                height,
                bytes_per_line: 0,
                size_image: 1024,
                quantization: Quantization::Full,
                interval: None,
            })
        }

        fn set_frame_interval(
            &mut self, interval: FrameInterval,
        ) -> Result<FrameInterval, V4l2Error> {
            self.0.record();
            Ok(interval)
        }

        fn start_stream(self, _buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            self.0.record();
            Ok(ThreadCheckStream(self.0))
        }

        fn get_control(&self, _id: u32) -> Result<i32, V4l2Error> {
            self.0.get_control()
        }

        fn set_control(&mut self, _id: u32, value: i32) -> Result<(), V4l2Error> {
            self.0.set_control(value)
        }
    }

    impl V4l2Stream for ThreadCheckStream {
        fn next_frame(&mut self) -> impl Future<Output = Result<V4l2Buffer, V4l2Error>> + Send {
            let err = self.0.state.lock().unwrap().next_frame_err.take();
            std::future::ready(match err {
                Some(err) => Err(err),
                None => Ok(V4l2Buffer {
                    bytes: Arc::from([0xff, 0xd8, 0xff, 0xd9].as_slice()),
                    sequence: 1,
                    timestamp_us: 10,
                }),
            })
        }

        fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send {
            let err = self.0.state.lock().unwrap().drain_err.take();
            std::future::ready(err.map_or(Ok(()), Err))
        }

        fn get_control(&self, _id: u32) -> Result<i32, V4l2Error> {
            self.0.get_control()
        }

        fn set_control(&mut self, _id: u32, value: i32) -> Result<(), V4l2Error> {
            self.0.set_control(value)
        }

        fn stop(self) -> Result<(), V4l2Error> {
            let mut state = self.0.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            state.stop_count += 1;
            Ok(())
        }
    }

    fn assert_all_off_thread(threads: &[ThreadId], runtime_thread: ThreadId) {
        assert_ne!(threads, [] as [ThreadId; 0]);
        assert!(threads.iter().all(|id| *id != runtime_thread));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_v4l2_operations_run_off_runtime_thread() {
        let runtime_thread = std::thread::current().id();
        let bus = ThreadCheckBus::new();

        // open_async runs off-thread.
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open_async");
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // Streaming set_control_async / get_control_async run off-thread.
        cam.set_control_async(1, 42).await.expect("set streaming");
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        assert_eq!(cam.get_control_async(1).await.expect("get streaming"), 42);
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // enter_idle_async under Stop stops streaming off-thread; idempotent stop returns Ok(()).
        cam.enter_idle_async().await.expect("enter idle stop");
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        cam.stop_streaming_async().await.expect("already stopped");
        assert_eq!(bus.take_threads(), [] as [ThreadId; 0]);

        // Stopped get_control_async / set_control_async run off-thread.
        cam.set_control_async(1, 99).await.expect("set stopped");
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        assert_eq!(cam.get_control_async(1).await.expect("get stopped"), 99);
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        bus.state.lock().unwrap().open_err = Some(V4l2Error::Busy);
        assert_eq!(cam.get_control_async(1).await, Err(V4l2Error::Busy));
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        bus.state.lock().unwrap().open_err = Some(V4l2Error::Busy);
        assert_eq!(cam.set_control_async(1, 5).await, Err(V4l2Error::Busy));
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // next_frame reopens off-thread and returns the frame.
        let _frame = cam.next_frame().await.expect("reopen frame");
        assert!(cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // drain_idle_frame Ok and Disconnected (off-thread stop).
        cam.drain_idle_frame().await.expect("drain ok");
        bus.state.lock().unwrap().drain_err = Some(V4l2Error::Disconnected);
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // next_frame Disconnected stops off-thread.
        let _frame = cam.next_frame().await.expect("reopen frame 2");
        bus.take_threads();
        bus.state.lock().unwrap().next_frame_err = Some(V4l2Error::Disconnected);
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // Streaming Disconnected during get_control_async / set_control_async clears stream.
        let _frame = cam.next_frame().await.expect("reopen frame 3");
        bus.take_threads();
        bus.state.lock().unwrap().get_ctrl_err = Some(V4l2Error::Disconnected);
        assert_eq!(cam.get_control_async(1).await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        let _frame = cam.next_frame().await.expect("reopen frame 4");
        bus.take_threads();
        bus.state.lock().unwrap().set_ctrl_err = Some(V4l2Error::Disconnected);
        assert_eq!(
            cam.set_control_async(1, 7).await,
            Err(V4l2Error::Disconnected)
        );
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // Panicking blocking task maps JoinError -> Io(Other) and leaves stream cleared.
        let _frame = cam.next_frame().await.expect("reopen frame 5");
        bus.take_threads();
        bus.state.lock().unwrap().panic_on_get_ctrl = true;
        assert_eq!(
            cam.get_control_async(1).await,
            Err(V4l2Error::Io(io::ErrorKind::Other))
        );
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        bus.state.lock().unwrap().panic_on_get_ctrl = false;

        // close_async stops active stream off-thread.
        let _frame = cam.next_frame().await.expect("reopen frame 6");
        bus.take_threads();
        cam.close_async().await.expect("close_async");
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // enter_idle_async under KeepWarm leaves stream running.
        let warm_cfg = V4l2CameraConfig {
            idle_policy: IdlePolicy::KeepWarm,
            ..V4l2CameraConfig::default()
        };
        let mut warm = V4l2Camera::open_async(bus.clone(), warm_cfg)
            .await
            .expect("open warm");
        bus.take_threads();
        warm.enter_idle_async().await.expect("keep warm");
        assert!(warm.is_streaming());
        assert_eq!(bus.take_threads(), [] as [ThreadId; 0]);
        warm.close_async().await.expect("close warm");
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        assert_eq!(bus.state.lock().unwrap().stop_count, 7);
    }
}
