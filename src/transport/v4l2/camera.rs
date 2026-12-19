//! High-level portable V4L2 camera lifecycle over any [`V4l2Bus`].
//!
//! Coordinates device selection, mode/FPS negotiation, graceful `VIDIOC_S_PARM` tolerance,
//! idle streaming policies (`Stop` vs `KeepWarm`), bounded frame validation, and clean stream
//! teardown (`STREAMOFF` + fd drop) on `ENODEV` disconnect so hot-replug never leaks descriptors.
//!
//! References:
//! - [Linux V4L2 Streaming I/O (`VIDIOC_REQBUFS`, `VIDIOC_STREAMON`, `VIDIOC_STREAMOFF`)](https://docs.kernel.org/userspace-api/media/v4l/mmap.html)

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

    fn open_verified_selected(&self) -> Result<(SelectedDevice, B::Device), V4l2Error> {
        let selected = select_device(&self.bus, &self.config.filter).map_err(|err| {
            if err == V4l2Error::NoDevice {
                V4l2Error::Disconnected
            } else {
                err
            }
        })?;
        let same_serial = match (&self.info.serial, &selected.info.serial) {
            (Some(original), Some(current)) => original.constant_time_eq(current),
            (None, None) => true,
            _ => false,
        };
        if !same_serial
            || self.info.usb_port != selected.info.usb_port
            || self.info.vendor_id != selected.info.vendor_id
            || self.info.product_id != selected.info.product_id
            || self.info.bus_info != selected.info.bus_info
        {
            return Err(V4l2Error::Disconnected);
        }
        let device = self.bus.open(&selected.info.path)?;
        Ok((selected, device))
    }

    fn open_verified(&self) -> Result<B::Device, V4l2Error> {
        self.open_verified_selected().map(|(_, device)| device)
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
            self.open_verified()?.get_control(id)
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
            self.open_verified()?.set_control(id, value)
        }
    }

    /// Fetch and validate the next frame from the camera.
    ///
    /// If streaming was previously stopped under [`IdlePolicy::Stop`], this transparently reopens
    /// the device and restarts streaming before reading. On [`V4l2Error::Disconnected`], the
    /// active stream is immediately stopped and dropped so the underlying file descriptor is never
    /// leaked across hot-replug.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error`] on disconnect, I/O error, or invalid/oversized frame.
    pub async fn next_frame(&mut self) -> Result<RawV4l2Frame, V4l2Error> {
        let stream = if let Some(ref mut active) = self.stream {
            active
        } else {
            let (selected, device) = self.open_verified_selected()?;
            let units = extension_units_for(&self.bus, &selected.info.path, self.config.presets)?;
            let (negotiated, controls, active) = start_opened_stream(
                device,
                self.plan,
                self.config.filter.stream,
                self.config.buffer_count,
                &selected.info,
                &units,
                self.config.presets,
            )?;
            self.negotiated = negotiated;
            self.controls = controls;
            self.info = selected.info;
            self.stream.insert(active)
        };
        match stream.next_frame().await {
            Ok(buffer) => validate_frame(&self.negotiated, buffer),
            Err(V4l2Error::Disconnected) => {
                let _ = self.stop_streaming();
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

    /// Dequeue and re-queue one frame without copying pixel bytes while keeping the stream warm.
    ///
    /// On [`V4l2Error::Disconnected`], immediately stops and drops the stream so no fd leaks.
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
                let _ = self.stop_streaming();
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

    /// Consume the camera handle, stopping streaming and closing any open descriptor cleanly.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by [`V4l2Stream::stop`].
    pub fn close(mut self) -> Result<(), V4l2Error> {
        self.stop_streaming()
    }
}
