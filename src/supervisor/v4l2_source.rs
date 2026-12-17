//! Portable simulated V4L2 source for the supervisor.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use std::time::{Duration, Instant};

use super::actor::{OpenError, jpeg_payload_from_bytes};
use super::source::{
    CameraError, CameraSession, CameraSource, ProbeSummary, SessionBody, SourceCapabilities,
};
use crate::config::{Config, IdleStreaming, V4l2PixelFormat, V4l2StreamKind};
use crate::media::{ColorRange, FramePayload};
use crate::transport::v4l2::{
    FourCc, IdlePolicy, PixelFormatPreference, RawV4l2Frame, SelectFilter, SimV4l2Bus, StreamKind,
    V4l2Camera, V4l2CameraConfig, V4l2Error,
};

pub(crate) struct V4l2Source {
    bus: SimV4l2Bus,
    config: V4l2CameraConfig,
}

impl V4l2Source {
    pub(crate) fn preflight(&self) -> Result<(), V4l2Error> {
        V4l2Camera::open(self.bus.clone(), self.config.clone())?.close()
    }

    pub(crate) fn new(bus: SimV4l2Bus, cfg: &Config) -> Self {
        let config = V4l2CameraConfig {
            filter: SelectFilter {
                stream: match cfg.camera.stream {
                    V4l2StreamKind::Rgb => StreamKind::Rgb,
                    V4l2StreamKind::Ir => StreamKind::Ir,
                },
                ..SelectFilter::default()
            },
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
            idle_policy: match cfg.camera.idle_streaming {
                IdleStreaming::Stop => IdlePolicy::Stop,
                IdleStreaming::KeepWarm => IdlePolicy::KeepWarm,
            },
            ..V4l2CameraConfig::default()
        };
        Self { bus, config }
    }
}

fn camera_error(err: &V4l2Error) -> CameraError {
    match err {
        V4l2Error::Disconnected => CameraError::Disconnected,
        V4l2Error::PermissionDenied => CameraError::Permission,
        V4l2Error::Busy => CameraError::Busy,
        V4l2Error::Io(std::io::ErrorKind::TimedOut) => CameraError::Timeout,
        _ => CameraError::Protocol("V4L2 simulator error"),
    }
}

/// Supervisor session over an opened simulated V4L2 camera.
pub struct V4l2Session(
    /// Camera owned exclusively until this session is closed.
    pub V4l2Camera<SimV4l2Bus>,
);

impl CameraSession for V4l2Session {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            live_view: true,
            still_capture: false,
            telemetry: false,
        }
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        let frame = self
            .0
            .next_frame()
            .await
            .map_err(|err| camera_error(&err))?;
        frame_payload(frame)
    }

    async fn park_idle(&mut self) -> Result<(), CameraError> {
        match self.0.idle_policy() {
            IdlePolicy::Stop => self.0.enter_idle().map_err(|err| camera_error(&err)),
            IdlePolicy::KeepWarm => loop {
                self.0
                    .drain_idle_frame()
                    .await
                    .map_err(|err| camera_error(&err))?;
                let frame_interval = self.0.negotiated_format().interval;
                let delay = frame_interval.map_or(Duration::from_millis(100), |interval| {
                    Duration::from_secs(u64::from(interval.numerator)) / interval.denominator.max(1)
                });
                tokio::time::sleep(delay.max(Duration::from_millis(1))).await;
            },
        }
    }

    fn probe_summary(&self) -> ProbeSummary {
        let fmt = self.0.negotiated_format();
        ProbeSummary {
            protocol_label: "V4L2 simulator",
            capabilities: self.capabilities(),
            battery: None,
            negotiated_format: Some(format!("{}x{} {}", fmt.width, fmt.height, fmt.fourcc)),
        }
    }

    // NOTE(redd): UVC V4L2 control mapping (`VIDIOC_QUERY_EXT_CTRL` / `VIDIOC_G_CTRL` /
    // `VIDIOC_S_CTRL` for brightness, contrast, exposure, focus, white balance, power-line
    // frequency, and UVC pan/tilt/zoom) attaches here via `control_capabilities()` and the
    // `CameraSession` imaging/PTZ methods once native V4L2 lands (#173).
}

