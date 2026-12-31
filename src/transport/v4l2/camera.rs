//! High-level portable V4L2 camera lifecycle over any [`V4l2Bus`].
//!
//! Coordinates device selection, mode/FPS negotiation, graceful `VIDIOC_S_PARM` tolerance,
//! idle streaming policies (`Stop` vs `KeepWarm`), bounded frame validation, and clean stream
//! teardown (`STREAMOFF` + fd drop) on `ENODEV` disconnect so hot-replug never leaks descriptors.
//!
//! References:
//! - [Linux V4L2 Streaming I/O (`VIDIOC_REQBUFS`, `VIDIOC_STREAMON`, `VIDIOC_STREAMOFF`)](https://docs.kernel.org/userspace-api/media/v4l/mmap.html)

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use super::V4l2Error;
use super::bus::{
    IdlePolicy, NegotiatedFormat, PixelFormatPreference, RawV4l2Frame, StreamKind, V4l2Bus,
    V4l2Device, V4l2DeviceInfo, V4l2Stream,
};
use super::controls::{STANDARD_CONTROL_IDS, V4l2ControlTable};
use super::negotiate::{
    NegotiateRequest, NegotiatedPlan, negotiate_mode, validate_frame, validate_negotiated_format,
};
use super::select::{SelectFilter, select_device_and_open, select_info_and_open};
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

enum ControlTarget<'a, D: V4l2Device> {
    Active(&'a mut D::Stream),
    Transient(&'a mut D),
}

/// Borrowed V4L2 control handle bound either to the active stream or to one transient
/// identity-verified device handle opened for the duration of a batched async control call.
pub(crate) struct ControlBatch<'a, D: V4l2Device> {
    target: ControlTarget<'a, D>,
}

impl<D: V4l2Device> ControlBatch<'_, D> {
    /// Read the current integer value of V4L2 control `id`.
    ///
    /// # Errors
    ///
    /// Propagates any [`V4l2Error`] returned by the underlying stream or device.
    pub(crate) fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        match &self.target {
            ControlTarget::Active(stream) => stream.get_control(id),
            ControlTarget::Transient(device) => device.get_control(id),
        }
    }

    /// Write a new integer value for V4L2 control `id`.
    ///
    /// # Errors
    ///
    /// Propagates any [`V4l2Error`] returned by the underlying stream or device.
    pub(crate) fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        match &mut self.target {
            ControlTarget::Active(stream) => stream.set_control(id, value),
            ControlTarget::Transient(device) => device.set_control(id, value),
        }
    }
}

enum PendingControlTarget<B: V4l2Bus> {
    Active(<B::Device as V4l2Device>::Stream),
    Stopped(Box<(B, V4l2CameraConfig, V4l2DeviceInfo)>),
}

type ReopenOutcome<S> = Result<(V4l2DeviceInfo, NegotiatedFormat, V4l2ControlTable, S), V4l2Error>;
type StreamControlOutcome<S> = (Option<S>, Result<(), V4l2Error>);

#[derive(Clone, Copy)]
enum StopCause {
    Explicit,
    Disconnected,
}

enum StreamState<S> {
    Stopped,
    Active(S),
    Stopping {
        handle: tokio::task::JoinHandle<Result<(), V4l2Error>>,
        cause: StopCause,
    },
    Reopening(tokio::task::JoinHandle<ReopenOutcome<S>>),
    Controlling(tokio::task::JoinHandle<StreamControlOutcome<S>>),
}

#[derive(Clone, Copy)]
enum SettleMode {
    Operational,
    OwnControl,
    Stop,
}

/// High-level V4L2 camera session managing selection, format negotiation, streaming, and cleanup.
pub struct V4l2Camera<B: V4l2Bus> {
    bus: B,
    config: V4l2CameraConfig,
    info: V4l2DeviceInfo,
    plan: NegotiatedPlan,
    negotiated: NegotiatedFormat,
    controls: V4l2ControlTable,
    state: StreamState<<B::Device as V4l2Device>::Stream>,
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

fn open_verified_selected<B: V4l2Bus>(
    bus: &B, config: &V4l2CameraConfig, info: &V4l2DeviceInfo,
) -> Result<(V4l2DeviceInfo, B::Device), V4l2Error> {
    let (selected_info, device) = select_info_and_open(bus, &config.filter).map_err(|err| {
        if err == V4l2Error::NoDevice {
            V4l2Error::Disconnected
        } else {
            err
        }
    })?;
    let same_serial = match (&info.serial, &selected_info.serial) {
        (Some(original), Some(current)) => original.constant_time_eq(current),
        (None, None) => true,
        _ => false,
    };
    if !same_serial
        || info.usb_port != selected_info.usb_port
        || info.vendor_id != selected_info.vendor_id
        || info.product_id != selected_info.product_id
        || info.bus_info != selected_info.bus_info
    {
        return Err(V4l2Error::Disconnected);
    }
    Ok((selected_info, device))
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
        let (selected, device) = select_device_and_open(&bus, &config.filter)?;
        let request = NegotiateRequest {
            requested_dims: config.requested_dims,
            requested_fps: config.requested_fps,
            preferred_format: config.preferred_format,
            mjpeg_enabled: config.mjpeg_enabled,
            stream_kind: config.filter.stream,
        };
        let plan = negotiate_mode(&selected.formats, &request)?;
        let units = extension_units_for(&bus, &selected.info.path, config.presets)?;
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
            state: StreamState::Active(stream),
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
        matches!(self.state, StreamState::Active(_))
    }

