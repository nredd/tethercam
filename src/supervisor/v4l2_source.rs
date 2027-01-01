//! V4L2 [`CameraSource`] and [`CameraSession`] adapter over any [`V4l2Bus`].
//!
//! Converts validated [`RawV4l2Frame`] payloads (`MJPG`, `YUYV`, `NV12`, `GREY`, `Y16 `) into
//! [`FramePayload`], honors `IdleStreaming::Stop` and `IdleStreaming::KeepWarm` in `park_idle`,
//! and guarantees `STREAMOFF` + descriptor drop on every session exit path.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract
//! - [Linux V4L2 Userspace API](https://docs.kernel.org/userspace-api/media/v4l/v4l2.html)

use std::future::Future;
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::actor::{OpenError, jpeg_payload_from_bytes};
use super::source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, ProbeSummary, SessionBody,
    SourceCapabilities,
};
use super::v4l2_control::{
    V4l2ImagingRaw, V4l2PresetStore, imaging_options, imaging_settings, imaging_status,
    pan_tilt_to_raw, plan_imaging_writes, ptz_capabilities, raw_to_pan_tilt, raw_to_zoom,
    zoom_to_raw,
};
use crate::config::{Config, IdleStreaming, V4l2IrEmitter, V4l2PixelFormat, V4l2StreamKind};
use crate::media::{ColorRange, FramePayload};
use crate::onvif::imaging::{ImagingError, ImagingOptions, ImagingSettings, ImagingStatus};
use crate::onvif::ptz::{
    PtzError, PtzMoveStatus, PtzPosition, PtzPreset, PtzSpeed, PtzStatus, PtzTranslation,
};
use crate::transport::v4l2::camera::ControlBatch;
use crate::transport::v4l2::{
    BrioFov, DEFAULT_BUFFER_COUNT, FourCc, IdlePolicy, IrEmitterMode, NegotiatedFormat,
    PixelFormatPreference, Quantization, RawV4l2Frame, SelectFilter, StreamKind, V4l2Bus,
    V4l2Camera, V4l2CameraConfig, V4l2ControlDesc, V4l2ControlTable, V4l2Device, V4l2Error,
    V4l2HardwarePresets, ctrl_id,
};

/// Build a [`V4l2CameraConfig`] from a validated runtime [`Config`].
#[must_use]
pub(crate) fn v4l2_camera_config(cfg: &Config) -> V4l2CameraConfig {
    V4l2CameraConfig {
        filter: v4l2_select_filter(cfg),
        requested_dims: cfg.camera.width.zip(cfg.camera.height),
        requested_fps: cfg.streams.frame_rate,
        preferred_format: match cfg.camera.pixel_format {
            V4l2PixelFormat::Auto => PixelFormatPreference::Auto,
            V4l2PixelFormat::Mjpeg => PixelFormatPreference::Mjpeg,
            V4l2PixelFormat::Yuyv => PixelFormatPreference::Yuyv,
            V4l2PixelFormat::Nv12 => PixelFormatPreference::Nv12,
            V4l2PixelFormat::Grey => PixelFormatPreference::Grey,
        },
        mjpeg_enabled: cfg.streams.mjpeg,
        idle_policy: if cfg.detect.enabled && cfg.detect.capture_when_idle {
            IdlePolicy::KeepWarm
        } else {
            match cfg.camera.idle_streaming {
                IdleStreaming::Stop => IdlePolicy::Stop,
                IdleStreaming::KeepWarm => IdlePolicy::KeepWarm,
            }
        },
        buffer_count: DEFAULT_BUFFER_COUNT,
        presets: V4l2HardwarePresets {
            fov: cfg.camera.fov_degrees.and_then(BrioFov::from_degrees),
            hdr: cfg.camera.hdr,
            ir_emitter: cfg.camera.ir_emitter.map(|mode| match mode {
                V4l2IrEmitter::Auto => IrEmitterMode::Auto,
                V4l2IrEmitter::On => IrEmitterMode::On,
                V4l2IrEmitter::Off => IrEmitterMode::Off,
            }),
        },
    }
}

/// Build a [`SelectFilter`] from a validated runtime [`Config`].
#[must_use]
pub(crate) fn v4l2_select_filter(cfg: &Config) -> SelectFilter {
    SelectFilter {
        vendor_id: cfg.camera.vendor_id_u16(),
        product_id: cfg.camera.product_id_u16(),
        serial: cfg.effective_camera_serial().cloned(),
        usb_port: cfg.camera.usb_port.clone(),
        device_path: cfg.camera.device_path.clone(),
        stream: match cfg.camera.stream {
            V4l2StreamKind::Rgb => StreamKind::Rgb,
            V4l2StreamKind::Ir => StreamKind::Ir,
        },
    }
}

/// Translate a [`V4l2Error`] encountered during discovery/open into a sanitized [`OpenError`].
#[must_use]
pub(crate) const fn map_open_error(err: &V4l2Error) -> OpenError {
    match err {
        V4l2Error::PermissionDenied => OpenError::Permission,
        V4l2Error::Busy => OpenError::Busy,
        V4l2Error::Disconnected => OpenError::Disconnected,
        V4l2Error::Ambiguous { .. } => OpenError::Ambiguous,
        V4l2Error::Worker => OpenError::Worker,
        V4l2Error::Io(_)
        | V4l2Error::NoDevice
        | V4l2Error::NoSupportedFormat
        | V4l2Error::UnsupportedFormat { .. }
        | V4l2Error::Unsupported
        | V4l2Error::InvalidFrame(_)
        | V4l2Error::FrameTooLarge { .. }
        | V4l2Error::InvalidSelector(_)
        | V4l2Error::NotStreaming => OpenError::Discovery,
    }
}

impl From<V4l2Error> for CameraError {
    fn from(err: V4l2Error) -> Self {
        map_camera_error(&err)
    }
}

/// Translate a [`V4l2Error`] encountered during an active session into a sanitized
/// [`CameraError`].
fn map_camera_error(err: &V4l2Error) -> CameraError {
    match err {
        V4l2Error::Disconnected => CameraError::Disconnected,
        V4l2Error::PermissionDenied => CameraError::Permission,
        V4l2Error::Busy => CameraError::Busy,
        V4l2Error::Io(io::ErrorKind::TimedOut) => CameraError::Timeout,
        V4l2Error::NoSupportedFormat
        | V4l2Error::UnsupportedFormat { .. }
        | V4l2Error::Unsupported
        | V4l2Error::InvalidFrame(_)
        | V4l2Error::FrameTooLarge { .. }
        | V4l2Error::InvalidSelector(_) => CameraError::Protocol("V4L2 format or frame error"),
        V4l2Error::Worker => CameraError::Transport("V4L2 worker failed"),
        V4l2Error::Io(_)
        | V4l2Error::NoDevice
        | V4l2Error::Ambiguous { .. }
        | V4l2Error::NotStreaming => CameraError::Transport("V4L2 transport error"),
    }
}

/// Convert a validated [`RawV4l2Frame`] into a [`FramePayload`].
///
/// `YUYV`/`NV12` carry the driver-negotiated quantization; monochrome formats are always full.
fn raw_frame_to_payload(frame: RawV4l2Frame) -> Result<FramePayload, CameraError> {
    let range = match frame.quantization {
        Quantization::Full => ColorRange::Full,
        Quantization::Limited => ColorRange::Limited,
    };
    match frame.fourcc {
        FourCc::MJPG => Ok(jpeg_payload_from_bytes(frame.bytes)),
        FourCc::YUYV => FramePayload::yuyv(frame.bytes, frame.width, frame.height, range)
            .map_err(|_| CameraError::Protocol("invalid V4L2 YUYV frame")),
        FourCc::NV12 => FramePayload::nv12(frame.bytes, frame.width, frame.height, range)
            .map_err(|_| CameraError::Protocol("invalid V4L2 NV12 frame")),
        FourCc::GREY => {
            FramePayload::grey8(frame.bytes, frame.width, frame.height, ColorRange::Full)
                .map_err(|_| CameraError::Protocol("invalid V4L2 GREY frame"))
        }
        FourCc::Y16 => FramePayload::y16(frame.bytes, frame.width, frame.height, ColorRange::Full)
            .map_err(|_| CameraError::Protocol("invalid V4L2 Y16 frame")),
        _ => Err(CameraError::Protocol("unsupported V4L2 pixel format")),
    }
}

/// Format a sanitized human-readable summary of a [`NegotiatedFormat`] (zero serials or paths).
fn format_negotiated(fmt: &NegotiatedFormat) -> String {
    match fmt.interval {
        Some(interval) if interval.is_valid() => {
            if interval.denominator.is_multiple_of(interval.numerator) {
                let fps = interval.denominator / interval.numerator;
                format!("{}x{} {} @ {fps}fps", fmt.width, fmt.height, fmt.fourcc)
            } else {
                format!(
                    "{}x{} {} @ {}/{}fps",
                    fmt.width, fmt.height, fmt.fourcc, interval.denominator, interval.numerator
                )
            }
        }
        _ => format!("{}x{} {}", fmt.width, fmt.height, fmt.fourcc),
    }
}

/// Adapts any [`V4l2Bus`] (`NativeV4l2Bus` on Linux or `SimV4l2Bus` everywhere) to
/// [`CameraSource`].
pub struct V4l2Source<B: V4l2Bus> {
    bus: B,
    config: V4l2CameraConfig,
}

impl<B: V4l2Bus> V4l2Source<B> {
    /// Wrap `bus` with explicit [`V4l2CameraConfig`].
    #[must_use]
    pub const fn new(bus: B, config: V4l2CameraConfig) -> Self {
        Self { bus, config }
    }

    /// Wrap `bus` using the `[camera]` and `[streams]` settings from `cfg`.
    #[must_use]
    pub fn from_config(bus: B, cfg: &Config) -> Self {
        Self::new(bus, v4l2_camera_config(cfg))
    }

    /// Borrow the underlying [`V4l2Bus`].
    #[must_use]
    pub const fn bus(&self) -> &B {
        &self.bus
    }
}