fn frame_payload(frame: RawV4l2Frame) -> Result<FramePayload, CameraError> {
    match frame.fourcc {
        FourCc::MJPG => return Ok(jpeg_payload_from_bytes(frame.bytes)),
        FourCc::YUYV => {
            FramePayload::yuyv(frame.bytes, frame.width, frame.height, ColorRange::Full)
        }
        FourCc::NV12 => {
            FramePayload::nv12(frame.bytes, frame.width, frame.height, ColorRange::Full)
        }
        FourCc::GREY => {
            FramePayload::grey8(frame.bytes, frame.width, frame.height, ColorRange::Full)
        }
        FourCc::Y16 => FramePayload::y16(frame.bytes, frame.width, frame.height, ColorRange::Full),
        _ => return Err(CameraError::Protocol("unsupported V4L2 simulator format")),
    }
    .map_err(|_| CameraError::Protocol("invalid V4L2 simulator frame"))
}

impl CameraSource for V4l2Source {
    type Camera = V4l2Camera<SimV4l2Bus>;
    type Session = V4l2Session;

    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        std::future::ready(
            match V4l2Camera::open(self.bus.clone(), self.config.clone()) {
                Ok(camera) => Ok(Some(camera)),
                Err(V4l2Error::NoDevice) => Ok(None),
                Err(V4l2Error::PermissionDenied) => Err(OpenError::Permission),
                Err(V4l2Error::Busy) => Err(OpenError::Busy),
                Err(V4l2Error::Disconnected) => Err(OpenError::Disconnected),
                Err(V4l2Error::Ambiguous { .. }) => Err(OpenError::Ambiguous),
                Err(_) => Err(OpenError::Discovery),
            },
        )
    }

    async fn run_session<R: Send, Body: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, _clock: fn() -> Instant, body: Body,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let mut session = V4l2Session(camera);
        let result = body.run(&mut session).await;
        let stopped = session.0.stop_streaming().map_err(|err| camera_error(&err));
        (session.0, result.and_then(|value| stopped.map(|()| value)))
    }

    fn release(&mut self, camera: Self::Camera) {
        let _ = camera.close();
    }
    async fn pause(&self, delay: Duration) {
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CameraBackend;

    struct Fail;
    impl SessionBody<V4l2Session, ()> for Fail {
        fn run(self, _: &mut V4l2Session) -> impl Future<Output = Result<(), CameraError>> + Send {
            std::future::ready(Err(CameraError::Disconnected))
        }
    }

    struct Fetch;
    impl SessionBody<V4l2Session, ()> for Fetch {
        async fn run(self, session: &mut V4l2Session) -> Result<(), CameraError> {
            assert!(session.capabilities().live_view);
            assert_eq!(session.probe_summary().protocol_label, "V4L2 simulator");
            let _ = session.next_frame().await.expect("frame");
            session.park_idle().await.expect("idle");
            Ok(())
        }
    }

    #[test]
    fn simulator_errors_are_categorized() {
        assert!(matches!(
            camera_error(&V4l2Error::Disconnected),
            CameraError::Disconnected
        ));
        assert!(matches!(
            camera_error(&V4l2Error::PermissionDenied),
            CameraError::Permission
        ));
        assert!(matches!(camera_error(&V4l2Error::Busy), CameraError::Busy));
        assert!(matches!(
            camera_error(&V4l2Error::Io(std::io::ErrorKind::TimedOut)),
            CameraError::Timeout
        ));
        assert!(matches!(
            camera_error(&V4l2Error::Unsupported),
            CameraError::Protocol(_)
        ));
    }

    #[test]
    fn frame_conversion_rejects_invalid_data_and_unknown_formats() {
        let mut frame = RawV4l2Frame {
            fourcc: FourCc::Y16,
            width: 2,
            height: 2,
            bytes: vec![0; 8].into(),
            sequence: 0,
            timestamp_us: 0,
        };
        assert!(matches!(
            frame_payload(frame.clone()),
            Ok(FramePayload::Y16 { .. })
        ));
        frame.bytes = vec![0].into();
        assert!(matches!(
            frame_payload(frame.clone()),
            Err(CameraError::Protocol(_))
        ));
        frame.fourcc = FourCc::MJPG;
        assert!(matches!(
            frame_payload(frame.clone()),
            Ok(FramePayload::Jpeg { .. })
        ));
        frame.fourcc = FourCc::new(*b"FAKE");
        assert!(matches!(
            frame_payload(frame),
            Err(CameraError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn open_errors_and_frame_errors_are_reported() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.camera.pixel_format = V4l2PixelFormat::Mjpeg;
        let mut source = V4l2Source::new(bus.clone(), &cfg);
        for error in [
            V4l2Error::NoDevice,
            V4l2Error::PermissionDenied,
            V4l2Error::Busy,
            V4l2Error::Disconnected,
            V4l2Error::Ambiguous { count: 2 },
            V4l2Error::Unsupported,
        ] {
            bus.set_list_error(Some(error));
            assert!(!matches!(source.connect().await, Ok(Some(_))));
        }
        bus.set_list_error(None);
        let camera = source.connect().await.expect("connect").expect("camera");
        let mut session = V4l2Session(camera);
        bus.set_stop_error(std::path::Path::new("/dev/video0"), Some(V4l2Error::Busy));
        assert!(matches!(session.park_idle().await, Err(CameraError::Busy)));
        bus.set_stop_error(std::path::Path::new("/dev/video0"), None);
        bus.disconnect_all();
        assert!(matches!(
            session.next_frame().await,
            Err(CameraError::Disconnected)
        ));
        source.release(session.0);
        source.pause(Duration::ZERO).await;
    }

    #[tokio::test(start_paused = true)]
    async fn keep_warm_is_paced_and_disconnect_cleans_up() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.camera.idle_streaming = IdleStreaming::KeepWarm;
        let mut source = V4l2Source::new(bus.clone(), &cfg);
        let camera = source.connect().await.expect("connect").expect("camera");
        let mut session = V4l2Session(camera);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), session.park_idle())
                .await
                .is_err()
        );
        assert_eq!(bus.drain_count(), 1);
        bus.disconnect_all();
        assert!(matches!(
            session.park_idle().await,
            Err(CameraError::Disconnected)
        ));
        source.release(session.0);
        assert_eq!(bus.open_handles(), 0);
        assert_eq!(bus.active_streams(), 0);
    }

    #[tokio::test]
    async fn raw_frames_and_session_error_cleanup() {
        let bus = SimV4l2Bus::brio_4k_usb3();
        for format in [
            V4l2PixelFormat::Yuyv,
            V4l2PixelFormat::Nv12,
            V4l2PixelFormat::Grey,
        ] {
            let mut cfg = Config::unconfigured(CameraBackend::V4l2);
            cfg.camera.pixel_format = format;
            if matches!(format, V4l2PixelFormat::Grey) {
                cfg.camera.stream = V4l2StreamKind::Ir;
            }
            let mut source = V4l2Source::new(bus.clone(), &cfg);
            let camera = source.connect().await.expect("connect").expect("camera");
            let mut session = V4l2Session(camera);
            let frame = session.next_frame().await.expect("raw frame");
            assert!(matches!(
                (format, frame),
                (V4l2PixelFormat::Yuyv, FramePayload::Yuyv { .. })
                    | (V4l2PixelFormat::Nv12, FramePayload::Nv12 { .. })
                    | (V4l2PixelFormat::Grey, FramePayload::Grey8 { .. })
            ));
            source.release(session.0);
            assert_eq!(bus.open_handles(), 0);
        }
        let mut source = V4l2Source::new(bus.clone(), &Config::unconfigured(CameraBackend::V4l2));
        let camera = source.connect().await.expect("connect").expect("camera");
        bus.set_stop_error(std::path::Path::new("/dev/video0"), Some(V4l2Error::Busy));
        let (camera, result) = source.run_session(camera, Instant::now, Fail).await;
        assert!(matches!(result, Err(CameraError::Disconnected)));
        source.release(camera);
        assert_eq!(bus.open_handles(), 0);
    }

    #[tokio::test]
    async fn source_opens_fetches_parks_and_releases() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.set_mjpeg_payload(&crate::supervisor::testing::jpeg(32, 32).into(), (32, 32));
        let cfg = Config::unconfigured(CameraBackend::V4l2);
        let mut source = V4l2Source::new(bus.clone(), &cfg);
        let camera = source.connect().await.expect("connect").expect("camera");
        let (camera, result) = source.run_session(camera, Instant::now, Fetch).await;
        result.expect("session");
        source.release(camera);
        assert_eq!(bus.open_handles(), 0);
    }
}