    /// Standard V4L2/UVC controls discovered on this capture node during `open`.
    #[must_use]
    pub const fn controls(&self) -> &V4l2ControlTable {
        &self.controls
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
    /// the stream on [`V4l2Error::Disconnected`]. Returns [`V4l2Error::Busy`] when an async
    /// blocking transition is still in flight.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, busy in-flight transition, or I/O failure.
    pub fn get_control(&mut self, id: u32) -> Result<i32, V4l2Error> {
        match &self.state {
            StreamState::Active(stream) => {
                let result = stream.get_control(id);
                self.finish_stream_control(result)
            }
            StreamState::Stopped => {
                open_verified(&self.bus, &self.config, &self.info)?.get_control(id)
            }
            StreamState::Stopping { .. }
            | StreamState::Reopening(_)
            | StreamState::Controlling(_) => Err(V4l2Error::Busy),
        }
    }

    /// Write a new integer value for V4L2 control `id`.
    ///
    /// Routes through the active stream when streaming, or re-verifies device identity and opens a
    /// transient device handle when stopped under [`IdlePolicy::Stop`]. Immediately stops and drops
    /// the stream on [`V4l2Error::Disconnected`]. Returns [`V4l2Error::Busy`] when an async
    /// blocking transition is still in flight.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, busy in-flight transition, or I/O failure.
    pub fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        match &mut self.state {
            StreamState::Active(stream) => {
                let result = stream.set_control(id, value);
                self.finish_stream_control(result)
            }
            StreamState::Stopped => {
                open_verified(&self.bus, &self.config, &self.info)?.set_control(id, value)
            }
            StreamState::Stopping { .. }
            | StreamState::Reopening(_)
            | StreamState::Controlling(_) => Err(V4l2Error::Busy),
        }
    }

    /// Apply the configured [`IdlePolicy`] when the last subscriber disconnects.
    ///
    /// - [`IdlePolicy::Stop`]: stops streaming (`STREAMOFF`) and drops the device fd.
    /// - [`IdlePolicy::KeepWarm`]: leaves the stream running for [`Self::drain_idle_frame`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] (or [`V4l2Error::Busy`] if an async
    /// transition is in flight) under [`IdlePolicy::Stop`].
    pub fn enter_idle(&mut self) -> Result<(), V4l2Error> {
        match self.config.idle_policy {
            IdlePolicy::Stop => self.stop_streaming(),
            IdlePolicy::KeepWarm => Ok(()),
        }
    }

    /// Explicitly stop streaming (`STREAMOFF`) and drop the underlying descriptor.
    ///
    /// Idempotent when already stopped. Returns [`V4l2Error::Busy`] if an async transition is
    /// still in flight.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or [`V4l2Error::Busy`].
    pub fn stop_streaming(&mut self) -> Result<(), V4l2Error> {
        match std::mem::replace(&mut self.state, StreamState::Stopped) {
            StreamState::Stopped => Ok(()),
            StreamState::Active(stream) => stream.stop(),
            in_flight => {
                self.state = in_flight;
                Err(V4l2Error::Busy)
            }
        }
    }

    /// Consume the camera handle, stopping streaming and closing any open descriptor cleanly.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or [`V4l2Error::Busy`].
    pub fn close(mut self) -> Result<(), V4l2Error> {
        self.stop_streaming()
    }
}