impl<B: V4l2Bus + Clone> V4l2Source<B> {
    /// Verify that a matching camera can open, negotiate, and start streaming, then close cleanly.
    ///
    /// # Errors
    /// Returns [`V4l2Error`] if selection, mode negotiation, format configuration, or stream startup
    /// fails.
    pub fn preflight(&self) -> Result<(), V4l2Error> {
        V4l2Camera::open(self.bus.clone(), self.config.clone())?.close()
    }
}

/// Active V4L2 [`CameraSession`] executing inside [`V4l2Source::run_session`].
pub struct V4l2Session<B: V4l2Bus> {
    camera: V4l2Camera<B>,
    presets: V4l2PresetStore,
}

impl<B: V4l2Bus> V4l2Session<B> {
    /// Wrap an opened [`V4l2Camera`] in an active session.
    #[must_use]
    pub const fn new(camera: V4l2Camera<B>) -> Self {
        Self {
            camera,
            presets: V4l2PresetStore::new(),
        }
    }

    /// Consume the session and return the underlying [`V4l2Camera`].
    #[must_use]
    pub fn into_camera(self) -> V4l2Camera<B> {
        self.camera
    }
}

fn ptz_descriptors(controls: &V4l2ControlTable) -> Option<[Option<V4l2ControlDesc>; 3]> {
    let caps = ptz_capabilities(controls)?;
    Some([
        caps.axes
            .pan_tilt
            .then(|| controls.get(ctrl_id::PAN_ABSOLUTE).copied())
            .flatten(),
        caps.axes
            .pan_tilt
            .then(|| controls.get(ctrl_id::TILT_ABSOLUTE).copied())
            .flatten(),
        caps.axes
            .zoom
            .then(|| controls.get(ctrl_id::ZOOM_ABSOLUTE).copied())
            .flatten(),
    ])
}

fn read_ptz_from_batch<D: V4l2Device>(
    batch: &ControlBatch<'_, D>, descs: [Option<V4l2ControlDesc>; 3],
) -> Result<Result<PtzPosition, PtzError>, V4l2Error> {
    let mappers: [fn(&V4l2ControlDesc, i32) -> f32; 3] =
        [raw_to_pan_tilt, raw_to_pan_tilt, raw_to_zoom];
    let mut values = [0.0_f32; 3];
    for ((slot, entry), map) in values.iter_mut().zip(descs).zip(mappers) {
        if let Some(desc) = entry {
            match batch.get_control(desc.id) {
                Ok(raw) => *slot = map(&desc, raw),
                Err(err) => return map_ptz_control_err(err),
            }
        }
    }
    let [pan, tilt, zoom] = values;
    Ok(Ok(PtzPosition { pan, tilt, zoom }))
}

fn write_ptz_to_batch<D: V4l2Device>(
    batch: &mut ControlBatch<'_, D>, descs: [Option<V4l2ControlDesc>; 3], position: PtzPosition,
) -> Result<(), V4l2Error> {
    let coords = [position.pan, position.tilt, position.zoom];
    let encoders: [fn(&V4l2ControlDesc, f32) -> i32; 3] =
        [pan_tilt_to_raw, pan_tilt_to_raw, zoom_to_raw];
    for ((entry, coord), encode) in descs.into_iter().zip(coords).zip(encoders) {
        if let Some(desc) = entry {
            batch.set_control(desc.id, encode(&desc, coord))?;
        }
    }
    Ok(())
}

fn map_ptz_control_err<T>(err: V4l2Error) -> Result<Result<T, PtzError>, V4l2Error> {
    match classify_control_error(err) {
        ControlFault::Unsupported => Ok(Err(PtzError::Unsupported)),
        ControlFault::Refused(msg) => Ok(Err(PtzError::Controller(msg))),
        ControlFault::Fatal(fatal) => Err(fatal),
    }
}

fn map_imaging_write_err(err: V4l2Error) -> Result<Result<(), ImagingError>, V4l2Error> {
    match classify_control_error(err) {
        ControlFault::Unsupported => Ok(Err(ImagingError::UnsupportedSetting {
            field: "ImagingSettings",
        })),
        ControlFault::Refused(msg) => Ok(Err(ImagingError::Controller(msg))),
        ControlFault::Fatal(fatal) => Err(fatal),
    }
}

impl<B: V4l2Bus + Clone + 'static> V4l2Session<B>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    async fn read_ptz_position(&mut self) -> Result<Result<PtzPosition, PtzError>, CameraError> {
        let Some(descs) = ptz_descriptors(self.camera.controls()) else {
            return Ok(Err(PtzError::Unsupported));
        };
        self.camera
            .batch_controls_async(move |batch| read_ptz_from_batch(batch, descs))
            .await
            .map_err(CameraError::from)
    }

    async fn write_ptz_position(
        &mut self, position: PtzPosition,
    ) -> Result<Result<(), PtzError>, CameraError> {
        let Some(descs) = ptz_descriptors(self.camera.controls()) else {
            return Ok(Err(PtzError::Unsupported));
        };
        if let Err(err) = position.validate() {
            return Ok(Err(err));
        }
        self.camera
            .batch_controls_async(
                move |batch| match write_ptz_to_batch(batch, descs, position) {
                    Ok(()) => Ok(Ok(())),
                    Err(err) => map_ptz_control_err(err),
                },
            )
            .await
            .map_err(CameraError::from)
    }
}

enum ControlFault {
    Unsupported,
    Refused(String),
    Fatal(V4l2Error),
}

fn classify_control_error(err: V4l2Error) -> ControlFault {
    match err {
        V4l2Error::Unsupported => ControlFault::Unsupported,
        V4l2Error::PermissionDenied
        | V4l2Error::Busy
        | V4l2Error::Io(io::ErrorKind::InvalidInput | io::ErrorKind::Other) => {
            ControlFault::Refused(err.to_string())
        }
        other => ControlFault::Fatal(other),
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

const IMAGING_CONTROL_IDS: [u32; 8] = [
    ctrl_id::BRIGHTNESS,
    ctrl_id::CONTRAST,
    ctrl_id::EXPOSURE_AUTO,
    ctrl_id::EXPOSURE_ABSOLUTE,
    ctrl_id::FOCUS_AUTO,
    ctrl_id::FOCUS_ABSOLUTE,
    ctrl_id::AUTO_WHITE_BALANCE,
    ctrl_id::POWER_LINE_FREQUENCY,
];

// Firmware may refuse reads on inactive or auto-mode controls (for example exposure time while
// auto exposure is active); fold refusals to `None` so status queries do not tear down the session.
fn read_optional_from_batch<D: V4l2Device>(
    batch: &ControlBatch<'_, D>, id: u32,
) -> Result<Option<i32>, V4l2Error> {
    match batch.get_control(id) {
        Ok(val) => Ok(Some(val)),
        Err(err) => match classify_control_error(err) {
            ControlFault::Unsupported | ControlFault::Refused(_) => Ok(None),
            ControlFault::Fatal(fatal) => Err(fatal),
        },
    }
}

async fn read_optional_ctrl_async<B: V4l2Bus + Clone + 'static>(
    camera: &mut V4l2Camera<B>, id: u32,
) -> Result<Option<i32>, CameraError>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    if !camera.controls().contains(id) {
        return Ok(None);
    }
    camera
        .batch_controls_async(move |batch| read_optional_from_batch(batch, id))
        .await
        .map_err(CameraError::from)
}

async fn read_imaging_raw_async<B: V4l2Bus + Clone + 'static>(
    camera: &mut V4l2Camera<B>,
) -> Result<V4l2ImagingRaw, CameraError>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    let present = IMAGING_CONTROL_IDS.map(|id| camera.controls().contains(id));
    if !present.contains(&true) {
        return Ok(V4l2ImagingRaw::default());
    }
    let [
        brightness,
        contrast,
        exposure_auto,
        exposure_absolute,
        focus_auto,
        focus_absolute,
        auto_white_balance,
        power_line_frequency,
    ] = camera
        .batch_controls_async(move |batch| {
            let mut values = [None; 8];
            for ((slot, id), has) in values.iter_mut().zip(IMAGING_CONTROL_IDS).zip(present) {
                if has {
                    *slot = read_optional_from_batch(batch, id)?;
                }
            }
            Ok(values)
        })
        .await
        .map_err(CameraError::from)?;
    Ok(V4l2ImagingRaw {
        brightness,
        contrast,
        exposure_auto,
        exposure_absolute,
        focus_auto,
        focus_absolute,
        auto_white_balance,
        power_line_frequency,
    })
}

fn validate_ptz_speed(speed: Option<PtzSpeed>) -> Result<(), PtzError> {
    if let Some(s) = speed {
        s.validate()?;
    }
    Ok(())
}

fn remove_v4l2_preset(
    controls: &V4l2ControlTable, presets: &mut V4l2PresetStore, preset_token: &str,
) -> Result<(), PtzError> {
    if ptz_capabilities(controls).is_some() {
        presets.remove_preset(preset_token)
    } else {
        Err(PtzError::Unsupported)
    }
}