impl<B: V4l2Bus + Clone + 'static> V4l2Camera<B>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    /// Asynchronously open a V4L2 camera by offloading [`Self::open`] onto Tokio's blocking pool.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] if validation, selection, negotiation, format configuration, stream
    /// startup, or the blocking task fails.
    pub(crate) async fn open_async(bus: B, config: V4l2CameraConfig) -> Result<Self, V4l2Error> {
        super::finish_blocking(crate::spawn_blocking_in_span(move || Self::open(bus, config)).await)
    }

    fn clone_reopen_context(&self) -> (B, V4l2CameraConfig, V4l2DeviceInfo) {
        (self.bus.clone(), self.config.clone(), self.info.clone())
    }

    /// Wait in place for any in-flight blocking transition (`Stopping`, `Reopening`, or
    /// `Controlling`) to finish before updating `self.state`.
    ///
    /// `mode` selects how terminal errors are surfaced:
    /// - [`SettleMode::Operational`]: preserves `Disconnected` across teardown and suppresses
    ///   per-control errors (other than `Worker`/`Disconnected`) from a cancelled control call.
    /// - [`SettleMode::OwnControl`]: surfaces the owning control task's error verbatim.
    /// - [`SettleMode::Stop`]: suppresses non-`Worker` reopen failures and disconnect preservation
    ///   so explicit shutdown returns the real `stream.stop()` outcome (or `Ok(())`).
    async fn settle_in_flight(&mut self, mode: SettleMode) -> Result<(), V4l2Error> {
        match &mut self.state {
            StreamState::Stopped | StreamState::Active(_) => Ok(()),
            StreamState::Stopping { handle, cause } => {
                let joined = (&mut *handle).await;
                let preserve_disconnect = matches!(cause, StopCause::Disconnected)
                    && matches!(mode, SettleMode::Operational);
                self.state = StreamState::Stopped;
                match super::finish_blocking(joined) {
                    Err(V4l2Error::Worker) => Err(V4l2Error::Worker),
                    _ if preserve_disconnect => Err(V4l2Error::Disconnected),
                    other => other,
                }
            }
            StreamState::Reopening(handle) => {
                let joined = (&mut *handle).await;
                match super::finish_blocking(joined) {
                    Ok((info, negotiated, controls, stream)) => {
                        self.info = info;
                        self.negotiated = negotiated;
                        self.controls = controls;
                        self.state = StreamState::Active(stream);
                        Ok(())
                    }
                    Err(err) => {
                        self.state = StreamState::Stopped;
                        if matches!(mode, SettleMode::Stop) && err != V4l2Error::Worker {
                            Ok(())
                        } else {
                            Err(err)
                        }
                    }
                }
            }
            StreamState::Controlling(handle) => {
                let (stream, result) = match (&mut *handle).await {
                    Ok(outcome) => outcome,
                    Err(_) => (None, Err(V4l2Error::Worker)),
                };
                self.state = stream.map_or(StreamState::Stopped, StreamState::Active);
                match result {
                    Err(err)
                        if matches!(mode, SettleMode::OwnControl)
                            || err == V4l2Error::Worker
                            || (err == V4l2Error::Disconnected
                                && matches!(mode, SettleMode::Operational)) =>
                    {
                        Err(err)
                    }
                    Ok(()) | Err(_) => Ok(()),
                }
            }
        }
    }

    /// Asynchronously run one or more V4L2 control operations on Tokio's blocking pool while
    /// reusing either the active stream or a single transient identity-verified device handle.
    ///
    /// Settles any in-flight transition first and stores the control task handle inside
    /// `self.state` while awaiting (whether active or stopped) so cancellation never detaches a
    /// blocking task or destroys an active stream. On [`V4l2Error::Disconnected`], an active
    /// stream is stopped and dropped before returning.
    ///
    /// # Errors
    ///
    /// Returns any [`V4l2Error`] returned by `op`, device verification/open, or blocking worker
    /// execution.
    pub(crate) async fn batch_controls_async<T: Send + 'static>(
        &mut self,
        op: impl FnOnce(&mut ControlBatch<'_, B::Device>) -> Result<T, V4l2Error> + Send + 'static,
    ) -> Result<T, V4l2Error> {
        self.settle_in_flight(SettleMode::Operational).await?;
        let target = if let StreamState::Active(stream) =
            std::mem::replace(&mut self.state, StreamState::Stopped)
        {
            PendingControlTarget::Active(stream)
        } else {
            PendingControlTarget::Stopped(Box::new(self.clone_reopen_context()))
        };
        let slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let worker_slot = Arc::clone(&slot);
        let handle = crate::spawn_blocking_in_span(move || {
            let (stream, outcome) = match target {
                PendingControlTarget::Active(mut stream) => {
                    let mut batch = ControlBatch {
                        target: ControlTarget::Active(&mut stream),
                    };
                    let outcome = op(&mut batch);
                    let stream = if matches!(outcome, Err(V4l2Error::Disconnected)) {
                        let _ = stream.stop();
                        None
                    } else {
                        Some(stream)
                    };
                    (stream, outcome)
                }
                PendingControlTarget::Stopped(reopen) => {
                    let (bus, config, info) = *reopen;
                    let outcome = match open_verified(&bus, &config, &info) {
                        Ok(mut device) => {
                            let mut batch = ControlBatch {
                                target: ControlTarget::Transient(&mut device),
                            };
                            op(&mut batch)
                        }
                        Err(err) => Err(err),
                    };
                    (None, outcome)
                }
            };
            let result = match outcome {
                Ok(value) => {
                    *worker_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
                    Ok(())
                }
                Err(err) => Err(err),
            };
            (stream, result)
        });
        self.state = StreamState::Controlling(handle);
        self.settle_in_flight(SettleMode::OwnControl).await?;
        slot.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(V4l2Error::Worker)
    }

    /// Asynchronously read the current integer value of V4L2 control `id` on the blocking pool.
    ///
    /// Settles any in-flight transition first and stores the control task handle inside
    /// `self.state` while awaiting (whether active or stopped) so cancellation never detaches a
    /// blocking task or destroys an active stream.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, worker failure, or I/O failure.
    #[cfg(test)]
    async fn get_control_async(&mut self, id: u32) -> Result<i32, V4l2Error> {
        self.batch_controls_async(move |batch| batch.get_control(id))
            .await
    }

    /// Asynchronously write a new integer value for V4L2 control `id` on the blocking pool.
    ///
    /// Settles any in-flight transition first and stores the control task handle inside
    /// `self.state` while awaiting (whether active or stopped) so cancellation never detaches a
    /// blocking task or destroys an active stream.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when the control is absent or another [`V4l2Error`] on
    /// disconnect, permission error, worker failure, or I/O failure.
    #[cfg(test)]
    async fn set_control_async(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        self.batch_controls_async(move |batch| batch.set_control(id, value))
            .await
    }

    /// Fetch and validate the next frame from the camera.
    ///
    /// If streaming was previously stopped under [`IdlePolicy::Stop`], this transparently reopens
    /// the device and restarts streaming on Tokio's blocking pool before reading. Any in-flight
    /// transition is awaited in place so cancellation never detaches handles or races a reopen
    /// against `stream.stop()`. On [`V4l2Error::Disconnected`], the active stream is stopped and
    /// dropped off the async executor thread.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] on disconnect, worker failure, I/O error, or invalid/oversized frame.
    pub async fn next_frame(&mut self) -> Result<RawV4l2Frame, V4l2Error> {
        let outcome = loop {
            match &mut self.state {
                StreamState::Active(active) => break active.next_frame().await,
                StreamState::Reopening(_)
                | StreamState::Stopping { .. }
                | StreamState::Controlling(_) => {
                    self.settle_in_flight(SettleMode::Operational).await?;
                }
                StreamState::Stopped => {
                    let (bus, config, info) = self.clone_reopen_context();
                    let plan = self.plan;
                    self.state = StreamState::Reopening(crate::spawn_blocking_in_span(move || {
                        let (selected_info, device) = open_verified_selected(&bus, &config, &info)?;
                        let units = extension_units_for(&bus, &selected_info.path, config.presets)?;
                        let (negotiated, controls, active) = start_opened_stream(
                            device,
                            plan,
                            config.filter.stream,
                            config.buffer_count,
                            &selected_info,
                            &units,
                            config.presets,
                        )?;
                        Ok((selected_info, negotiated, controls, active))
                    }));
                }
            }
        };
        match outcome {
            Ok(buffer) => validate_frame(&self.negotiated, buffer),
            Err(V4l2Error::Disconnected) => self
                .stop_streaming_with_cause(StopCause::Disconnected)
                .await
                .and(Err(V4l2Error::Disconnected)),
            Err(err) => Err(err),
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
    /// Settles any in-flight blocking transition first. On [`V4l2Error::Disconnected`], stops and
    /// drops the stream off the async executor thread so no fd leaks.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::NotStreaming`] if the stream is stopped, or any stream error.
    pub async fn drain_idle_frame(&mut self) -> Result<(), V4l2Error> {
        self.settle_in_flight(SettleMode::Operational).await?;
        let StreamState::Active(stream) = &mut self.state else {
            return Err(V4l2Error::NotStreaming);
        };
        match stream.drain_one().await {
            Ok(()) => Ok(()),
            Err(V4l2Error::Disconnected) => {
                self.stop_streaming_with_cause(StopCause::Disconnected)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn stop_streaming_with_cause(&mut self, cause: StopCause) -> Result<(), V4l2Error> {
        let mode = match cause {
            StopCause::Disconnected => SettleMode::Operational,
            StopCause::Explicit => SettleMode::Stop,
        };
        self.settle_in_flight(mode).await?;
        if let StreamState::Active(stream) =
            std::mem::replace(&mut self.state, StreamState::Stopped)
        {
            self.state = StreamState::Stopping {
                handle: crate::spawn_blocking_in_span(move || stream.stop()),
                cause,
            };
            return self.settle_in_flight(mode).await;
        }
        Ok(())
    }

    /// Asynchronously stop streaming (`STREAMOFF`) and drop the underlying descriptor on Tokio's
    /// blocking pool.
    ///
    /// Cancelling this future leaves the stop task handle stored in `self.state`; subsequent
    /// calls resume awaiting that same task and surface its error.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`] or the blocking task.
    pub(crate) async fn stop_streaming_async(&mut self) -> Result<(), V4l2Error> {
        self.stop_streaming_with_cause(StopCause::Explicit).await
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

    struct Gate {
        entered: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    }

    impl Gate {
        fn pair() -> (
            Self,
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            (
                Self {
                    entered: entered_tx,
                    release: release_rx,
                },
                entered_rx,
                release_tx,
            )
        }

        fn wait(self) {
            let _ = self.entered.send(());
            let _ = self.release.blocking_recv();
        }
    }

    fn poll_once<F: Future>(fut: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        fut.poll(&mut cx)
    }

    async fn cancel_at_gate<F: Future>(fut: F, entered_rx: tokio::sync::oneshot::Receiver<()>) {
        let mut fut = std::pin::pin!(fut);
        assert!(poll_once(fut.as_mut()).is_pending());
        entered_rx.await.expect("gate entered");
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PanicAt {
        Open,
        GetControl,
        Stop,
    }

    #[derive(Default)]
    struct ThreadState {
        threads: Vec<ThreadId>,
        control_value: i32,
        open_count: usize,
        query_formats_count: usize,
        query_pixel_formats_count: usize,
        open_err: Option<V4l2Error>,
        open_gate: Option<Gate>,
        get_ctrl_err: Option<V4l2Error>,
        get_ctrl_gate: Option<Gate>,
        set_ctrl_err: Option<V4l2Error>,
        panic_at: Option<PanicAt>,
        next_frame_err: Option<V4l2Error>,
        drain_err: Option<V4l2Error>,
        stop_err: Option<V4l2Error>,
        stop_gate: Option<Gate>,
        stop_finished: bool,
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
            let gate = state.get_ctrl_gate.take();
            let should_panic = state.panic_at == Some(PanicAt::GetControl);
            let err = state.get_ctrl_err.take();
            let value = state.control_value;
            drop(state);
            if let Some(gate) = gate {
                gate.wait();
            }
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
            state.open_count += 1;
            let gate = state.open_gate.take();
            let should_panic = state.panic_at == Some(PanicAt::Open);
            let err = state.open_err.take();
            drop(state);
            if let Some(gate) = gate {
                gate.wait();
            }
            assert!(!should_panic, "simulated open panic");
            if let Some(err) = err {
                return Err(err);
            }
            Ok(ThreadCheckDevice(self.clone()))
        }
    }

    impl V4l2Device for ThreadCheckDevice {
        type Stream = ThreadCheckStream;

        fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
            let mut state = self.0.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            state.query_formats_count += 1;
            drop(state);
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

        fn query_pixel_formats(&self) -> Result<Vec<FourCc>, V4l2Error> {
            let mut state = self.0.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            state.query_pixel_formats_count += 1;
            Ok(vec![FourCc::MJPG])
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
            let gate = self.0.state.lock().unwrap().stop_gate.take();
            if let Some(gate) = gate {
                gate.wait();
            }
            let mut state = self.0.state.lock().unwrap();
            state.threads.push(std::thread::current().id());
            state.stop_count += 1;
            state.stop_finished = true;
            let should_panic = state.panic_at == Some(PanicAt::Stop);
            let err = state.stop_err.take();
            drop(state);
            assert!(!should_panic, "simulated stop panic");
            err.map_or(Ok(()), Err)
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

        // Panicking blocking task maps JoinError -> Worker and leaves stream cleared.
        let panicked = tokio::task::spawn_blocking(|| -> Result<(), V4l2Error> {
            panic!("simulated finish_blocking panic");
        })
        .await;
        assert_eq!(
            super::super::finish_blocking(panicked),
            Err(V4l2Error::Worker)
        );
        let _frame = cam.next_frame().await.expect("reopen frame 5");
        bus.take_threads();
        bus.state.lock().unwrap().panic_at = Some(PanicAt::GetControl);
        assert_eq!(cam.get_control_async(1).await, Err(V4l2Error::Worker));
        assert!(!cam.is_streaming());
        assert_all_off_thread(&bus.take_threads(), runtime_thread);
        bus.state.lock().unwrap().panic_at = None;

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

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_enter_idle_async_keeps_stop_in_flight_until_complete() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");

        // Cancel during stop and verify error propagation through subsequent stop_streaming_async.
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.stop_gate = Some(gate);
            state.stop_err = Some(V4l2Error::Busy);
            state.stop_finished = false;
        }
        let opens_before = bus.state.lock().unwrap().open_count;
        cancel_at_gate(cam.enter_idle_async(), entered_rx).await;
        assert_eq!(cam.get_control(1), Err(V4l2Error::Busy));
        assert_eq!(cam.set_control(1, 2), Err(V4l2Error::Busy));
        assert_eq!(cam.stop_streaming(), Err(V4l2Error::Busy));
        {
            let mut frame_fut = std::pin::pin!(cam.next_frame());
            assert!(poll_once(frame_fut.as_mut()).is_pending());
        }
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before);
        {
            let mut stop_fut = std::pin::pin!(cam.stop_streaming_async());
            assert!(poll_once(stop_fut.as_mut()).is_pending());
        }
        assert!(!bus.state.lock().unwrap().stop_finished);
        release_tx.send(()).expect("release stop");
        assert_eq!(cam.stop_streaming_async().await, Err(V4l2Error::Busy));
        assert!(bus.state.lock().unwrap().stop_finished);
        assert!(!cam.is_streaming());

        // Cancel during stop then call next_frame: waits for stop before reopening.
        let _ = cam.next_frame().await.expect("reopen after stop");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.stop_gate = Some(gate);
            state.stop_finished = false;
        }
        cancel_at_gate(cam.enter_idle_async(), entered_rx).await;
        let waiter = async {
            release_tx.send(()).expect("release stop 2");
        };
        let (frame, ()) = tokio::join!(cam.next_frame(), waiter);
        let _frame = frame.expect("reopen after cancelled stop");
        assert!(bus.state.lock().unwrap().stop_finished);
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_get_control_async_restores_active_stream() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");
        cam.set_control_async(1, 77).await.expect("seed control");
        let opens_before = bus.state.lock().unwrap().open_count;

        let (gate, entered_rx, release_tx) = Gate::pair();
        bus.state.lock().unwrap().get_ctrl_gate = Some(gate);
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        assert_eq!(cam.get_control(1), Err(V4l2Error::Busy));
        assert_eq!(cam.set_control(1, 2), Err(V4l2Error::Busy));
        assert_eq!(cam.stop_streaming(), Err(V4l2Error::Busy));
        release_tx.send(()).expect("release control");
        let _frame = cam.next_frame().await.expect("frame after control");
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before);
        assert!(cam.is_streaming());
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_next_frame_mid_reopen_reuses_in_flight_reopen() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");
        cam.enter_idle_async().await.expect("stop");

        // Cancel reopen then resume with next_frame: no duplicate open occurs.
        let opens_before = bus.state.lock().unwrap().open_count;
        let (gate, entered_rx, release_tx) = Gate::pair();
        bus.state.lock().unwrap().open_gate = Some(gate);
        cancel_at_gate(cam.next_frame(), entered_rx).await;
        assert_eq!(cam.get_control(1), Err(V4l2Error::Busy));
        assert_eq!(cam.set_control(1, 2), Err(V4l2Error::Busy));
        assert_eq!(cam.stop_streaming(), Err(V4l2Error::Busy));
        {
            let mut frame_fut = std::pin::pin!(cam.next_frame());
            assert!(poll_once(frame_fut.as_mut()).is_pending());
        }
        let opens_during = bus.state.lock().unwrap().open_count;
        assert_eq!(opens_during, opens_before + 1);
        release_tx.send(()).expect("release reopen");
        let _frame = cam.next_frame().await.expect("reopened frame");
        // select_info_and_open opens once and reuses the matched handle.
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before + 1);
        cam.enter_idle_async().await.expect("stop again");

        // Cancel reopen then call stop_streaming_async when reopen fails: transitions cleanly to Stopped.
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.open_gate = Some(gate);
            state.open_err = Some(V4l2Error::Disconnected);
        }
        cancel_at_gate(cam.next_frame(), entered_rx).await;
        release_tx.send(()).expect("release failing reopen");
        cam.stop_streaming_async()
            .await
            .expect("stop after failed reopen");
        assert!(!cam.is_streaming());
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settle_propagates_stop_and_stopped_control_faults() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");

        // Cancelled enter_idle_async whose stop() returns Io: next_frame and get_control_async
        // propagate the error instead of swallowing it.
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.stop_gate = Some(gate);
            state.stop_err = Some(V4l2Error::Io(std::io::ErrorKind::BrokenPipe));
        }
        cancel_at_gate(cam.enter_idle_async(), entered_rx).await;
        release_tx.send(()).expect("release io stop");
        assert_eq!(
            cam.next_frame().await,
            Err(V4l2Error::Io(std::io::ErrorKind::BrokenPipe))
        );
        let _frame = cam.next_frame().await.expect("reopen after io stop");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.stop_gate = Some(gate);
            state.stop_err = Some(V4l2Error::Io(std::io::ErrorKind::BrokenPipe));
        }
        cancel_at_gate(cam.enter_idle_async(), entered_rx).await;
        release_tx.send(()).expect("release io stop 2");
        assert_eq!(
            cam.get_control_async(1).await,
            Err(V4l2Error::Io(std::io::ErrorKind::BrokenPipe))
        );

        // Cancelled enter_idle_async whose stop() panics propagates Worker.
        let _frame = cam.next_frame().await.expect("reopen for panic stop");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.stop_gate = Some(gate);
            state.panic_at = Some(PanicAt::Stop);
        }
        cancel_at_gate(cam.enter_idle_async(), entered_rx).await;
        release_tx.send(()).expect("release panic stop");
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Worker));
        bus.state.lock().unwrap().panic_at = None;

        // Cancelled get_control_async while Stopped stays tracked in StreamState::Controlling.
        assert!(!cam.is_streaming());
        let opens_before = bus.state.lock().unwrap().open_count;
        let (gate, entered_rx, release_tx) = Gate::pair();
        bus.state.lock().unwrap().open_gate = Some(gate);
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        assert_eq!(cam.get_control(1), Err(V4l2Error::Busy));
        assert_eq!(cam.set_control(1, 2), Err(V4l2Error::Busy));
        assert_eq!(cam.stop_streaming(), Err(V4l2Error::Busy));
        {
            let mut frame_fut = std::pin::pin!(cam.next_frame());
            assert!(poll_once(frame_fut.as_mut()).is_pending());
        }
        {
            let mut stop_fut = std::pin::pin!(cam.stop_streaming_async());
            assert!(poll_once(stop_fut.as_mut()).is_pending());
        }
        release_tx.send(()).expect("release stopped control");
        let _frame = cam.next_frame().await.expect("reopen after stopped ctrl");
        // 1 open from the stopped control + 1 open from next_frame reopen.
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before + 2);

        // Cancelled get_control_async while Stopped awaited directly by close_async.
        cam.enter_idle_async().await.expect("stop for close test");
        let opens_before = bus.state.lock().unwrap().open_count;
        let (gate, entered_rx, release_tx) = Gate::pair();
        bus.state.lock().unwrap().open_gate = Some(gate);
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        let release = async {
            release_tx.send(()).expect("release stopped ctrl for close");
        };
        let (closed, ()) = tokio::join!(cam.close_async(), release);
        closed.expect("close waits for stopped control");
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before + 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settle_propagates_controlling_and_reopen_faults() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");

        // Cancelled Controlling returning Unsupported is suppressed on next_frame and stream stays
        // active; Worker propagates to both drain_idle_frame and stop_streaming_async, while
        // Disconnected propagates to drain_idle_frame and is suppressed by stop_streaming_async.
        let opens_before = bus.state.lock().unwrap().open_count;
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.get_ctrl_gate = Some(gate);
            state.get_ctrl_err = Some(V4l2Error::Unsupported);
        }
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        release_tx.send(()).expect("release unsupported ctrl");
        let _frame = cam.next_frame().await.expect("stream restored");
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before);

        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.get_ctrl_gate = Some(gate);
            state.panic_at = Some(PanicAt::GetControl);
        }
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        release_tx.send(()).expect("release panicking ctrl");
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Worker));
        bus.state.lock().unwrap().panic_at = None;

        let _frame = cam.next_frame().await.expect("reopen after worker ctrl");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.get_ctrl_gate = Some(gate);
            state.get_ctrl_err = Some(V4l2Error::Disconnected);
        }
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        release_tx.send(()).expect("release disconnected ctrl");
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Disconnected));

        let _frame = cam.next_frame().await.expect("reopen after disconn ctrl");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.get_ctrl_gate = Some(gate);
            state.get_ctrl_err = Some(V4l2Error::Disconnected);
        }
        cancel_at_gate(cam.get_control_async(1), entered_rx).await;
        release_tx.send(()).expect("release disconnected ctrl 2");
        cam.stop_streaming_async()
            .await
            .expect("stop suppresses disconnected ctrl");

        // Cancelled next_frame mid-Reopening whose reopen panics propagates Worker on stop.
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.open_gate = Some(gate);
            state.panic_at = Some(PanicAt::Open);
        }
        cancel_at_gate(cam.next_frame(), entered_rx).await;
        release_tx.send(()).expect("release panicking reopen");
        assert_eq!(cam.stop_streaming_async().await, Err(V4l2Error::Worker));
        bus.state.lock().unwrap().panic_at = None;
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_drain_disconnect_preserves_disconnect_and_worker_faults() {
        let bus = ThreadCheckBus::new();

        // (a) Next drain_idle_frame returns Disconnected (not NotStreaming).
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open a");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.drain_err = Some(V4l2Error::Disconnected);
            state.stop_gate = Some(gate);
        }
        cancel_at_gate(cam.drain_idle_frame(), entered_rx).await;
        release_tx.send(()).expect("release drain stop a");
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        cam.close_async().await.expect("close a");

        // (b) close_async returns Ok(()) when stream.stop() succeeds.
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open b");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.drain_err = Some(V4l2Error::Disconnected);
            state.stop_gate = Some(gate);
        }
        cancel_at_gate(cam.drain_idle_frame(), entered_rx).await;
        release_tx.send(()).expect("release drain stop b");
        cam.close_async().await.expect("close b ok");

        // (c) Panicking stream.stop() during disconnect teardown returns Worker.
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open c");
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.drain_err = Some(V4l2Error::Disconnected);
            state.stop_gate = Some(gate);
            state.panic_at = Some(PanicAt::Stop);
        }
        cancel_at_gate(cam.drain_idle_frame(), entered_rx).await;
        release_tx.send(()).expect("release drain stop c");
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Worker));
        bus.state.lock().unwrap().panic_at = None;
        cam.close_async().await.expect("close c");
    }

    // Exercise the non-busy arms of `get_control`, `set_control`, `stop_streaming`, and
    // `next_frame` on `ThreadCheckBus` so this instantiation covers every arm on its own;
    // `llvm-cov` summarizes generic methods via max-per-instantiation rather than union.
    #[tokio::test(flavor = "current_thread")]
    async fn thread_check_bus_covers_sync_and_next_frame_error_arms() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");
        cam.set_control(1, 55).expect("sync set active");
        assert_eq!(cam.get_control(1).expect("sync get active"), 55);
        cam.stop_streaming().expect("sync stop active");
        cam.stop_streaming().expect("sync stop idempotent");
        cam.set_control(1, 66).expect("sync set stopped");
        assert_eq!(cam.get_control(1).expect("sync get stopped"), 66);
        bus.state.lock().unwrap().open_err = Some(V4l2Error::Busy);
        assert_eq!(cam.get_control(1), Err(V4l2Error::Busy));
        bus.state.lock().unwrap().open_err = Some(V4l2Error::Busy);
        assert_eq!(cam.set_control(1, 7), Err(V4l2Error::Busy));
        bus.state.lock().unwrap().get_ctrl_err = Some(V4l2Error::Unsupported);
        assert_eq!(cam.get_control_async(1).await, Err(V4l2Error::Unsupported));
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::NotStreaming));

        // Cancel a failing reopen, then resume with `next_frame` to surface the error via `?`.
        let (gate, entered_rx, release_tx) = Gate::pair();
        {
            let mut state = bus.state.lock().unwrap();
            state.open_gate = Some(gate);
            state.open_err = Some(V4l2Error::Disconnected);
        }
        cancel_at_gate(cam.next_frame(), entered_rx).await;
        release_tx.send(()).expect("release failing reopen");
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());

        // Non-disconnect stream error returns directly without stopping.
        let _frame = cam.next_frame().await.expect("reopen");
        bus.state.lock().unwrap().next_frame_err = Some(V4l2Error::Busy);
        assert_eq!(cam.next_frame().await, Err(V4l2Error::Busy));
        bus.state.lock().unwrap().drain_err = Some(V4l2Error::Busy);
        assert_eq!(cam.drain_idle_frame().await, Err(V4l2Error::Busy));
        assert!(cam.is_streaming());
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn batch_controls_async_reuses_single_idle_open_and_handles_active_faults() {
        let runtime_thread = std::thread::current().id();
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open");

        // Active-stream batching performs zero reopens and runs off the runtime thread.
        let opens_before = bus.state.lock().unwrap().open_count;
        bus.take_threads();
        let active_vals = cam
            .batch_controls_async(|batch| {
                batch.set_control(1, 11).expect("set 11");
                let first = batch.get_control(1).expect("get 11");
                batch.set_control(1, 22).expect("set 22");
                let second = batch.get_control(1).expect("get 22");
                Ok((first, second))
            })
            .await
            .expect("active batch");
        assert_eq!(active_vals, (11, 22));
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before);
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // Non-disconnect error propagates and preserves the active stream.
        bus.state.lock().unwrap().get_ctrl_err = Some(V4l2Error::Unsupported);
        let err = cam
            .batch_controls_async(|batch| {
                batch.set_control(1, 33).expect("set 33");
                batch.get_control(1)
            })
            .await;
        assert_eq!(err, Err(V4l2Error::Unsupported));
        assert!(cam.is_streaming());

        // Disconnect mid-batch stops and drops the active stream.
        let stops_before = bus.state.lock().unwrap().stop_count;
        bus.state.lock().unwrap().set_ctrl_err = Some(V4l2Error::Disconnected);
        let err = cam
            .batch_controls_async(|batch| {
                let _ = batch.get_control(1).expect("get before disconnect");
                batch.set_control(1, 44)
            })
            .await;
        assert_eq!(err, Err(V4l2Error::Disconnected));
        assert!(!cam.is_streaming());
        assert_eq!(bus.state.lock().unwrap().stop_count, stops_before + 1);

        // Idle multi-control batch opens the device once instead of once per control operation.
        let opens_before = bus.state.lock().unwrap().open_count;
        bus.take_threads();
        let idle_vals = cam
            .batch_controls_async(|batch| {
                batch.set_control(1, 55).expect("set 55");
                let first = batch.get_control(1).expect("get 55");
                batch.set_control(1, 66).expect("set 66");
                let second = batch.get_control(1).expect("get 66");
                Ok((first, second))
            })
            .await
            .expect("idle batch");
        assert_eq!(idle_vals, (55, 66));
        assert_eq!(bus.state.lock().unwrap().open_count, opens_before + 1);
        assert_all_off_thread(&bus.take_threads(), runtime_thread);

        // Idle batch error aborts cleanly without leaking handles.
        bus.state.lock().unwrap().set_ctrl_err = Some(V4l2Error::PermissionDenied);
        assert_eq!(
            cam.batch_controls_async(|batch| batch.set_control(1, 77))
                .await,
            Err(V4l2Error::PermissionDenied)
        );
        cam.close_async().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_and_idle_operations_avoid_redundant_opens_and_format_enumeration() {
        let bus = ThreadCheckBus::new();
        let mut cam = V4l2Camera::open_async(bus.clone(), V4l2CameraConfig::default())
            .await
            .expect("open_async");
        {
            let state = bus.state.lock().unwrap();
            assert_eq!(state.open_count, 1);
            assert_eq!(state.query_formats_count, 1);
            assert_eq!(state.query_pixel_formats_count, 0);
        }

        cam.enter_idle_async().await.expect("enter idle");
        cam.set_control_async(1, 12).await.expect("idle set");
        assert_eq!(cam.get_control_async(1).await.expect("idle get"), 12);
        {
            let state = bus.state.lock().unwrap();
            assert_eq!(state.open_count, 3);
            assert_eq!(state.query_formats_count, 1);
            assert_eq!(state.query_pixel_formats_count, 2);
        }

        let _frame = cam.next_frame().await.expect("idle reopen");
        {
            let state = bus.state.lock().unwrap();
            assert_eq!(state.open_count, 4);
            assert_eq!(state.query_formats_count, 1);
            assert_eq!(state.query_pixel_formats_count, 3);
        }

        cam.close_async().await.expect("close");
    }
}