impl<B: V4l2Bus + Clone + 'static> CameraSession for V4l2Session<B>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            live_view: true,
            still_capture: false,
            telemetry: false,
        }
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        let frame = self.camera.next_frame().await.map_err(CameraError::from)?;
        raw_frame_to_payload(frame)
    }

    async fn park_idle(&mut self) -> Result<(), CameraError> {
        match self.camera.idle_policy() {
            IdlePolicy::Stop => self
                .camera
                .enter_idle_async()
                .await
                .map_err(CameraError::from),
            IdlePolicy::KeepWarm => loop {
                let tick_start = tokio::time::Instant::now();
                self.camera
                    .drain_idle_frame()
                    .await
                    .map_err(CameraError::from)?;
                let frame_interval = self.camera.negotiated_format().interval;
                let delay = frame_interval.map_or(Duration::from_millis(100), |interval| {
                    Duration::from_secs(u64::from(interval.numerator)) / interval.denominator.max(1)
                });
                tokio::time::sleep_until(tick_start + delay.max(Duration::from_millis(1))).await;
            },
        }
    }

    fn probe_summary(&self) -> ProbeSummary {
        ProbeSummary {
            protocol_label: "V4L2 UVC",
            capabilities: self.capabilities(),
            battery: None,
            negotiated_format: Some(format_negotiated(self.camera.negotiated_format())),
        }
    }

    fn control_capabilities(&self) -> ControlCapabilities {
        let controls = self.camera.controls();
        ControlCapabilities {
            ptz: ptz_capabilities(controls),
            imaging: imaging_options(controls),
        }
    }

    fn imaging_options(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingOptions, ImagingError>, CameraError>> + Send
    {
        std::future::ready(Ok(imaging_options(self.camera.controls()).ok_or(
            ImagingError::UnsupportedSetting {
                field: "ImagingOptions",
            },
        )))
    }

    async fn imaging_settings(
        &mut self,
    ) -> Result<Result<ImagingSettings, ImagingError>, CameraError> {
        if imaging_options(self.camera.controls()).is_none() {
            return Ok(Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            }));
        }
        read_imaging_raw_async(&mut self.camera)
            .await
            .map(|raw| Ok(imaging_settings(self.camera.controls(), &raw)))
    }

    async fn set_imaging_settings(
        &mut self, settings: &ImagingSettings, _force_persistence: bool,
    ) -> Result<Result<(), ImagingError>, CameraError> {
        let writes = match plan_imaging_writes(self.camera.controls(), settings) {
            Ok(writes) => writes,
            Err(err) => return Ok(Err(err)),
        };
        if writes.is_empty() {
            return Ok(Ok(()));
        }
        self.camera
            .batch_controls_async(move |batch| {
                for (id, value) in writes {
                    if let Err(err) = batch.set_control(id, value) {
                        return map_imaging_write_err(err);
                    }
                }
                Ok(Ok(()))
            })
            .await
            .map_err(CameraError::from)
    }

    async fn imaging_status(&mut self) -> Result<Result<ImagingStatus, ImagingError>, CameraError> {
        if imaging_options(self.camera.controls()).is_none() {
            return Ok(Err(ImagingError::UnsupportedSetting { field: "Status" }));
        }
        read_optional_ctrl_async(&mut self.camera, ctrl_id::FOCUS_ABSOLUTE)
            .await
            .map(|focus_abs| Ok(imaging_status(self.camera.controls(), focus_abs)))
    }

    async fn ptz_status(&mut self) -> Result<Result<PtzStatus, PtzError>, CameraError> {
        self.read_ptz_position().await.map(|inner| {
            inner.map(|position| PtzStatus {
                position,
                pan_tilt_status: PtzMoveStatus::Idle,
                zoom_status: PtzMoveStatus::Idle,
                utc_time_secs: unix_now_secs(),
            })
        })
    }

    async fn ptz_absolute_move(
        &mut self, position: PtzPosition, speed: Option<PtzSpeed>,
    ) -> Result<Result<(), PtzError>, CameraError> {
        if let Err(err) = validate_ptz_speed(speed) {
            return Ok(Err(err));
        }
        self.write_ptz_position(position).await
    }

    async fn ptz_relative_move(
        &mut self, translation: PtzTranslation, speed: Option<PtzSpeed>,
    ) -> Result<Result<(), PtzError>, CameraError> {
        if let Err(err) = translation
            .validate()
            .and_then(|()| validate_ptz_speed(speed))
        {
            return Ok(Err(err));
        }
        let Some(descs) = ptz_descriptors(self.camera.controls()) else {
            return Ok(Err(PtzError::Unsupported));
        };
        self.camera
            .batch_controls_async(move |batch| {
                let cur = match read_ptz_from_batch(batch, descs)? {
                    Ok(pos) => pos,
                    Err(err) => return Ok(Err(err)),
                };
                let target = PtzPosition {
                    pan: (cur.pan + translation.pan).clamp(-1.0, 1.0),
                    tilt: (cur.tilt + translation.tilt).clamp(-1.0, 1.0),
                    zoom: (cur.zoom + translation.zoom).clamp(0.0, 1.0),
                };
                match write_ptz_to_batch(batch, descs, target) {
                    Ok(()) => Ok(Ok(())),
                    Err(err) => map_ptz_control_err(err),
                }
            })
            .await
            .map_err(CameraError::from)
    }

    fn ptz_stop(
        &mut self, _pan_tilt: bool, _zoom: bool,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        let outcome = if ptz_capabilities(self.camera.controls()).is_some() {
            Ok(())
        } else {
            Err(PtzError::Unsupported)
        };
        std::future::ready(Ok(outcome))
    }

    fn ptz_presets(
        &mut self,
    ) -> impl Future<Output = Result<Result<Vec<PtzPreset>, PtzError>, CameraError>> + Send {
        let outcome = if ptz_capabilities(self.camera.controls()).is_some() {
            Ok(self.presets.list())
        } else {
            Err(PtzError::Unsupported)
        };
        std::future::ready(Ok(outcome))
    }

    async fn ptz_set_preset(
        &mut self, name: Option<&str>, token: Option<&str>,
    ) -> Result<Result<String, PtzError>, CameraError> {
        if ptz_capabilities(self.camera.controls()).is_none() {
            return Ok(Err(PtzError::Unsupported));
        }
        if let Err(err) = V4l2PresetStore::validate_set_args(name, token) {
            return Ok(Err(err));
        }
        match self.read_ptz_position().await {
            Ok(Ok(pos)) => Ok(self.presets.set_preset(name, token, pos)),
            Ok(Err(err)) => Ok(Err(err)),
            Err(err) => Err(err),
        }
    }

    async fn ptz_goto_preset(
        &mut self, preset_token: &str, speed: Option<PtzSpeed>,
    ) -> Result<Result<(), PtzError>, CameraError> {
        if ptz_capabilities(self.camera.controls()).is_none() {
            return Ok(Err(PtzError::Unsupported));
        }
        if let Err(err) = validate_ptz_speed(speed) {
            return Ok(Err(err));
        }
        let target = match self.presets.goto_preset(preset_token) {
            Ok(pos) => pos,
            Err(err) => return Ok(Err(err)),
        };
        self.write_ptz_position(target).await
    }

    fn ptz_remove_preset(
        &mut self, preset_token: &str,
    ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
        std::future::ready(Ok(remove_v4l2_preset(
            self.camera.controls(),
            &mut self.presets,
            preset_token,
        )))
    }
}

impl<B: V4l2Bus + Clone + 'static> CameraSource for V4l2Source<B>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    type Camera = V4l2Camera<B>;
    type Session = V4l2Session<B>;

    async fn connect(&mut self) -> Result<Option<Self::Camera>, OpenError> {
        match V4l2Camera::open_async(self.bus.clone(), self.config.clone()).await {
            Ok(camera) => Ok(Some(camera)),
            Err(V4l2Error::NoDevice) => Ok(None),
            Err(V4l2Error::Ambiguous { count }) => {
                tracing::warn!(event = "v4l2_ambiguous_cameras", candidates = count);
                Err(OpenError::Ambiguous)
            }
            Err(err) => Err(map_open_error(&err)),
        }
    }

    async fn run_session<R: Send, Body: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, _clock: fn() -> Instant, body: Body,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let mut session = V4l2Session::new(camera);
        let outcome = body.run(&mut session).await;
        let mut camera = session.into_camera();
        let closed = camera.stop_streaming_async().await;
        let result = match outcome {
            Ok(value) => closed.map(|()| value).map_err(CameraError::from),
            Err(err) => Err(err),
        };
        (camera, result)
    }

    async fn release(&mut self, camera: Self::Camera) {
        let _ = camera.close_async().await;
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::config::CameraBackend;
    use crate::transport::v4l2::{FrameInterval, SimV4l2Bus, V4l2Buffer};

    struct FetchAndPark;
    impl<S: CameraSession> SessionBody<S, (ProbeSummary, FramePayload)> for FetchAndPark {
        async fn run(self, session: &mut S) -> Result<(ProbeSummary, FramePayload), CameraError> {
            assert_eq!(
                session.capabilities(),
                SourceCapabilities {
                    live_view: true,
                    still_capture: false,
                    telemetry: false
                }
            );
            assert!(session.telemetry().is_none());
            session.wait_ready().await.expect("wait_ready");
            assert!(!session.poll_events().await.expect("poll_events"));
            assert!(matches!(
                session.capture_still().await,
                Err(CameraError::StillUnsupported)
            ));
            let summary = session.probe_summary();
            let frame = session.next_frame().await.expect("next_frame");
            session.park_idle().await.expect("park_idle");
            Ok((summary, frame))
        }
    }

    struct FetchNext;
    impl<S: CameraSession> SessionBody<S, FramePayload> for FetchNext {
        async fn run(self, session: &mut S) -> Result<FramePayload, CameraError> {
            session.next_frame().await
        }
    }

    struct KeepWarmDisconnect;
    impl<S: CameraSession> SessionBody<S, ()> for KeepWarmDisconnect {
        async fn run(self, session: &mut S) -> Result<(), CameraError> {
            session.park_idle().await
        }
    }

    struct OutcomeBody {
        start_stream: bool,
        outcome: Result<(), CameraError>,
    }
    impl<S: CameraSession> SessionBody<S, ()> for OutcomeBody {
        async fn run(self, session: &mut S) -> Result<(), CameraError> {
            if self.start_stream {
                let _ = session.next_frame().await.expect("frame");
            }
            self.outcome
        }
    }

    #[test]
    fn config_mapping_and_error_translators_cover_all_variants() {
        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.camera.vendor_id = Some("046d".into());
        cfg.camera.product_id = Some("085e".into());
        cfg.camera.usb_port = Some("1-2".into());
        cfg.camera.width = Some(1280);
        cfg.camera.height = Some(720);
        cfg.streams.frame_rate = 30;
        for (cfg_fmt, expected) in [
            (V4l2PixelFormat::Auto, PixelFormatPreference::Auto),
            (V4l2PixelFormat::Mjpeg, PixelFormatPreference::Mjpeg),
            (V4l2PixelFormat::Yuyv, PixelFormatPreference::Yuyv),
            (V4l2PixelFormat::Nv12, PixelFormatPreference::Nv12),
            (V4l2PixelFormat::Grey, PixelFormatPreference::Grey),
        ] {
            cfg.camera.pixel_format = cfg_fmt;
            assert_eq!(v4l2_camera_config(&cfg).preferred_format, expected);
        }
        cfg.camera.stream = V4l2StreamKind::Ir;
        cfg.camera.idle_streaming = IdleStreaming::KeepWarm;
        cfg.camera.fov_degrees = Some(65);
        cfg.camera.hdr = Some(true);
        for (cfg_ir, expected) in [
            (V4l2IrEmitter::Auto, IrEmitterMode::Auto),
            (V4l2IrEmitter::On, IrEmitterMode::On),
            (V4l2IrEmitter::Off, IrEmitterMode::Off),
        ] {
            cfg.camera.ir_emitter = Some(cfg_ir);
            assert_eq!(v4l2_camera_config(&cfg).presets.ir_emitter, Some(expected));
        }
        let mapped = v4l2_camera_config(&cfg);
        assert_eq!(mapped.filter.stream, StreamKind::Ir);
        assert_eq!(mapped.idle_policy, IdlePolicy::KeepWarm);
        assert_eq!(mapped.requested_dims, Some((1280, 720)));
        assert_eq!(mapped.requested_fps, 30);
        assert_eq!(mapped.presets.fov, Some(BrioFov::Narrow65));
        assert_eq!(mapped.presets.hdr, Some(true));
        assert_eq!(mapped.presets.ir_emitter, Some(IrEmitterMode::Off));

        assert_eq!(
            map_open_error(&V4l2Error::PermissionDenied),
            OpenError::Permission
        );
        assert_eq!(map_open_error(&V4l2Error::Busy), OpenError::Busy);
        assert_eq!(
            map_open_error(&V4l2Error::Disconnected),
            OpenError::Disconnected
        );
        assert_eq!(
            map_open_error(&V4l2Error::Ambiguous { count: 2 }),
            OpenError::Ambiguous
        );
        assert_eq!(map_open_error(&V4l2Error::Worker), OpenError::Worker);
        assert_eq!(
            map_open_error(&V4l2Error::NoSupportedFormat),
            OpenError::Discovery
        );

        assert!(matches!(
            map_camera_error(&V4l2Error::Disconnected),
            CameraError::Disconnected
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::Worker),
            CameraError::Transport("V4L2 worker failed")
        ));
        assert!(matches!(
            classify_control_error(V4l2Error::Worker),
            ControlFault::Fatal(V4l2Error::Worker)
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::PermissionDenied),
            CameraError::Permission
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::Busy),
            CameraError::Busy
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::Io(io::ErrorKind::TimedOut)),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::InvalidFrame("bad")),
            CameraError::Protocol(_)
        ));
        assert!(matches!(
            map_camera_error(&V4l2Error::Io(io::ErrorKind::Other)),
            CameraError::Transport(_)
        ));
    }

    #[test]
    fn raw_payload_conversions_and_format_labels_cover_all_variants() {
        let mk_limited = |fourcc, bytes: Vec<u8>| RawV4l2Frame {
            fourcc,
            width: 4,
            height: 4,
            quantization: Quantization::Limited,
            bytes: Arc::from(bytes),
            sequence: 1,
            timestamp_us: 10,
        };
        assert!(matches!(
            raw_frame_to_payload(mk_limited(FourCc::YUYV, vec![0; 32])),
            Ok(FramePayload::Yuyv {
                range: ColorRange::Limited,
                ..
            })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk_limited(FourCc::NV12, vec![0; 24])),
            Ok(FramePayload::Nv12 {
                range: ColorRange::Limited,
                ..
            })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk_limited(FourCc::GREY, vec![0; 16])),
            Ok(FramePayload::Grey8 {
                range: ColorRange::Full,
                ..
            })
        ));
        let mk = |fourcc, width, height, bytes: Vec<u8>| RawV4l2Frame {
            fourcc,
            width,
            height,
            quantization: Quantization::Full,
            bytes: Arc::from(bytes),
            sequence: 1,
            timestamp_us: 10,
        };
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::MJPG, 16, 16, vec![0xFF, 0xD8, 0xFF, 0xD9])),
            Ok(FramePayload::Jpeg { .. })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::YUYV, 4, 4, vec![0; 32])),
            Ok(FramePayload::Yuyv { .. })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::NV12, 4, 4, vec![0; 24])),
            Ok(FramePayload::Nv12 { .. })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::GREY, 4, 4, vec![0; 16])),
            Ok(FramePayload::Grey8 { .. })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::Y16, 4, 4, vec![0; 32])),
            Ok(FramePayload::Y16 { .. })
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::YUYV, 4, 4, vec![0; 3])),
            Err(CameraError::Protocol(_))
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::NV12, 4, 4, vec![0; 3])),
            Err(CameraError::Protocol(_))
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::GREY, 4, 4, vec![0; 3])),
            Err(CameraError::Protocol(_))
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::Y16, 4, 4, vec![0; 3])),
            Err(CameraError::Protocol(_))
        ));
        assert!(matches!(
            raw_frame_to_payload(mk(FourCc::new(*b"H264"), 4, 4, vec![0; 4])),
            Err(CameraError::Protocol(_))
        ));

        let mut nf = NegotiatedFormat {
            fourcc: FourCc::MJPG,
            width: 1280,
            height: 720,
            bytes_per_line: 0,
            size_image: 100,
            quantization: Quantization::Full,
            interval: FrameInterval::new(1, 30),
        };
        assert_eq!(format_negotiated(&nf), "1280x720 MJPG @ 30fps");
        nf.interval = FrameInterval::new(1001, 30_000);
        assert_eq!(format_negotiated(&nf), "1280x720 MJPG @ 30000/1001fps");
        nf.interval = None;
        assert_eq!(format_negotiated(&nf), "1280x720 MJPG");
    }

    #[tokio::test]
    async fn limited_range_padded_yuyv_session_frame_is_repacked_and_tagged_limited() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let path = Path::new("/dev/video0");
        bus.set_format_override(
            path,
            Some(NegotiatedFormat {
                fourcc: FourCc::YUYV,
                width: 4,
                height: 2,
                bytes_per_line: 12,
                size_image: 24,
                quantization: Quantization::Limited,
                interval: None,
            }),
        );
        let mut padded = Vec::new();
        for row in 0u8..2 {
            padded.extend([row; 8]);
            padded.extend([0xEE; 4]);
        }
        bus.push_frame_result(
            path,
            Ok(V4l2Buffer {
                bytes: Arc::from(padded),
                sequence: 1,
                timestamp_us: 1,
            }),
        );
        let mut src = V4l2Source::new(bus, V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("camera");
        let (cam, res) = src.run_session(cam, Instant::now, FetchNext).await;
        src.release(cam).await;
        let expected = FramePayload::yuyv(
            Arc::from([0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1]),
            4,
            2,
            ColorRange::Limited,
        )
        .expect("expected payload");
        assert_eq!(res.expect("frame"), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn source_lifecycle_idle_policies_and_error_precedence_work() {
        use tracing::instrument::WithSubscriber as _;

        // Absent device returns Ok(None).
        let empty = SimV4l2Bus::new();
        let mut empty_src = V4l2Source::new(empty, V4l2CameraConfig::default());
        assert!(empty_src.connect().await.expect("connect").is_none());
        empty_src.pause(Duration::from_millis(5)).await;

        // Ambiguous devices log a warning and return OpenError::Ambiguous.
        let multi = SimV4l2Bus::brio_4k_usb2();
        multi.add_brio_4k_usb2(4, "1-3", "BRIO-SYNTH-0009");
        let mut multi_src = V4l2Source::new(multi, V4l2CameraConfig::default());
        let logs = crate::supervisor::testing::LogCapture::new();
        let ambiguous = multi_src.connect().with_subscriber(logs.dispatch()).await;
        assert_eq!(ambiguous.err(), Some(OpenError::Ambiguous));
        assert!(logs.text().contains("v4l2_ambiguous_cameras"));

        // Other open errors map cleanly.
        let busy_bus = SimV4l2Bus::brio_4k_usb2();
        busy_bus.set_open_error(Path::new("/dev/video0"), Some(V4l2Error::Busy));
        let mut busy_src = V4l2Source::new(busy_bus, V4l2CameraConfig::default());
        assert_eq!(busy_src.connect().await.err(), Some(OpenError::Busy));

        // Stop idle policy stops stream and closes cleanly on exit.
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.camera.idle_streaming = IdleStreaming::Stop;
        let mut src = V4l2Source::from_config(bus.clone(), &cfg);
        assert_eq!(src.bus().open_handles(), 0);
        let cam = src.connect().await.expect("connect").expect("camera");
        let (cam, res) = src.run_session(cam, Instant::now, FetchAndPark).await;
        let (summary, payload) = res.expect("session ok");
        assert_eq!(summary.protocol_label, "V4L2 UVC");
        assert!(
            summary
                .negotiated_format
                .as_deref()
                .is_some_and(|s| s.contains("MJPG"))
        );
        assert!(matches!(payload, FramePayload::Jpeg { .. }));
        assert!(!cam.is_streaming());
        src.release(cam).await;
        assert_eq!(bus.open_handles(), 0);

        // KeepWarm idle policy drains until disconnect, then drops descriptors immediately.
        let warm_bus = SimV4l2Bus::brio_4k_usb2();
        warm_bus.push_drain_result(Path::new("/dev/video0"), Ok(()));
        warm_bus.push_drain_result(Path::new("/dev/video0"), Err(V4l2Error::Disconnected));
        cfg.camera.idle_streaming = IdleStreaming::KeepWarm;
        let mut warm_src = V4l2Source::from_config(warm_bus.clone(), &cfg);
        let cam = warm_src.connect().await.expect("connect").expect("camera");
        let (cam, res) = warm_src
            .run_session(cam, Instant::now, KeepWarmDisconnect)
            .await;
        assert!(matches!(res, Err(CameraError::Disconnected)));
        warm_src.release(cam).await;
        assert_eq!(warm_bus.open_handles(), 0);

        // Frame read error propagates through `next_frame`.
        let drop_bus = SimV4l2Bus::brio_4k_usb2();
        drop_bus.push_frame_result(Path::new("/dev/video0"), Err(V4l2Error::Disconnected));
        let mut drop_src = V4l2Source::from_config(drop_bus.clone(), &cfg);
        let cam = drop_src.connect().await.expect("connect").expect("camera");
        let (cam, res) = drop_src.run_session(cam, Instant::now, FetchNext).await;
        assert!(matches!(res, Err(CameraError::Disconnected)));
        drop_src.release(cam).await;
        assert_eq!(drop_bus.open_handles(), 0);

        // Close error surfaces when body succeeds, while body error takes precedence over close
        // error. Exercise OutcomeBody across all combinations of body/close outcomes.
        for (start_stream, body_res, stop_err, expected_err) in [
            (false, Ok(()), None, None),
            (true, Ok(()), Some(V4l2Error::Busy), Some(CameraError::Busy)),
            (
                false,
                Err(CameraError::Timeout),
                None,
                Some(CameraError::Timeout),
            ),
            (
                true,
                Err(CameraError::Timeout),
                Some(V4l2Error::Busy),
                Some(CameraError::Timeout),
            ),
            (false, Ok(()), None, None),
        ] {
            let err_bus = SimV4l2Bus::brio_4k_usb2();
            if let Some(err) = stop_err {
                err_bus.set_stop_error(Path::new("/dev/video0"), Some(err));
            }
            let mut err_src = V4l2Source::from_config(err_bus.clone(), &cfg);
            let cam = err_src.connect().await.expect("connect").expect("camera");
            let (cam, res) = err_src
                .run_session(
                    cam,
                    Instant::now,
                    OutcomeBody {
                        start_stream,
                        outcome: body_res,
                    },
                )
                .await;
            let actual_err = res.err();
            assert_eq!(actual_err.is_some(), expected_err.is_some());
            if let Some(exp) = expected_err {
                assert_eq!(format!("{actual_err:?}"), format!("Some({exp:?})"));
            }
            err_src.release(cam).await;
            assert_eq!(err_bus.open_handles(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn preflight_and_keep_warm_pacing_cover_interval_and_fallback_paths() {
        let ok_bus = SimV4l2Bus::brio_4k_usb2();
        let ok_src =
            V4l2Source::from_config(ok_bus.clone(), &Config::unconfigured(CameraBackend::V4l2));
        ok_src.preflight().expect("preflight ok");
        assert_eq!(ok_bus.open_handles(), 0);

        let bad_src = V4l2Source::from_config(
            SimV4l2Bus::new(),
            &Config::unconfigured(CameraBackend::V4l2),
        );
        assert_eq!(bad_src.preflight(), Err(V4l2Error::NoDevice));

        // KeepWarm paces at the negotiated frame interval when present (`1/30` -> ~33 ms)
        // and falls back to 100 ms when `set_frame_interval` is unsupported (`interval = None`).
        for unsupported in [false, true] {
            let bus = SimV4l2Bus::brio_4k_usb2();
            bus.set_interval_unsupported(Path::new("/dev/video0"), unsupported);
            let mut cfg = Config::unconfigured(CameraBackend::V4l2);
            cfg.camera.idle_streaming = IdleStreaming::KeepWarm;
            let mut src = V4l2Source::from_config(bus.clone(), &cfg);
            let cam = src.connect().await.expect("connect").expect("camera");
            let mut session = V4l2Session::new(cam);
            assert!(
                tokio::time::timeout(Duration::from_millis(10), session.park_idle())
                    .await
                    .is_err()
            );
            assert_eq!(bus.drain_count(), 1);
            src.release(session.into_camera()).await;
            assert_eq!(bus.open_handles(), 0);
        }
    }

    #[tokio::test]
    async fn v4l2_session_imaging_controls_round_trip_and_validate() {
        use crate::onvif::imaging::{
            ExposureMode, FocusMode, PowerLineFrequency, WhiteBalanceMode,
        };

        let bus = SimV4l2Bus::brio_4k_usb3();
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        let caps = session.control_capabilities();
        assert!(caps.ptz.is_some());
        assert!(caps.imaging.is_some());
        assert!(session.imaging_options().await.expect("opts").is_ok());

        // 1. Default open is Auto for exposure & focus.
        let initial = session
            .imaging_settings()
            .await
            .expect("get settings")
            .expect("ok");
        assert_eq!(initial.exposure_mode, Some(ExposureMode::Auto));
        assert_eq!(initial.focus_mode, Some(FocusMode::Auto));
        assert_eq!(initial.power_line_hz, Some(PowerLineFrequency::Hz60));

        // Combined {Manual, value} write succeeds on first call because mode precedes value.
        session
            .set_imaging_settings(
                &ImagingSettings {
                    brightness: Some(100.0),
                    contrast: Some(0.0),
                    exposure_mode: Some(ExposureMode::Manual),
                    exposure_time_us: Some(10_000.0),
                    focus_mode: Some(FocusMode::Manual),
                    focus_position: Some(1.0),
                    white_balance_mode: Some(WhiteBalanceMode::Manual),
                    power_line_hz: Some(PowerLineFrequency::Hz50),
                },
                false,
            )
            .await
            .expect("set imaging")
            .expect("imaging ok");
        let updated = session
            .imaging_settings()
            .await
            .expect("get updated")
            .expect("ok");
        assert_eq!(updated.brightness, Some(100.0));
        assert_eq!(updated.contrast, Some(0.0));
        assert_eq!(updated.exposure_mode, Some(ExposureMode::Manual));
        assert_eq!(updated.exposure_time_us, Some(10_000.0));
        assert_eq!(updated.focus_mode, Some(FocusMode::Manual));
        assert_eq!(updated.focus_position, Some(1.0));
        assert_eq!(updated.white_balance_mode, Some(WhiteBalanceMode::Manual));
        assert_eq!(updated.power_line_hz, Some(PowerLineFrequency::Hz50));
        let img_status = session.imaging_status().await.expect("status").expect("ok");
        assert_eq!(img_status.focus_position, 1.0);

        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        brightness: Some(150.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await
                .expect("non-fatal"),
            Err(ImagingError::OutOfRange { .. })
        ));
        session
            .set_imaging_settings(&ImagingSettings::default(), false)
            .await
            .expect("empty settings")
            .expect("ok");
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_auto_to_manual_and_inactive_imaging_controls() {
        use crate::onvif::imaging::{ExposureMode, FocusMode};

        let bus = SimV4l2Bus::brio_4k_usb3();
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        // Writing inactive manual values while Auto returns non-fatal Controller.
        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        exposure_time_us: Some(10_000.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await
                .expect("non-fatal"),
            Err(ImagingError::Controller(_))
        ));
        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        focus_position: Some(0.5),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await
                .expect("non-fatal"),
            Err(ImagingError::Controller(_))
        ));

        // Combined {Manual, value} succeeds on first call; switching to Auto skips manual writes.
        session
            .set_imaging_settings(
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
                    exposure_time_us: Some(10_000.0),
                    focus_mode: Some(FocusMode::Manual),
                    focus_position: Some(1.0),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect("combined manual")
            .expect("ok");
        session
            .set_imaging_settings(
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Auto),
                    exposure_time_us: Some(5_000.0),
                    focus_mode: Some(FocusMode::Auto),
                    focus_position: Some(0.25),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect("set auto with values")
            .expect("auto ok");

        // Two-step Manual then manual value update succeeds cleanly.
        session
            .set_imaging_settings(
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
                    focus_mode: Some(FocusMode::Manual),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect("step 1 manual")
            .expect("ok");
        session
            .set_imaging_settings(
                &ImagingSettings {
                    exposure_time_us: Some(20_000.0),
                    focus_position: Some(0.5),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect("step 2 manual value")
            .expect("ok");
        let after_two_step = session
            .imaging_settings()
            .await
            .expect("get two-step")
            .expect("ok");
        assert_eq!(after_two_step.exposure_time_us, Some(20_000.0));
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ptz_controls_and_presets_work() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        let pos = PtzPosition::new(0.5, -0.5, 0.5).expect("pos");
        session
            .ptz_absolute_move(pos, Some(PtzSpeed::default()))
            .await
            .expect("abs move")
            .expect("ok");
        let preset_tok = session
            .ptz_set_preset(Some("Saved"), None)
            .await
            .expect("set preset")
            .expect("token");
        session
            .ptz_relative_move(PtzTranslation::new(0.5, 0.5, -0.25).expect("delta"), None)
            .await
            .expect("rel move")
            .expect("ok");
        let after_rel = session.ptz_status().await.expect("ptz status").expect("ok");
        assert_eq!(after_rel.position.pan, 1.0);
        assert_eq!(after_rel.position.tilt, 0.0);
        assert_eq!(after_rel.position.zoom, 0.25);

        session
            .ptz_goto_preset(&preset_tok, None)
            .await
            .expect("goto preset")
            .expect("ok");
        let after_goto = session.ptz_status().await.expect("ptz status").expect("ok");
        assert_eq!(after_goto.position, pos);
        assert_eq!(
            session
                .ptz_presets()
                .await
                .expect("presets")
                .expect("ok")
                .len(),
            1
        );
        session
            .ptz_stop(true, true)
            .await
            .expect("stop")
            .expect("ok");
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ptz_rejects_invalid_inputs() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        let pos = PtzPosition::new(0.5, -0.5, 0.5).expect("pos");
        let preset_tok = session
            .ptz_set_preset(Some("Saved"), None)
            .await
            .expect("set preset")
            .expect("token");

        for invalid_abs in [
            (
                PtzPosition {
                    pan: 2.0,
                    tilt: 0.0,
                    zoom: 0.0,
                },
                None,
            ),
            (
                pos,
                Some(PtzSpeed {
                    pan: 2.0,
                    tilt: 1.0,
                    zoom: 1.0,
                }),
            ),
        ] {
            assert!(matches!(
                session
                    .ptz_absolute_move(invalid_abs.0, invalid_abs.1)
                    .await
                    .expect("non-fatal"),
                Err(PtzError::OutOfRange { .. })
            ));
        }
        assert!(matches!(
            session
                .ptz_relative_move(
                    PtzTranslation {
                        pan: 2.0,
                        tilt: 0.0,
                        zoom: 0.0,
                    },
                    None
                )
                .await
                .expect("non-fatal"),
            Err(PtzError::OutOfRange { .. })
        ));
        assert!(matches!(
            session
                .ptz_set_preset(Some("   "), None)
                .await
                .expect("non-fatal"),
            Err(PtzError::InvalidPresetName)
        ));
        assert!(matches!(
            session
                .ptz_goto_preset("missing", None)
                .await
                .expect("non-fatal"),
            Err(PtzError::NoPreset)
        ));
        assert!(matches!(
            session
                .ptz_goto_preset(
                    &preset_tok,
                    Some(PtzSpeed {
                        pan: -0.1,
                        tilt: 1.0,
                        zoom: 1.0,
                    })
                )
                .await
                .expect("non-fatal"),
            Err(PtzError::OutOfRange { .. })
        ));
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_control_faults_map_fatal_and_non_fatal() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        let pos = PtzPosition::new(0.5, -0.5, 0.5).expect("pos");

        bus.set_set_control_error(path, Some(V4l2Error::Unsupported));
        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        brightness: Some(50.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await
                .expect("non-fatal"),
            Err(ImagingError::UnsupportedSetting { .. })
        ));
        assert_eq!(
            session
                .ptz_absolute_move(pos, None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        bus.set_set_control_error(path, None);

        for refusal in [
            V4l2Error::PermissionDenied,
            V4l2Error::Busy,
            V4l2Error::Io(io::ErrorKind::InvalidInput),
            V4l2Error::Io(io::ErrorKind::Other),
        ] {
            bus.set_set_control_error(path, Some(refusal));
            assert!(matches!(
                session
                    .set_imaging_settings(
                        &ImagingSettings {
                            brightness: Some(50.0),
                            ..ImagingSettings::default()
                        },
                        false,
                    )
                    .await
                    .expect("non-fatal controller"),
                Err(ImagingError::Controller(_))
            ));
            assert!(matches!(
                session
                    .ptz_absolute_move(pos, None)
                    .await
                    .expect("non-fatal controller"),
                Err(PtzError::Controller(_))
            ));
        }
        bus.set_set_control_error(path, None);

        for read_skip in [V4l2Error::Unsupported, V4l2Error::PermissionDenied] {
            bus.set_get_control_error(path, Some(read_skip));
            assert_eq!(
                session
                    .imaging_settings()
                    .await
                    .expect("ok")
                    .expect("settings")
                    .brightness,
                None
            );
            assert_eq!(
                session
                    .imaging_status()
                    .await
                    .expect("ok")
                    .expect("status")
                    .focus_position,
                0.0
            );
        }
        bus.set_get_control_error(path, Some(V4l2Error::Unsupported));
        assert_eq!(
            session.ptz_status().await.expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            session
                .ptz_set_preset(Some("X"), None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        bus.set_get_control_error(path, None);
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_transport_control_faults_are_fatal() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        let pos = PtzPosition::new(0.5, -0.5, 0.5).expect("pos");

        bus.set_get_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session.imaging_settings().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            session.imaging_status().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            session.ptz_status().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            session.ptz_set_preset(Some("X"), None).await,
            Err(CameraError::Disconnected)
        ));
        bus.set_get_control_error(path, None);

        bus.set_set_control_error(path, Some(V4l2Error::Io(io::ErrorKind::BrokenPipe)));
        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        brightness: Some(50.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await,
            Err(CameraError::Transport(_))
        ));
        assert!(matches!(
            session.ptz_absolute_move(pos, None).await,
            Err(CameraError::Transport(_))
        ));
        bus.set_set_control_error(path, None);

        bus.set_set_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        brightness: Some(50.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .await,
            Err(CameraError::Disconnected)
        ));
        bus.set_set_control_error(path, None);

        // Disconnected during streaming control cleared the stream handle cleanly.
        assert_eq!(bus.open_handles(), 0);
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_idle_set_imaging_distinguishes_open_from_control_faults() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        session.park_idle().await.expect("stop idle");
        assert!(!session.camera.is_streaming());
        assert_eq!(bus.open_handles(), 0);

        let brightness = ImagingSettings {
            brightness: Some(50.0),
            ..ImagingSettings::default()
        };

        // Idle `open_verified` failures propagate as fatal `CameraError`, never `ImagingError`.
        bus.set_open_error(path, Some(V4l2Error::Busy));
        assert!(matches!(
            session.set_imaging_settings(&brightness, false).await,
            Err(CameraError::Busy)
        ));
        bus.set_open_error(path, Some(V4l2Error::PermissionDenied));
        assert!(matches!(
            session.set_imaging_settings(&brightness, false).await,
            Err(CameraError::Permission)
        ));
        bus.set_open_error(path, None);

        // Per-control write refusals inside the idle batch remain non-fatal `ImagingError`.
        bus.set_set_control_error(path, Some(V4l2Error::PermissionDenied));
        assert!(matches!(
            session
                .set_imaging_settings(&brightness, false)
                .await
                .expect("non-fatal permission refusal"),
            Err(ImagingError::Controller(_))
        ));
        bus.set_set_control_error(path, Some(V4l2Error::Unsupported));
        assert!(matches!(
            session
                .set_imaging_settings(&brightness, false)
                .await
                .expect("non-fatal unsupported control"),
            Err(ImagingError::UnsupportedSetting { .. })
        ));

        // Fatal per-control errors inside the idle batch still propagate as fatal `CameraError`.
        bus.set_set_control_error(path, Some(V4l2Error::Io(io::ErrorKind::BrokenPipe)));
        assert!(matches!(
            session.set_imaging_settings(&brightness, false).await,
            Err(CameraError::Transport(_))
        ));
        bus.set_set_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session.set_imaging_settings(&brightness, false).await,
            Err(CameraError::Disconnected)
        ));
        bus.set_set_control_error(path, None);

        assert_eq!(bus.open_handles(), 0);
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_idle_read_ptz_distinguishes_open_from_control_faults() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        session.park_idle().await.expect("stop idle");
        assert!(!session.camera.is_streaming());
        assert_eq!(bus.open_handles(), 0);

        // Idle `open_verified` unsupported failures propagate as fatal `CameraError`, never
        // `PtzError::Unsupported`.
        bus.set_open_error(path, Some(V4l2Error::Unsupported));
        assert!(matches!(
            session.ptz_status().await,
            Err(CameraError::Protocol(_))
        ));
        assert!(matches!(
            session.ptz_set_preset(Some("home"), None).await,
            Err(CameraError::Protocol(_))
        ));
        // Idle `open_verified` performs a single open of the matched node: allowing 1 success
        // lets `ptz_status` complete cleanly and fails the next idle call's open as fatal.
        bus.set_open_error_after(path, 1, V4l2Error::Unsupported);
        assert!(
            session
                .ptz_status()
                .await
                .expect("first single-open call ok")
                .is_ok()
        );
        assert!(matches!(
            session.ptz_set_preset(Some("home"), None).await,
            Err(CameraError::Protocol(_))
        ));
        bus.set_open_error(path, None);

        // Per-control `get_control` unsupported inside the idle batch remains non-fatal `PtzError`.
        bus.set_get_control_error(path, Some(V4l2Error::Unsupported));
        assert_eq!(
            session.ptz_status().await.expect("non-fatal unsupported"),
            Err(PtzError::Unsupported)
        );

        // Fatal per-control errors inside the idle batch still propagate as fatal `CameraError`.
        bus.set_get_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session.ptz_status().await,
            Err(CameraError::Disconnected)
        ));
        bus.set_get_control_error(path, None);

        assert_eq!(bus.open_handles(), 0);
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ptz_relative_move_maps_write_refusal_and_disconnect() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        bus.set_set_control_error(path, Some(V4l2Error::PermissionDenied));
        assert!(matches!(
            session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await
                .expect("non-fatal rel controller"),
            Err(PtzError::Controller(_))
        ));
        assert!(session.camera.is_streaming());

        // Active-stream disconnect during the write half of batched `ptz_relative_move` tears down
        // the stream immediately.
        bus.set_set_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await,
            Err(CameraError::Disconnected)
        ));
        bus.set_set_control_error(path, None);
        assert!(!session.camera.is_streaming());
        assert_eq!(bus.open_handles(), 0);
        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_zoom_only_ptz() {
        use crate::transport::v4l2::{V4l2ControlDesc, V4l2ControlKind};

        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());

        bus.set_controls(
            path,
            [V4l2ControlDesc {
                id: ctrl_id::ZOOM_ABSOLUTE,
                kind: V4l2ControlKind::Integer,
                min: 100,
                max: 500,
                step: 1,
                default: 100,
                read_only: false,
            }],
        );
        let zoom_cam = src.connect().await.expect("connect").expect("cam");
        let mut zoom_session = V4l2Session::new(zoom_cam);
        let z_pos = zoom_session
            .ptz_status()
            .await
            .expect("ok")
            .expect("ok")
            .position;
        assert_eq!((z_pos.pan, z_pos.tilt, z_pos.zoom), (0.0, 0.0, 0.0));
        zoom_session
            .ptz_absolute_move(PtzPosition::new(0.0, 0.0, 0.5).expect("pos"), None)
            .await
            .expect("ok")
            .expect("ok");
        assert!(matches!(
            zoom_session.imaging_options().await.expect("non-fatal"),
            Err(ImagingError::UnsupportedSetting { .. })
        ));
        assert!(matches!(
            zoom_session.imaging_settings().await.expect("non-fatal"),
            Err(ImagingError::UnsupportedSetting { .. })
        ));
        assert!(matches!(
            zoom_session.imaging_status().await.expect("non-fatal"),
            Err(ImagingError::UnsupportedSetting { .. })
        ));
        src.release(zoom_session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_pan_tilt_and_partial_imaging() {
        use crate::transport::v4l2::{V4l2ControlDesc, V4l2ControlKind};

        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());

        // Pan+tilt+brightness only: covers zoom=false PTZ paths and absent imaging controls.
        bus.set_controls(
            path,
            [
                V4l2ControlDesc {
                    id: ctrl_id::PAN_ABSOLUTE,
                    kind: V4l2ControlKind::Integer,
                    min: -100,
                    max: 100,
                    step: 1,
                    default: 0,
                    read_only: false,
                },
                V4l2ControlDesc {
                    id: ctrl_id::TILT_ABSOLUTE,
                    kind: V4l2ControlKind::Integer,
                    min: -100,
                    max: 100,
                    step: 1,
                    default: 0,
                    read_only: false,
                },
                V4l2ControlDesc {
                    id: ctrl_id::BRIGHTNESS,
                    kind: V4l2ControlKind::Integer,
                    min: 0,
                    max: 100,
                    step: 1,
                    default: 50,
                    read_only: false,
                },
            ],
        );
        let pt_cam = src.connect().await.expect("connect").expect("cam");
        let mut pt_session = V4l2Session::new(pt_cam);
        let pt_pos = pt_session
            .ptz_status()
            .await
            .expect("ok")
            .expect("ok")
            .position;
        assert_eq!((pt_pos.pan, pt_pos.tilt, pt_pos.zoom), (0.0, 0.0, 0.0));
        pt_session
            .ptz_absolute_move(PtzPosition::new(0.5, -0.5, 0.0).expect("pos"), None)
            .await
            .expect("ok")
            .expect("ok");
        let partial_img = pt_session
            .imaging_settings()
            .await
            .expect("ok")
            .expect("ok");
        assert_eq!(partial_img.brightness, Some(50.0));
        assert_eq!(partial_img.contrast, None);
        assert_eq!(
            pt_session
                .imaging_status()
                .await
                .expect("ok")
                .expect("ok")
                .focus_position,
            0.0
        );
        src.release(pt_session.into_camera()).await;

        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ir_node_has_no_ptz_or_imaging() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let pos = PtzPosition::new(0.5, -0.5, 0.5).expect("pos");
        let mut ir_cfg = V4l2CameraConfig::default();
        ir_cfg.filter.stream = StreamKind::Ir;
        let mut ir_src = V4l2Source::new(bus.clone(), ir_cfg);
        let ir_cam = ir_src.connect().await.expect("connect ir").expect("ir");
        let mut ir_session = V4l2Session::new(ir_cam);
        assert_eq!(
            ir_session.control_capabilities(),
            ControlCapabilities::default()
        );
        assert_eq!(
            ir_session.ptz_status().await.expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session
                .ptz_absolute_move(pos, None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session
                .ptz_relative_move(PtzTranslation::default(), None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session.ptz_stop(true, true).await.expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session.ptz_presets().await.expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session
                .ptz_set_preset(Some("A"), None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session
                .ptz_goto_preset("p1", None)
                .await
                .expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ir_session.ptz_remove_preset("p1").await.expect("non-fatal"),
            Err(PtzError::Unsupported)
        );
        let mut ir_cam = ir_session.into_camera();
        assert_eq!(
            read_imaging_raw_async(&mut ir_cam)
                .await
                .expect("empty raw"),
            V4l2ImagingRaw::default()
        );
        ir_src.release(ir_cam).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[derive(Clone)]
    struct PanicSetBus;
    struct PanicSetDevice;
    struct PanicSetStream;

    impl V4l2Bus for PanicSetBus {
        type Device = PanicSetDevice;

        fn list_devices(&self) -> Result<Vec<crate::transport::v4l2::V4l2DeviceInfo>, V4l2Error> {
            Ok(vec![crate::transport::v4l2::V4l2DeviceInfo {
                path: Path::new("/dev/video0").to_path_buf(),
                driver: "uvcvideo".into(),
                card: "PanicSet".into(),
                bus_info: "usb-0000:00:14.0-1".into(),
                device_caps: crate::transport::v4l2::V4L2_CAP_VIDEO_CAPTURE
                    | crate::transport::v4l2::V4L2_CAP_STREAMING,
                vendor_id: Some(0x046d),
                product_id: Some(0x085e),
                serial: None,
                usb_port: Some("1-1".into()),
                node_index: Some(0),
            }])
        }

        fn open(&self, _path: &Path) -> Result<Self::Device, V4l2Error> {
            Ok(PanicSetDevice)
        }
    }

    impl V4l2Device for PanicSetDevice {
        type Stream = PanicSetStream;

        fn query_formats(&self) -> Result<Vec<crate::transport::v4l2::FormatDesc>, V4l2Error> {
            Ok(vec![crate::transport::v4l2::FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: vec![crate::transport::v4l2::FrameSizeDesc {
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
            Ok(interval)
        }

        fn start_stream(self, _buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            Ok(PanicSetStream)
        }

        fn query_control(&self, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
            Ok((id == ctrl_id::BRIGHTNESS).then_some(V4l2ControlDesc {
                id,
                kind: crate::transport::v4l2::V4l2ControlKind::Integer,
                min: 0,
                max: 100,
                step: 1,
                default: 50,
                read_only: false,
            }))
        }
    }

    impl crate::transport::v4l2::V4l2Stream for PanicSetStream {
        fn next_frame(&mut self) -> impl Future<Output = Result<V4l2Buffer, V4l2Error>> + Send {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn set_control(&mut self, _id: u32, _value: i32) -> Result<(), V4l2Error> {
            panic!("simulated set_control worker panic");
        }

        fn stop(self) -> Result<(), V4l2Error> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn v4l2_session_panicking_set_control_propagates_worker_transport_error() {
        use crate::transport::v4l2::V4l2Stream;

        let mut src = V4l2Source::new(PanicSetBus, V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("camera");
        let mut session = V4l2Session::new(cam);
        let err = session
            .set_imaging_settings(
                &ImagingSettings {
                    brightness: Some(50.0),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect_err("panicking set_control must be fatal");
        assert!(matches!(err, CameraError::Transport("V4L2 worker failed")));
        src.release(session.into_camera()).await;
        let mut unused_stream = PanicSetStream;
        assert_eq!(
            unused_stream.next_frame().await,
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            unused_stream.drain_one().await,
            Err(V4l2Error::Disconnected)
        );
        unused_stream.stop().expect("stop");
    }

    #[test]
    fn v4l2_camera_config_promotes_idle_policy_only_when_idle_detection_is_active() {
        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.camera.idle_streaming = IdleStreaming::Stop;
        cfg.detect.enabled = true;
        cfg.detect.capture_when_idle = true;
        assert_eq!(v4l2_camera_config(&cfg).idle_policy, IdlePolicy::KeepWarm);

        cfg.detect.enabled = true;
        cfg.detect.capture_when_idle = false;
        assert_eq!(v4l2_camera_config(&cfg).idle_policy, IdlePolicy::Stop);

        cfg.detect.enabled = false;
        cfg.detect.capture_when_idle = true;
        assert_eq!(v4l2_camera_config(&cfg).idle_policy, IdlePolicy::Stop);
    }

    #[derive(Clone)]
    struct CountingV4l2Bus {
        inner: SimV4l2Bus,
        list_calls: Arc<std::sync::atomic::AtomicUsize>,
        open_calls: Arc<std::sync::atomic::AtomicUsize>,
        deny_read_ctrl: Arc<std::sync::atomic::AtomicU32>,
    }

    struct CountingV4l2Device {
        inner: <SimV4l2Bus as V4l2Bus>::Device,
        deny_read_ctrl: u32,
    }

    impl CountingV4l2Bus {
        fn new(inner: SimV4l2Bus) -> Self {
            Self {
                inner,
                list_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                open_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                deny_read_ctrl: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            }
        }

        fn counts(&self) -> (usize, usize) {
            use std::sync::atomic::Ordering;
            (
                self.list_calls.load(Ordering::Relaxed),
                self.open_calls.load(Ordering::Relaxed),
            )
        }

        fn set_deny_read_ctrl(&self, id: u32) {
            self.deny_read_ctrl
                .store(id, std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl V4l2Bus for CountingV4l2Bus {
        type Device = CountingV4l2Device;

        fn list_devices(&self) -> Result<Vec<crate::transport::v4l2::V4l2DeviceInfo>, V4l2Error> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.inner.list_devices()
        }

        fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error> {
            self.open_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(CountingV4l2Device {
                inner: self.inner.open(path).expect("sim open"),
                deny_read_ctrl: self
                    .deny_read_ctrl
                    .load(std::sync::atomic::Ordering::Relaxed),
            })
        }
    }

    impl V4l2Device for CountingV4l2Device {
        type Stream = <<SimV4l2Bus as V4l2Bus>::Device as V4l2Device>::Stream;

        fn query_formats(&self) -> Result<Vec<crate::transport::v4l2::FormatDesc>, V4l2Error> {
            self.inner.query_formats()
        }

        fn set_format(
            &mut self, fourcc: FourCc, width: u32, height: u32,
        ) -> Result<NegotiatedFormat, V4l2Error> {
            self.inner.set_format(fourcc, width, height)
        }

        fn set_frame_interval(
            &mut self, interval: FrameInterval,
        ) -> Result<FrameInterval, V4l2Error> {
            self.inner.set_frame_interval(interval)
        }

        fn start_stream(self, buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            self.inner.start_stream(buffer_count)
        }

        fn query_control(&self, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
            self.inner.query_control(id)
        }

        fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
            if self.deny_read_ctrl == id {
                return Err(V4l2Error::PermissionDenied);
            }
            self.inner.get_control(id)
        }

        fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
            self.inner.set_control(id, value)
        }
    }

    #[tokio::test]
    async fn v4l2_session_idle_controls_batch_into_single_device_open() {
        use crate::onvif::imaging::{
            ExposureMode, FocusMode, PowerLineFrequency, WhiteBalanceMode,
        };

        let inner = SimV4l2Bus::brio_4k_usb3();
        let bus = CountingV4l2Bus::new(inner.clone());
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        session.park_idle().await.expect("stop idle");
        assert!(!session.camera.is_streaming());
        assert_eq!(inner.open_handles(), 0);

        // Each idle multi-control call runs one `open_verified` pass (1 list + 2 opens across
        // RGB/IR probe, reusing the matched handle) rather than once per control (8x, 3x, or 6x).
        let (lists, opens) = bus.counts();
        let initial = session
            .imaging_settings()
            .await
            .expect("get idle imaging")
            .expect("ok");
        assert!(initial.brightness.is_some());
        assert_eq!(bus.counts(), (lists + 1, opens + 2));

        let full_settings = ImagingSettings {
            brightness: Some(80.0),
            contrast: Some(20.0),
            exposure_mode: Some(ExposureMode::Manual),
            exposure_time_us: Some(10_000.0),
            focus_mode: Some(FocusMode::Manual),
            focus_position: Some(0.5),
            white_balance_mode: Some(WhiteBalanceMode::Manual),
            power_line_hz: Some(PowerLineFrequency::Hz50),
        };
        session
            .set_imaging_settings(&full_settings, false)
            .await
            .expect("set idle imaging")
            .expect("ok");
        assert_eq!(bus.counts(), (lists + 2, opens + 4));

        // Empty settings write avoids opening the device at all.
        session
            .set_imaging_settings(&ImagingSettings::default(), false)
            .await
            .expect("empty imaging write")
            .expect("ok");
        assert_eq!(bus.counts(), (lists + 2, opens + 4));

        let ptz = session
            .ptz_status()
            .await
            .expect("idle ptz status")
            .expect("ok");
        assert_eq!(ptz.position, PtzPosition::default());
        assert_eq!(bus.counts(), (lists + 3, opens + 6));

        session
            .ptz_absolute_move(PtzPosition::new(0.5, -0.5, 0.5).expect("pos"), None)
            .await
            .expect("idle ptz move")
            .expect("ok");
        assert_eq!(bus.counts(), (lists + 4, opens + 8));

        // Relative move performs read + clamp + write inside a single idle device open.
        session
            .ptz_relative_move(PtzTranslation::new(0.5, 0.5, -0.25).expect("delta"), None)
            .await
            .expect("idle ptz rel move")
            .expect("ok");
        assert_eq!(bus.counts(), (lists + 5, opens + 10));

        let after_rel = session
            .ptz_status()
            .await
            .expect("idle ptz after rel")
            .expect("ok");
        assert_eq!(after_rel.position.pan, 1.0);
        assert_eq!(after_rel.position.tilt, 0.0);
        assert_eq!(after_rel.position.zoom, 0.25);
        assert_eq!(bus.counts(), (lists + 6, opens + 12));

        src.release(session.into_camera()).await;
        assert_eq!(inner.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_batched_controls_handle_partial_unsupported_and_active_reopens() {
        let inner = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let bus = CountingV4l2Bus::new(inner.clone());
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);
        session.park_idle().await.expect("stop idle");

        // Partial `PermissionDenied` on brightness and `Unsupported` on contrast omit only those
        // fields within one idle open while reading the remaining controls cleanly.
        let (lists, opens) = bus.counts();
        bus.set_deny_read_ctrl(ctrl_id::BRIGHTNESS);
        let without_contrast = crate::transport::v4l2::sim::brio_rgb_controls()
            .into_iter()
            .filter(|desc| desc.id != ctrl_id::CONTRAST);
        inner.set_controls(path, without_contrast);
        let partial = session
            .imaging_settings()
            .await
            .expect("partial idle imaging")
            .expect("ok");
        assert_eq!(partial.brightness, None);
        assert_eq!(partial.contrast, None);
        assert!(partial.exposure_mode.is_some());
        assert_eq!(bus.counts(), (lists + 1, opens + 2));
        bus.set_deny_read_ctrl(0);

        // Active-stream batching performs zero reopens.
        let _frame = session.next_frame().await.expect("resume streaming");
        assert!(session.camera.is_streaming());
        let active_counts = bus.counts();
        let _ = session
            .imaging_settings()
            .await
            .expect("active get imaging")
            .expect("ok");
        session
            .set_imaging_settings(
                &ImagingSettings {
                    brightness: Some(60.0),
                    ..ImagingSettings::default()
                },
                false,
            )
            .await
            .expect("active set imaging")
            .expect("ok");
        let _ = session
            .ptz_status()
            .await
            .expect("active ptz status")
            .expect("ok");
        session
            .ptz_absolute_move(PtzPosition::default(), None)
            .await
            .expect("active ptz move")
            .expect("ok");
        session
            .ptz_relative_move(PtzTranslation::default(), None)
            .await
            .expect("active ptz rel move")
            .expect("ok");
        assert_eq!(bus.counts(), active_counts);

        src.release(session.into_camera()).await;
        assert_eq!(inner.open_handles(), 0);
    }

    #[tokio::test]
    async fn read_imaging_raw_async_skips_device_open_when_no_imaging_controls_exist() {
        let inner = SimV4l2Bus::brio_4k_usb3();
        let bus = CountingV4l2Bus::new(inner.clone());
        let mut ir_cfg = V4l2CameraConfig::default();
        ir_cfg.filter.stream = StreamKind::Ir;
        let mut src = V4l2Source::new(bus.clone(), ir_cfg);
        let mut ir_cam = src.connect().await.expect("connect ir").expect("ir");
        ir_cam.enter_idle_async().await.expect("stop ir");
        let counts = bus.counts();
        let raw = read_imaging_raw_async(&mut ir_cam)
            .await
            .expect("empty raw");
        assert_eq!(raw, V4l2ImagingRaw::default());
        assert_eq!(bus.counts(), counts);
        src.release(ir_cam).await;
        assert_eq!(inner.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ptz_remove_preset_is_in_memory_and_frees_capacity() {
        use crate::onvif::ptz::MAX_PRESETS;

        let inner = SimV4l2Bus::brio_4k_usb3();
        let bus = CountingV4l2Bus::new(inner.clone());
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        for idx in 1..=MAX_PRESETS {
            let tok = session
                .ptz_set_preset(None, None)
                .await
                .expect("non-fatal")
                .expect("preset");
            assert_eq!(tok, format!("preset_{idx}"));
        }
        assert_eq!(
            session.ptz_set_preset(None, None).await.expect("non-fatal"),
            Err(PtzError::TooManyPresets { max: MAX_PRESETS })
        );

        session.park_idle().await.expect("stop idle");
        let counts = bus.counts();
        assert_eq!(
            session
                .ptz_remove_preset("bad token")
                .await
                .expect("non-fatal"),
            Err(PtzError::InvalidToken {
                field: "PresetToken"
            })
        );
        assert_eq!(
            session
                .ptz_remove_preset("missing")
                .await
                .expect("non-fatal"),
            Err(PtzError::NoPreset)
        );
        session
            .ptz_remove_preset("preset_2")
            .await
            .expect("non-fatal")
            .expect("removed");
        assert_eq!(bus.counts(), counts);

        assert_eq!(
            session
                .ptz_presets()
                .await
                .expect("ok")
                .expect("list")
                .len(),
            MAX_PRESETS - 1
        );
        assert_eq!(
            session
                .ptz_goto_preset("preset_2", None)
                .await
                .expect("non-fatal"),
            Err(PtzError::NoPreset)
        );
        let readded = session
            .ptz_set_preset(Some("Readded"), None)
            .await
            .expect("non-fatal")
            .expect("readded");
        assert_eq!(readded, format!("preset_{}", MAX_PRESETS + 1));

        src.release(session.into_camera()).await;
        assert_eq!(inner.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_ptz_read_refusals_stay_non_fatal_while_open_stays_fatal() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        for refusal in [V4l2Error::Busy, V4l2Error::PermissionDenied] {
            bus.set_get_control_error(path, Some(refusal));
            assert!(matches!(
                session
                    .ptz_status()
                    .await
                    .expect("non-fatal ptz status refusal"),
                Err(PtzError::Controller(_))
            ));
            assert!(matches!(
                session
                    .ptz_relative_move(PtzTranslation::default(), None)
                    .await
                    .expect("non-fatal ptz relative refusal"),
                Err(PtzError::Controller(_))
            ));
            assert!(session.camera.is_streaming());
        }
        bus.set_get_control_error(path, None);

        // Idle `open_verified` failures remain fatal `CameraError`, never `PtzError::Controller`.
        session.park_idle().await.expect("stop idle");
        bus.set_open_error(path, Some(V4l2Error::Busy));
        assert!(matches!(session.ptz_status().await, Err(CameraError::Busy)));
        bus.set_open_error(path, Some(V4l2Error::PermissionDenied));
        assert!(matches!(
            session.ptz_status().await,
            Err(CameraError::Permission)
        ));
        bus.set_open_error(path, None);

        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn v4l2_session_optional_imaging_reads_tolerate_refusals_and_fail_on_disconnect() {
        use crate::onvif::imaging::FocusMoveStatus;

        let bus = SimV4l2Bus::brio_4k_usb3();
        let path = Path::new("/dev/video0");
        let mut src = V4l2Source::new(bus.clone(), V4l2CameraConfig::default());
        let cam = src.connect().await.expect("connect").expect("cam");
        let mut session = V4l2Session::new(cam);

        for refusal in [
            V4l2Error::Unsupported,
            V4l2Error::Busy,
            V4l2Error::Io(io::ErrorKind::Other),
            V4l2Error::Io(io::ErrorKind::InvalidInput),
        ] {
            bus.set_get_control_error(path, Some(refusal));
            let settings = session
                .imaging_settings()
                .await
                .expect("non-fatal imaging settings")
                .expect("ok");
            assert_eq!(settings, ImagingSettings::default());
            let status = session
                .imaging_status()
                .await
                .expect("non-fatal imaging status")
                .expect("ok");
            assert_eq!(status.focus_position, 0.0);
            assert_eq!(status.focus_move_status, FocusMoveStatus::Idle);
        }

        bus.set_get_control_error(path, Some(V4l2Error::Disconnected));
        assert!(matches!(
            session.imaging_settings().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            session.imaging_status().await,
            Err(CameraError::Disconnected)
        ));
        bus.set_get_control_error(path, None);

        src.release(session.into_camera()).await;
        assert_eq!(bus.open_handles(), 0);
    }
}
