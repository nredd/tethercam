//! Compile-time checks for the intentional default-feature library entry points.
//!
//! References:
//! - `docs/architecture.md`, 1.0 compatibility boundary

use std::{io::Write, path::Path, process::ExitCode};

use tethercam::{
    canon, cli, config, detect, fujifilm, media, nikon, onvif, ptp, rtp, rtsp, service, sony,
    supervisor, transport,
};

#[test]
fn public_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}

    accepts_type::<cli::Options>();
    accepts_type::<config::Config>();
    accepts_type::<config::DetectClass>();
    accepts_type::<config::DetectConfig>();
    let default_detect = config::DetectConfig::default();
    let _: (bool, u64) = (
        default_detect.capture_still_on_event,
        default_detect.still_cooldown_secs,
    );
    accepts_type::<config::DetectModelFormat>();
    accepts_type::<config::EventsConfig>();
    accepts_type::<config::MqttConfig>();
    let default_mqtt = config::MqttConfig::default();
    let _: (bool, Option<std::path::PathBuf>, Option<String>) = (
        default_mqtt.tls,
        default_mqtt.ca_cert_path,
        default_mqtt.server_name,
    );
    accepts_type::<detect::DetectionEvent>();
    accepts_type::<detect::FakeDetector>();
    accepts_type::<detect::LifecycleTracker>();
    accepts_type::<detect::MqttClient>();
    accepts_type::<detect::MqttConfig>();
    let _: std::time::Duration = detect::mqtt::DEFAULT_EVENT_TTL;
    accepts_type::<detect::MqttEventStill>();
    accepts_type::<detect::MqttSink>();
    accepts_type::<detect::Preprocessor>();
    accepts_type::<dyn detect::Detector>();
    accepts_type::<media::JpegFrame>();
    accepts_type::<onvif::events::EventBroker>();
    accepts_type::<onvif::model::DeviceModel>();
    let _: fn(
        &onvif::model::DeviceModel,
        std::num::NonZeroU32,
        std::num::NonZeroU32,
    ) -> onvif::model::DeviceModel = onvif::model::DeviceModel::with_dimensions;
    accepts_type::<onvif::service::HostNetworkInterfaces>();
    let _: fn(
        onvif::service::OnvifService,
        std::sync::Arc<dyn onvif::service::NetworkInterfaceSource>,
    ) -> onvif::service::OnvifService = onvif::service::OnvifService::with_network_interface_source;
    let _: fn(
        onvif::service::OnvifService,
        std::sync::Arc<dyn onvif::service::EventSnapshotSource>,
    ) -> onvif::service::OnvifService = onvif::service::OnvifService::with_event_snapshot_source;
    accepts_type::<onvif::service::EventSnapshot>();
    let _: &str = onvif::media::EVENT_SNAPSHOT_PATH;
    let _: fn(
        onvif::service::OnvifService,
        onvif::events::EventBroker,
    ) -> onvif::service::OnvifService = onvif::service::OnvifService::with_events;
    let _: fn(&str) -> Result<std::time::Duration, onvif::events::DurationError> =
        onvif::events::parse_xs_duration;
    accepts_type::<ptp::DeviceInfo>();
    accepts_type::<rtp::PacketPool>();
    accepts_type::<rtsp::RtspServer<rtsp::source::ScriptedSource>>();
    accepts_type::<rtsp::StreamReconfigure<rtsp::source::ScriptedSource>>();
    accepts_type::<service::Manager>();
    accepts_type::<sony::SonyConfig>();
    accepts_type::<supervisor::CameraStatus>();
    accepts_type::<supervisor::CounterSnapshot>();
    let _: fn(&supervisor::CounterSnapshot) -> [u64; 6] = |c| {
        [
            c.snapshots_fallback,
            c.resolution_changes,
            c.event_stills_captured,
            c.event_stills_skipped,
            c.event_stills_failed,
            c.queue_drops,
        ]
    };
    let _ = sony::SonyError::CaptureRefused {
        operation: "press_and_hold",
        code: 0x200F,
    };
    accepts_type::<transport::usb::UsbError>();

    let _: fn(&Path) -> Result<config::Config, config::Error> = config::Config::load;
    let _: fn(&Path) -> Result<config::Config, config::Error> = config::Config::load_or_create;
    let _: fn(usize, usize) -> rtp::PacketPool = rtp::PacketPool::with_capacity;
    let _: fn(&mut dyn Write) -> ExitCode = cli::run;
    let _: fn(bool) -> Result<service::Manager, service::Error> = service::Manager::new;
    let _: fn(bool, Option<&str>) -> Result<service::Manager, service::Error> =
        service::Manager::new_instance;
    let _: fn(&mut service::Manager, service::Action) -> Result<service::Status, service::Error> =
        service::Manager::manage;
    let _: fn(
        &transport::usb::NusbBus,
    ) -> Result<Vec<transport::usb::CameraInfo>, transport::usb::UsbError> =
        transport::usb::list_cameras::<transport::usb::NusbBus>;
    let _ = transport::usb::open_first::<transport::usb::NusbBus>;
    let _ = rtsp::RtspServer::<rtsp::source::ScriptedSource>::bind_mounts;
    let _ = sony_signature;
}

async fn sony_signature(
    session: &mut ptp::session::Session<transport::sim::SimCamera>,
) -> Result<(), sony::SonyError> {
    sony::SonyCamera::run(session, sony::SonyConfig::default(), async |_| Ok(())).await
}

type ScaledDimsFn = fn(u32, u32, u32, u32) -> Result<(u32, u32), media::FrameError>;

#[test]
fn still_stream_public_entry_points_remain_reachable() {
    let default_streams = config::Streams::default();
    let _: (
        config::CaptureMode,
        config::ShutterStreamConsent,
        u64,
        u32,
        u32,
    ) = (
        default_streams.capture_mode,
        default_streams.allow_shutter_stream,
        default_streams.still_interval_ms,
        default_streams.still_stream_max_width,
        default_streams.still_stream_max_height,
    );
    let _: fn(config::ShutterStreamConsent) -> bool = config::ShutterStreamConsent::is_allowed;
    let _: fn(&media::I420Frame, &mut media::I420Frame, u32, u32) -> Result<(), media::FrameError> =
        media::scale_i420;
    let _: ScaledDimsFn = media::scaled_dimensions;
    let _: fn(&media::I420Frame, u8, &mut Vec<u8>) -> Result<(), media::JpegError> =
        media::encode_i420_jpeg;
    let _: fn(&supervisor::Control) -> bool = supervisor::Control::still_stream_fallback;
}

type JpegPayloadFn =
    fn(std::sync::Arc<[u8]>, u32, u32) -> Result<media::FramePayload, media::FrameError>;
type RawPayloadFn = fn(
    std::sync::Arc<[u8]>,
    u32,
    u32,
    media::ColorRange,
) -> Result<media::FramePayload, media::FrameError>;
type RawToI420Fn =
    fn(&[u8], u32, u32, media::ColorRange, &mut media::I420Frame) -> Result<(), media::FrameError>;

#[test]
fn raw_pixel_public_entry_points_remain_reachable() {
    let _: [media::ColorRange; 2] = [media::ColorRange::Full, media::ColorRange::Limited];
    let _: JpegPayloadFn = media::FramePayload::jpeg;
    let _: RawPayloadFn = media::FramePayload::yuyv;
    let _: RawPayloadFn = media::FramePayload::nv12;
    let _: RawPayloadFn = media::FramePayload::grey8;
    let _: RawPayloadFn = media::FramePayload::y16;
    let _: RawToI420Fn = media::yuyv_to_i420;
    let _: RawToI420Fn = media::nv12_to_i420;
    let _: RawToI420Fn = media::grey8_to_i420;
    let _: RawToI420Fn = media::y16_to_i420;
    let _: fn(
        &media::FramePayload,
        &mut media::JpegDecoder,
        &mut media::I420Frame,
    ) -> Result<(), media::JpegError> = media::frame_to_i420;
    let _: fn(
        &mut detect::Preprocessor,
        &media::FramePayload,
        &mut detect::RgbFrame,
    ) -> Result<(), detect::PreprocessError> = detect::Preprocessor::decode_frame_into;
}

#[test]
fn camera_config_and_selection_public_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}
    let default_camera = config::CameraConfig::default();
    let _: Option<String> = default_camera.vendor_id;
    let _: Option<String> = default_camera.product_id;
    let _: Option<config::Secret> = default_camera.serial;
    let _: Option<String> = default_camera.usb_port;
    let _: Option<std::path::PathBuf> = default_camera.device_path;
    let _: config::V4l2StreamKind = default_camera.stream;
    let _: (Option<u32>, Option<u32>) = (default_camera.width, default_camera.height);
    let _: config::V4l2PixelFormat = default_camera.pixel_format;
    let _: config::IdleStreaming = default_camera.idle_streaming;
    let _: (Option<u16>, Option<bool>, Option<config::V4l2IrEmitter>) = (
        default_camera.fov_degrees,
        default_camera.hdr,
        default_camera.ir_emitter,
    );
    let _: [config::V4l2IrEmitter; 3] = [
        config::V4l2IrEmitter::Auto,
        config::V4l2IrEmitter::On,
        config::V4l2IrEmitter::Off,
    ];
    let _: fn(&config::CameraConfig) -> Option<u16> = config::CameraConfig::vendor_id_u16;
    let _: fn(&config::CameraConfig) -> Option<u16> = config::CameraConfig::product_id_u16;
    let _: fn(&config::Config) -> Option<&config::Secret> = config::Config::effective_camera_serial;
    let _: &str = config::CameraBackend::V4l2.as_str();
    let default_streams = config::Streams::default();
    let _: (
        config::VideoEncoder,
        Option<std::path::PathBuf>,
        Option<u32>,
        Option<u32>,
    ) = (
        default_streams.encoder,
        default_streams.vaapi_device,
        default_streams.max_width,
        default_streams.max_height,
    );
    let _: [config::VideoEncoder; 4] = [
        config::VideoEncoder::Software,
        config::VideoEncoder::Auto,
        config::VideoEncoder::Vaapi,
        config::VideoEncoder::VideoToolbox,
    ];
    let _: &str = config::VideoEncoder::Vaapi.as_str();
    let _: [media::EncoderPreference; 4] = [
        media::EncoderPreference::Software,
        media::EncoderPreference::Auto,
        media::EncoderPreference::Vaapi,
        media::EncoderPreference::VideoToolbox,
    ];
    accepts_type::<media::ConfiguredEncoder>();
    accepts_type::<media::VaapiH264Encoder>();
    let _: fn(
        media::EncoderConfig,
        media::EncoderPreference,
        Option<std::path::PathBuf>,
    ) -> Result<media::ConfiguredEncoder, media::EncodeError> = media::configure_encoder;
    let _: fn(&media::I420Frame, &mut Vec<u8>) = media::i420_to_nv12;
    let default_sub = config::SubStreamConfig::default();
    let _: (bool, u32, u32, u32, u32) = (
        default_sub.enabled,
        default_sub.max_width,
        default_sub.max_height,
        default_sub.bitrate,
        default_sub.frame_rate,
    );
    let _: config::SubStreamConfig = default_streams.sub;
    let _ = transport::usb::UsbFilter::default();
    let _ = transport::usb::open_selected::<transport::usb::NusbBus>;
    let _ = transport::usb::UsbError::Ambiguous;
}

#[test]
fn v4l2_transport_public_entry_points_remain_reachable() {
    use transport::v4l2;

    let _: [v4l2::FourCc; 5] = [
        v4l2::FourCc::MJPG,
        v4l2::FourCc::YUYV,
        v4l2::FourCc::NV12,
        v4l2::FourCc::GREY,
        v4l2::FourCc::Y16,
    ];
    let _: [u32; 4] = [
        v4l2::V4L2_CAP_VIDEO_CAPTURE,
        v4l2::V4L2_CAP_META_CAPTURE,
        v4l2::V4L2_CAP_STREAMING,
        v4l2::V4L2_CAP_DEVICE_CAPS,
    ];
    let _: usize = v4l2::V4L2_MAX_FRAME_BYTES;
    let _: fn(&Path) -> Result<Vec<v4l2::SysfsVideoNode>, v4l2::V4l2Error> =
        v4l2::read_sysfs_topology;
    let _: fn(
        &[v4l2::FormatDesc],
        &v4l2::NegotiateRequest,
    ) -> Result<v4l2::NegotiatedPlan, v4l2::V4l2Error> = v4l2::negotiate_mode;
    let _: fn(
        &v4l2::NegotiatedFormat,
        v4l2::V4l2Buffer,
    ) -> Result<v4l2::RawV4l2Frame, v4l2::V4l2Error> = v4l2::validate_frame;
    let _: fn(
        &v4l2::SimV4l2Bus,
        &v4l2::SelectFilter,
    ) -> Result<v4l2::SelectedDevice, v4l2::V4l2Error> = v4l2::select_device::<v4l2::SimV4l2Bus>;
    let _ = v4l2::SimV4l2Bus::brio_4k_usb2;
    let _ = v4l2::SimV4l2Bus::brio_4k_usb3;
    let _ = v4l2::V4l2Camera::<v4l2::SimV4l2Bus>::open;
    let _ = v4l2::V4l2Camera::<v4l2::SimV4l2Bus>::controls;
    let _: fn(&mut v4l2::V4l2Camera<v4l2::SimV4l2Bus>, u32) -> Result<i32, v4l2::V4l2Error> =
        v4l2::V4l2Camera::<v4l2::SimV4l2Bus>::get_control;
    let _: fn(&mut v4l2::V4l2Camera<v4l2::SimV4l2Bus>, u32, i32) -> Result<(), v4l2::V4l2Error> =
        v4l2::V4l2Camera::<v4l2::SimV4l2Bus>::set_control;
    let _ = v4l2::V4l2ControlKind::Integer;
    let desc = v4l2::V4l2ControlDesc::new(
        0x0098_0900,
        v4l2::V4l2ControlKind::Integer,
        0,
        255,
        1,
        128,
        false,
    );
    let _ = desc.clamp_value(128);
    let _ = v4l2::V4l2ControlTable::new;
    let default_v4l2_cfg = v4l2::V4l2CameraConfig::default();
    let _: v4l2::V4l2HardwarePresets = default_v4l2_cfg.presets;
    let _: usize = v4l2::MAX_XU_PAYLOAD_LEN;
    let _: [v4l2::BrioFov; 3] = [
        v4l2::BrioFov::Narrow65,
        v4l2::BrioFov::Medium78,
        v4l2::BrioFov::Wide90,
    ];
    let _: [v4l2::IrEmitterMode; 3] = [
        v4l2::IrEmitterMode::Auto,
        v4l2::IrEmitterMode::On,
        v4l2::IrEmitterMode::Off,
    ];
    let _: [v4l2::UvcXuRequest; 8] = [
        v4l2::UvcXuRequest::SetCur,
        v4l2::UvcXuRequest::GetCur,
        v4l2::UvcXuRequest::GetMin,
        v4l2::UvcXuRequest::GetMax,
        v4l2::UvcXuRequest::GetRes,
        v4l2::UvcXuRequest::GetLen,
        v4l2::UvcXuRequest::GetInfo,
        v4l2::UvcXuRequest::GetDef,
    ];
    let _ = v4l2::UvcExtensionUnit {
        unit_id: 10,
        guid: [0; 16],
        num_controls: 1,
        controls_bitmap: vec![1],
    };
    let _ = supervisor::V4l2Source::<v4l2::SimV4l2Bus>::new;
    let _ = supervisor::V4l2Source::<v4l2::SimV4l2Bus>::from_config;
    #[cfg(target_os = "linux")]
    {
        let _ = v4l2::NativeV4l2Bus::new;
        let _ = supervisor::V4l2Source::<v4l2::NativeV4l2Bus>::from_config;
    }
}

async fn serve_source_signature<S: supervisor::CameraSource>(
    source: S, cfg: &config::Config, out: &mut dyn Write,
) -> Result<S, supervisor::RunError> {
    supervisor::serve_source(source, cfg, None, std::future::ready(()), out).await
}

#[test]
fn camera_source_seam_public_entry_points_remain_reachable() {
    struct NoopBody;
    impl<S: supervisor::CameraSession> supervisor::SessionBody<S, ()> for NoopBody {
        fn run(
            self, _session: &mut S,
        ) -> impl std::future::Future<Output = Result<(), supervisor::CameraError>> + Send {
            std::future::ready(Ok(()))
        }
    }

    fn accepts_session<S: supervisor::CameraSession>() {}
    fn accepts_source<S: supervisor::CameraSource>() {
        let _ = supervisor::Supervisor::<S>::from_source;
        let _ = serve_source_signature::<S>;
    }
    fn accepts_sony_factory<F: supervisor::CameraFactory>() {
        accepts_source::<supervisor::SonySource<F>>();
        let _ = supervisor::SonySource::<F>::new;
        let _ = supervisor::SonySource::<F>::with_configs;
        let _ = supervisor::SonySource::<F>::into_factory;
    }
    fn accepts_body<S: supervisor::CameraSession, R: Send, B: supervisor::SessionBody<S, R>>() {}

    let caps = supervisor::SourceCapabilities {
        live_view: true,
        still_capture: false,
        telemetry: false,
    };
    let summary = supervisor::ProbeSummary {
        protocol_label: "V4L2",
        capabilities: caps,
        battery: None,
        negotiated_format: Some("1280x720 YUYV @ 30fps".into()),
    };
    let still = supervisor::StillObject {
        object_format: 0x3801,
        data: Vec::new(),
    };
    let _ = (summary, still);
    let err = supervisor::CameraError::StillUnsupported;
    assert!(err.is_non_fatal_still());
    assert!(!err.is_handshake_refusal());
    accepts_session::<supervisor::SonySession<ptp::session::Session<transport::sim::SimCamera>>>();
    accepts_body::<
        supervisor::SonySession<ptp::session::Session<transport::sim::SimCamera>>,
        (),
        NoopBody,
    >();
    let _ = accepts_sony_factory::<DummyFactory>;
}

struct DummyFactory;
impl supervisor::CameraFactory for DummyFactory {
    type Camera = transport::sim::SimCamera;
    type Session = ptp::session::Session<Self::Camera>;

    fn connect(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<Self::Camera>, supervisor::OpenError>> + Send
    {
        std::future::ready(Ok(None))
    }
    fn session(
        &self, camera: Self::Camera, cfg: ptp::session::SessionConfig,
        clock: fn() -> std::time::Instant,
    ) -> Self::Session {
        Self::Session::new(camera, cfg).with_clock(clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }
    fn release(&mut self, _camera: Self::Camera) {}
    async fn pause(&self, _delay: std::time::Duration) {}
}

type ResampleIntoFn =
    fn(&mut media::PcmResampler, &[i16], &mut Vec<i16>) -> Result<(), media::AudioError>;

#[test]
fn audio_pcmu_public_entry_points_remain_reachable() {
    let _: u32 = media::PCMU_SAMPLE_RATE;
    let _: usize = media::PCMU_FRAME_SAMPLES;
    let _: fn(i16) -> u8 = media::encode_ulaw_sample;
    let _: fn(u8) -> i16 = media::decode_ulaw_sample;
    let _: fn(&[i16], &mut Vec<u8>) = media::encode_ulaw_into;
    let _: fn(&[u8], &mut Vec<i16>) = media::decode_ulaw_into;
    let _: fn(u32, u8) -> Result<media::PcmResampler, media::AudioError> = media::PcmResampler::new;
    let _: fn(&media::PcmResampler) -> u32 = media::PcmResampler::input_rate_hz;
    let _: fn(&media::PcmResampler) -> u8 = media::PcmResampler::channels;
    let _: fn(&mut media::PcmResampler) = media::PcmResampler::reset;
    let _: ResampleIntoFn = media::PcmResampler::resample_into;
    let _: fn(i16) -> u8 = media::audio::encode_ulaw_sample;

    let _: u8 = rtp::audio::PAYLOAD_TYPE;
    let _: u32 = rtp::audio::CLOCK_RATE_HZ;
    let _: [usize; 3] = [
        rtp::audio::DEFAULT_PACKET_BYTES,
        rtp::audio::MIN_PACKET_BYTES,
        rtp::audio::MAX_PACKET_BYTES,
    ];
    let _: fn(rtp::StreamConfig, u32) -> Result<rtp::PcmuPacketizer, rtp::PcmuError> =
        rtp::PcmuPacketizer::new;
    let _: fn(rtp::StreamConfig, u32, usize) -> Result<rtp::PcmuPacketizer, rtp::PcmuError> =
        rtp::PcmuPacketizer::with_packet_bytes;
    let _: fn(&rtp::PcmuPacketizer) -> usize = rtp::PcmuPacketizer::packet_bytes;
    let _: fn(&rtp::PcmuPacketizer) -> u16 = rtp::PcmuPacketizer::next_sequence;
    let _: fn(&rtp::PcmuPacketizer) -> u32 = rtp::PcmuPacketizer::next_timestamp;
    let _: fn(&rtp::PcmuPacketizer) -> usize = rtp::PcmuPacketizer::pending_len;
    let _: fn(&mut rtp::PcmuPacketizer) = rtp::PcmuPacketizer::reset;
    let _: fn(&mut rtp::PcmuPacketizer, &[u8], &mut rtp::PacketPool) =
        rtp::PcmuPacketizer::packetize;
    let _: fn(rtp::StreamConfig, u32) -> Result<rtp::audio::PcmuPacketizer, rtp::audio::PcmuError> =
        rtp::audio::PcmuPacketizer::new;
}

#[test]
fn onvif_ptz_and_imaging_public_entry_points_remain_reachable() {
    use onvif::{imaging, ptz};

    fn accepts_ptz_controller<T: ptz::PtzController>() {}
    fn accepts_imaging_controller<T: imaging::ImagingController>() {}

    let _: [&str; 2] = [ptz::NS_PTZ, ptz::PTZ_PATH];
    let _: usize = ptz::MAX_PRESETS;
    accepts_ptz_controller::<ptz::FakePtzController>();
    let _: fn(&ptz::FakePtzController, &str, &str) -> Result<(), ptz::PtzError> =
        ptz::PtzController::remove_preset;
    let _: fn(f32, f32, f32) -> Result<ptz::PtzPosition, ptz::PtzError> = ptz::PtzPosition::new;
    let _: fn(f32, f32, f32) -> Result<ptz::PtzTranslation, ptz::PtzError> =
        ptz::PtzTranslation::new;
    let _: fn(f32, f32, f32) -> Result<ptz::PtzVelocity, ptz::PtzError> = ptz::PtzVelocity::new;
    let _: fn(f32, f32, f32) -> Result<ptz::PtzSpeed, ptz::PtzError> = ptz::PtzSpeed::new;
    let _ = ptz::PtzCapabilities::default();
    let _ = ptz::PtzStatus::default();
    let _: fn(String, String, ptz::PtzPosition) -> Result<ptz::PtzPreset, ptz::PtzError> =
        ptz::PtzPreset::new;
    let _: fn(&[u8]) -> Result<ptz::PtzRequest, ptz::PtzFault> = ptz::parse_ptz_request;
    let _: fn(&[u8], &dyn ptz::PtzController) -> Result<String, ptz::PtzFault> =
        ptz::handle_ptz_request;

    let _: [&str; 2] = [imaging::NS_IMAGING, imaging::IMAGING_PATH];
    accepts_imaging_controller::<imaging::FakeImagingController>();
    let _: fn(f32, f32) -> Result<imaging::FloatRange, imaging::ImagingError> =
        imaging::FloatRange::new;
    let _ = imaging::ImagingSettings::default();
    let _ = imaging::ImagingOptions::default();
    let _ = imaging::ImagingStatus::default();
    let _: fn(&[u8]) -> Result<imaging::ImagingRequest, imaging::ImagingFault> =
        imaging::parse_imaging_request;
    let _: fn(&[u8], &dyn imaging::ImagingController) -> Result<String, imaging::ImagingFault> =
        imaging::handle_imaging_request;
    let _: fn(
        onvif::service::OnvifService,
        std::sync::Arc<dyn ptz::PtzController>,
    ) -> onvif::service::OnvifService = onvif::service::OnvifService::with_ptz;
    let _: fn(
        onvif::service::OnvifService,
        std::sync::Arc<dyn imaging::ImagingController>,
    ) -> onvif::service::OnvifService = onvif::service::OnvifService::with_imaging;
    accepts_ptz_controller::<supervisor::CameraControl>();
    accepts_imaging_controller::<supervisor::CameraControl>();
    let _ = supervisor::ControlCapabilities::default();
    let _: fn(&supervisor::Control) -> supervisor::CameraControl =
        supervisor::Control::camera_control;
    let _ = transport::sim::sony::sony_camera_with_imaging;
}

async fn canon_signature(
    session: &mut ptp::session::Session<transport::sim::SimCamera>,
) -> Result<(), canon::CanonError> {
    canon::CanonCamera::run(session, canon::CanonConfig::default(), async |_| Ok(())).await
}

#[test]
fn canon_ptp_public_entry_points_remain_reachable() {
    let _: u16 = canon::VENDOR_ID;
    let _: [u16; 12] = [
        canon::op::GET_OBJECT,
        canon::op::REMOTE_RELEASE,
        canon::op::SET_DEVICE_PROP_VALUE_EX,
        canon::op::SET_REMOTE_MODE,
        canon::op::SET_EVENT_MODE,
        canon::op::GET_EVENT_DATA,
        canon::op::TRANSFER_COMPLETE,
        canon::op::CANCEL_TRANSFER,
        canon::op::KEEP_DEVICE_ON,
        canon::op::REMOTE_RELEASE_ON,
        canon::op::REMOTE_RELEASE_OFF,
        canon::op::GET_VIEWFINDER_DATA,
    ];
    let _: [u32; 2] = [
        canon::release_button::HALF_PRESS,
        canon::release_button::FULL_PRESS,
    ];
    let _: [ptp::DevicePropCode; 3] = [
        canon::prop::BATTERY_LEVEL,
        canon::prop::EVF_OUTPUT_DEVICE,
        canon::prop::EVF_MODE,
    ];
    let _: [u32; 3] = [
        canon::evf_output::OFF,
        canon::evf_output::TFT,
        canon::evf_output::PC,
    ];
    let _: [u16; 5] = [
        canon::battery::LOW,
        canon::battery::HALF,
        canon::battery::FULL,
        canon::battery::THREE_QUARTERS,
        canon::battery::QUARTER,
    ];
    let _: [u32; 4] = [
        canon::event::OBJECT_ADDED_EX,
        canon::event::REQUEST_OBJECT_TRANSFER,
        canon::event::PROP_VALUE_CHANGED,
        canon::event::OBJECT_ADDED_EX64,
    ];
    let _: [u16; 2] = [canon::response::DEVICE_BUSY, canon::response::EVF_NOT_READY];
    let _: [usize; 4] = [
        canon::MAX_LIVE_VIEW_BYTES,
        canon::MAX_STILL_BYTES,
        canon::MAX_EVENT_RECORD_BYTES,
        canon::MAX_EVENT_RECORDS,
    ];
    let mut cfg = canon::CanonConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
    )
    .with_capture_timeout(std::time::Duration::from_secs(15));
    assert!(!cfg.allow_mtp_alias);
    cfg.allow_mtp_alias = true;
    assert!(cfg.allow_mtp_alias);
    assert!(!canon::CanonConfig::default().allow_mtp_alias);
    let _ = canon::CapturedStill {
        handle: 1,
        object_format: 0x3801,
        data: Vec::new(),
    };
    let _ = canon::EventBatch::default();
    let _ = canon::CanonError::Unsupported;
    let _: fn(&[u8]) -> canon::EventBatch = canon::parse_events;
    let _: fn(Vec<u8>) -> Result<Vec<u8>, canon::LiveViewError> = canon::validate_live_view_jpeg;
    let _: fn(&[u8]) -> Result<Vec<u8>, canon::LiveViewError> = canon::decode_live_view_frame;
    let _ = canon_signature;
}

#[test]
fn multi_vendor_usb_public_entry_points_remain_reachable() {
    struct MinimalRawDevice;
    impl transport::usb::RawDevice for MinimalRawDevice {
        type Port = transport::usb::nusb_backend::NusbPort;

        fn configuration(&self) -> Result<Vec<u8>, transport::usb::UsbError> {
            Err(transport::usb::UsbError::Disconnected)
        }

        fn claim(
            self, _endpoints: &transport::usb::descriptors::Endpoints,
        ) -> impl std::future::Future<Output = Result<Self::Port, transport::usb::UsbError>> + Send
        {
            std::future::ready(Err(transport::usb::UsbError::Disconnected))
        }
    }

    let _: [u16; 4] = [
        transport::usb::SONY_VENDOR_ID,
        transport::usb::CANON_VENDOR_ID,
        transport::usb::NIKON_VENDOR_ID,
        transport::usb::FUJIFILM_VENDOR_ID,
    ];
    let _: fn(u16) -> Option<transport::usb::UsbVendor> = transport::usb::UsbVendor::from_vendor_id;
    let _: fn(transport::usb::UsbVendor) -> &'static str = transport::usb::UsbVendor::as_str;
    let _: fn(&transport::usb::CameraInfo) -> Option<transport::usb::UsbVendor> =
        transport::usb::CameraInfo::vendor;

    let raw = MinimalRawDevice;
    assert_eq!(transport::usb::RawDevice::vendor_id(&raw), None);
}

async fn fujifilm_signature(
    session: &mut ptp::session::Session<transport::sim::SimCamera>,
) -> Result<(), fujifilm::FujifilmError> {
    fujifilm::FujifilmCamera::run(session, fujifilm::FujifilmConfig::default(), async |_| {
        Ok(())
    })
    .await
}

#[test]
fn fujifilm_ptp_public_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}

    let _: u16 = fujifilm::VENDOR_ID;
    let _: [u16; 7] = [
        fujifilm::op::GET_OBJECT_INFO,
        fujifilm::op::GET_OBJECT,
        fujifilm::op::GET_THUMB,
        fujifilm::op::INITIATE_CAPTURE,
        fujifilm::op::GET_DEVICE_PROP_DESC,
        fujifilm::op::GET_DEVICE_PROP_VALUE,
        fujifilm::op::SET_DEVICE_PROP_VALUE,
    ];
    let _: [ptp::DevicePropCode; 4] = [
        fujifilm::prop::BATTERY_LEVEL,
        fujifilm::prop::CAPTURE_STATE,
        fujifilm::prop::USB_MODE,
        fujifilm::prop::TETHER_MODE,
    ];
    let _: u32 = fujifilm::handle::LIVE_VIEW;
    let _: [u32; 2] = [fujifilm::usb_mode::CAMERA, fujifilm::usb_mode::PC_TETHER];
    let _: [u32; 2] = [
        fujifilm::tether_mode::OFF,
        fujifilm::tether_mode::PC_LIVE_VIEW,
    ];
    let _: [u32; 3] = [
        fujifilm::capture_state::IDLE,
        fujifilm::capture_state::BUSY,
        fujifilm::capture_state::IMAGE_READY,
    ];
    let _: [u16; 4] = [
        fujifilm::event::OBJECT_ADDED,
        fujifilm::event::DEVICE_PROP_CHANGED,
        fujifilm::event::REQUEST_OBJECT_TRANSFER,
        fujifilm::event::CAPTURE_COMPLETE,
    ];
    let _: [u16; 5] = [
        fujifilm::response::OPERATION_NOT_SUPPORTED,
        fujifilm::response::INVALID_OBJECT_HANDLE,
        fujifilm::response::DEVICE_PROP_NOT_SUPPORTED,
        fujifilm::response::NO_THUMBNAIL_PRESENT,
        fujifilm::response::DEVICE_BUSY,
    ];
    let _: [usize; 2] = [fujifilm::MAX_LIVE_VIEW_BYTES, fujifilm::MAX_EVENT_RECORDS];
    let mut cfg = fujifilm::FujifilmConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(15),
    );
    assert!(!cfg.allow_mtp_alias);
    cfg.allow_mtp_alias = true;
    assert!(cfg.allow_mtp_alias);
    assert!(!fujifilm::FujifilmConfig::default().allow_mtp_alias);
    accepts_type::<fujifilm::CapturedStill>();
    let _ = fujifilm::LiveViewMethod::Auto;
    let _ = fujifilm::FujifilmError::Unsupported;
    let _: fn(&[u8]) -> Result<ptp::DeviceInfo, ptp::CodecError> = fujifilm::parse_device_info;
    let _: fn(&[u8]) -> Result<ptp::DevicePropDesc, ptp::CodecError> =
        fujifilm::parse_device_prop_desc;
    let _: fn(&[u8]) -> Result<ptp::ObjectInfo, ptp::CodecError> = fujifilm::parse_object_info;
    let _: fn(&[u8]) -> Result<u32, fujifilm::PropParseError> = fujifilm::parse_prop_scalar;
    let _: fn(&[u8]) -> Result<Vec<fujifilm::FujifilmEvent>, fujifilm::EventParseError> =
        fujifilm::parse_events;
    let _: fn(&ptp::session::Event) -> fujifilm::FujifilmEvent = fujifilm::classify_event;
    let _: fn(Vec<u8>) -> Result<Vec<u8>, fujifilm::LiveViewError> =
        fujifilm::validate_live_view_jpeg;
    let _: fn(&[u8]) -> Result<Vec<u8>, fujifilm::LiveViewError> = fujifilm::decode_live_view_frame;
    let _ = fujifilm_signature;
}

async fn nikon_signature(
    session: &mut ptp::session::Session<transport::sim::SimCamera>,
) -> Result<(), nikon::NikonError> {
    nikon::NikonCamera::run(session, nikon::NikonConfig::default(), async |_| Ok(())).await
}

#[test]
fn nikon_ptp_public_entry_points_remain_reachable() {
    let _: u16 = nikon::VENDOR_ID;
    let _: u32 = nikon::SDRAM_OBJECT_HANDLE;
    let _: [u16; 15] = [
        nikon::op::GET_OBJECT_INFO,
        nikon::op::GET_OBJECT,
        nikon::op::DELETE_OBJECT,
        nikon::op::GET_DEVICE_PROP_VALUE,
        nikon::op::SET_DEVICE_PROP_VALUE,
        nikon::op::INITIATE_CAPTURE_REC_IN_SDRAM,
        nikon::op::AF_DRIVE,
        nikon::op::CHANGE_CAMERA_MODE,
        nikon::op::DELETE_IMAGE_SDRAM,
        nikon::op::GET_EVENT,
        nikon::op::DEVICE_READY,
        nikon::op::START_LIVE_VIEW,
        nikon::op::END_LIVE_VIEW,
        nikon::op::GET_LIVE_VIEW_IMG,
        nikon::op::INITIATE_CAPTURE_REC_IN_MEDIA,
    ];
    let _: [ptp::DevicePropCode; 5] = [
        nikon::prop::BATTERY_LEVEL,
        nikon::prop::RECORDING_MEDIA,
        nikon::prop::LIVE_VIEW_STATUS,
        nikon::prop::LIVE_VIEW_PROHIBIT,
        nikon::prop::APPLICATION_MODE,
    ];
    let _: [u8; 3] = [
        nikon::recording_media::CARD,
        nikon::recording_media::SDRAM,
        nikon::recording_media::CARD_AND_SDRAM,
    ];
    let _: [u16; 6] = [
        nikon::event::OBJECT_ADDED,
        nikon::event::DEVICE_PROP_CHANGED,
        nikon::event::CAPTURE_COMPLETE,
        nikon::event::OBJECT_ADDED_IN_SDRAM,
        nikon::event::CAPTURE_COMPLETE_REC_IN_SDRAM,
        nikon::event::ADVANCED_TRANSFER,
    ];
    let _: [u16; 6] = [
        nikon::response::DEVICE_BUSY,
        nikon::response::HARDWARE_ERROR,
        nikon::response::OUT_OF_FOCUS,
        nikon::response::CHANGE_CAMERA_MODE_FAILED,
        nikon::response::INVALID_STATUS,
        nikon::response::NOT_LIVE_VIEW,
    ];
    let _: [usize; 4] = [
        nikon::MAX_LIVE_VIEW_BYTES,
        nikon::MAX_LIVE_VIEW_HEADER_BYTES,
        nikon::MAX_EVENT_RECORDS,
        nikon::MAX_STILL_BYTES,
    ];
    let mut cfg = nikon::NikonConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(15),
    );
    assert!(!cfg.allow_mtp_alias);
    cfg.allow_mtp_alias = true;
    assert!(cfg.allow_mtp_alias);
    assert!(!nikon::NikonConfig::default().allow_mtp_alias);
    let _ = nikon::EventBatch::default();
    let _ = nikon::NikonError::Unsupported;
    let _ = nikon::CapturedStill {
        handle: nikon::SDRAM_OBJECT_HANDLE,
        data: Vec::new(),
    };
    let _: fn(&[u8]) -> nikon::EventBatch = nikon::parse_events;
    let _: fn(Vec<u8>) -> Result<Vec<u8>, nikon::LiveViewError> = nikon::validate_live_view_jpeg;
    let _: fn(&[u8]) -> Result<Vec<u8>, nikon::LiveViewError> = nikon::decode_live_view_frame;
    let _ = nikon_signature;
}

#[test]
fn sony_v300_public_entry_points_remain_reachable() {
    fn accepts_type<T>() {}

    let _ = sony::SonyError::ValueNotAllowed {
        code: sony::prop::SILENT_MODE,
    };
    let _ = sony::SonyError::SilentStateUnconfirmed;
    let _: bool = sony::Quirks::default().usb_pd_capable;
    let _: [ptp::DevicePropCode; 7] = [
        sony::prop::POWER_SOURCE,
        sony::prop::SILENT_MODE,
        sony::prop::SHUTTER_TYPE,
        sony::prop::USB_POWER_SUPPLY,
        sony::prop::TOTAL_BATTERY_REMAINING,
        sony::prop::TOTAL_BATTERY_LEVEL_INDICATOR,
        sony::prop::CAMERA_POWER_STATUS,
    ];
    let _: [sony::Capability; 2] = [
        sony::Capability::SilentShooting,
        sony::Capability::UsbPowerSupply,
    ];
    accepts_type::<sony::PropertyAccess>();
    accepts_type::<sony::UsbPowerStatus>();
    accepts_type::<sony::SilentShooting>();
    accepts_type::<sony::SilentMode>();
    accepts_type::<sony::ShutterType>();
    accepts_type::<sony::LiveViewHeader>();
    let _: fn(&sony::SonyProperty) -> sony::PropertyAccess = sony::SonyProperty::access;
    let _: fn(&sony::SonyProperty) -> bool = sony::SonyProperty::is_display_only;
    let _: fn(&sony::SonyProperty) -> bool = sony::SonyProperty::is_currently_writable;
    let _: fn(&sony::SonyProperty, &ptp::Value) -> bool = sony::SonyProperty::allows_set;
    let _: fn(&sony::SonyForm, &ptp::Value) -> bool = sony::SonyForm::allows_set;
    let _: fn(&sony::SonyForm) -> &[ptp::Value] = sony::SonyForm::settable_values;
    let _: fn(&sony::SonyForm) -> &[ptp::Value] = sony::SonyForm::reported_values;
    let _: fn(&[u8]) -> Result<sony::LiveViewHeader, sony::LiveViewError> =
        sony::parse_v300_live_view_header;
    let _: fn(u8) -> sony::SilentMode = sony::SilentMode::from_raw;
    let _: fn(u8) -> sony::ShutterType = sony::ShutterType::from_raw;
    let _: fn(&sony::PropertyTable, sony::Quirks) -> sony::UsbPowerStatus =
        sony::UsbPowerStatus::read;
    let _: fn(&sony::PropertyTable) -> Option<sony::SilentShooting> = sony::SilentShooting::read;
    let _ = sony_v300_signature;
}

type PendingRtspPair = (
    rtsp::RtspServer<rtsp::source::ScriptedSource>,
    rtsp::StreamPublisher<rtsp::source::ScriptedSource>,
);
type BindPendingListenerFn = fn(
    std::net::TcpListener,
    rtsp::digest::Credentials,
    rtsp::ServerConfig,
) -> Result<PendingRtspPair, rtsp::ServerError>;

#[test]
fn discovery_dispatcher_and_listener_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}

    accepts_type::<onvif::discovery::DispatcherConfig>();
    accepts_type::<onvif::discovery::DispatcherError>();
    accepts_type::<onvif::discovery::EndpointHandle>();
    let _: usize = onvif::discovery::MAX_ENDPOINTS;
    let _: fn(
        Vec<onvif::discovery::Config>,
    )
        -> Result<onvif::discovery::DispatcherConfig, onvif::discovery::DispatcherError> =
        onvif::discovery::DispatcherConfig::new;
    let _: fn(
        std::net::TcpListener,
        std::sync::Arc<onvif::service::OnvifService>,
        onvif::http::HttpLimits,
    ) -> Result<onvif::http::HttpServer, onvif::http::ServerError> =
        onvif::http::HttpServer::start_listener;
    let _: BindPendingListenerFn =
        rtsp::RtspServer::<rtsp::source::ScriptedSource>::bind_pending_listener;
}

async fn sony_v300_signature(
    session: &mut ptp::session::Session<transport::sim::SimCamera>,
) -> Result<(), sony::SonyError> {
    sony::SonyCamera::run(session, sony::SonyConfig::default(), async |camera| {
        let _: sony::UsbPowerStatus = camera.usb_power_status();
        let _: Option<sony::SilentShooting> = camera.silent_shooting();
        camera.set_silent_shooting(true).await
    })
    .await
}

fn assert_config_structs_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let config::SubStreamConfig { enabled, .. } = config::SubStreamConfig::default();
    assert!(!enabled);
    let config::Streams { frame_rate, .. } = config::Streams::default();
    assert_eq!(frame_rate, 15);
    let config::CameraConfig { stream, .. } = config::CameraConfig::default();
    assert_eq!(stream, config::V4l2StreamKind::Rgb);
    let config::DetectConfig { enabled, .. } = config::DetectConfig::default();
    assert!(!enabled);
    let config::MqttConfig { enabled, .. } = config::MqttConfig::default();
    assert!(!enabled);
    let config::EventsConfig { enabled, .. } = config::EventsConfig::default();
    assert!(!enabled);
    let config::Config { rtsp_port, .. } = config::Config::generate()?;
    assert_eq!(rtsp_port, 8554);
    Ok(())
}

fn assert_supervisor_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let Err(sup_err) = supervisor::Supervisor::new(
        DummyFactory,
        sony::SonyConfig::default(),
        ptp::session::SessionConfig::default(),
        std::time::Duration::ZERO,
    ) else {
        return Err("zero frame interval must fail".into());
    };
    assert!(matches!(
        sup_err,
        supervisor::SupervisorError::FrameInterval
    ));
    let Ok((_, control)) = supervisor::Supervisor::new(
        DummyFactory,
        sony::SonyConfig::default(),
        ptp::session::SessionConfig::default(),
        std::time::Duration::from_millis(100),
    ) else {
        return Err("valid frame interval must succeed".into());
    };
    assert_eq!(control.status(), supervisor::CameraStatus::Disconnected);
    let supervisor::CounterSnapshot { frames_fetched, .. } = control.counters();
    assert_eq!(frames_fetched, 0);
    Ok(())
}

fn assert_cli_and_service_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let Err(parse_err) = cli::Options::parse(["--unknown".into()]) else {
        return Err("unknown option must fail".into());
    };
    assert!(matches!(parse_err, cli::ParseError::Invalid));
    let cli::Options {
        command, report, ..
    } = cli::Options::parse(["--version".into()])?;
    assert!(!report);
    assert_eq!(command, cli::Command::Version);
    let args = ["detect".into(), "verify-model".into(), "model.onnx".into()];
    let cli::Options { command, .. } = cli::Options::parse(args)?;
    assert!(matches!(
        command,
        cli::Command::Detect {
            action: cli::DetectAction::VerifyModel { .. },
        }
    ));
    Ok(())
}

fn assert_media_and_transport_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let Err(frame_err) = media::I420Frame::new(0, 0) else {
        return Err("zero frame dimensions must fail".into());
    };
    assert!(matches!(
        frame_err,
        media::FrameError::InvalidDimensions { .. }
    ));
    let payload = media::FramePayload::jpeg(std::sync::Arc::from([0xFF_u8, 0xD8]), 2, 2)?;
    assert!(matches!(payload, media::FramePayload::Jpeg { .. }));
    assert_eq!(media::Profile::default(), media::Profile::Baseline);
    let enc_cfg = media::EncoderConfig {
        width: 16,
        height: 16,
        fps: 15,
        bitrate_bps: 200_000,
        keyframe_interval: 30,
        profile: media::Profile::Baseline,
    };
    let Err(enc_err) = (media::EncoderConfig { fps: 0, ..enc_cfg }).level_idc() else {
        return Err("zero fps must fail".into());
    };
    assert!(matches!(enc_err, media::EncodeError::InvalidFrameRate(0)));
    assert_eq!(enc_err.reason(), "invalid_frame_rate");
    let media::EncodedFrame { keyframe, .. } = media::EncodedFrame::new(true);
    assert!(keyframe);
    assert_eq!(
        media::EncoderPreference::default(),
        media::EncoderPreference::Software
    );
    let configured = media::configure_encoder(enc_cfg, media::EncoderPreference::Software, None)?;
    assert!(matches!(configured, media::ConfiguredEncoder::Software(_)));
    Ok(())
}

fn assert_detect_and_discovery_structs_non_exhaustive() {
    let mut mqtt_cfg = detect::MqttConfig::new(
        config::Secret::new("synthetic-user".into()),
        config::Secret::new("synthetic-pass".into()),
        "tethercam-test",
        "tethercam_test",
        "run1",
    );
    let default_ttl: std::time::Duration = mqtt_cfg.event_ttl;
    assert_eq!(default_ttl, detect::mqtt::DEFAULT_EVENT_TTL);
    mqtt_cfg.event_ttl = std::time::Duration::from_secs(60);
    assert_eq!(mqtt_cfg.event_ttl, std::time::Duration::from_secs(60));
    let detect::MqttConfig { topic_prefix, .. } = mqtt_cfg;
    assert_eq!(topic_prefix, detect::mqtt::DEFAULT_TOPIC_PREFIX);

    let detect::MqttStats { events_dropped, .. } = detect::MqttStats::default();
    assert_eq!(events_dropped, 0);

    let _: fn(detect::MqttEvent) -> u64 =
        |detect::MqttEvent {
             captured_mono_ms, ..
         }| captured_mono_ms;
    let still = detect::MqttEventStill::new(
        "run-1-person-1".into(),
        detect::ObjectClass::Person,
        0.9,
        1_750_000_000_000,
        1024,
        680,
        12_345,
        "/tethercam/event-snapshot".into(),
    );
    let detect::MqttEventStill { event_id, .. } = still;
    assert_eq!(event_id, "run-1-person-1");

    #[cfg(feature = "detect-onnx")]
    {
        let onnx_cfg = detect::onnx::OnnxConfig::new(
            std::path::PathBuf::from("model.onnx"),
            [0_u8; 32],
            detect::onnx::ModelFormat::NanoDetPlus320,
        );
        let detect::onnx::OnnxConfig { num_threads, .. } = onnx_cfg;
        assert_eq!(num_threads, detect::onnx::DEFAULT_NUM_THREADS);
        let detect::onnx::DecodeOptions { max_detections, .. } =
            detect::onnx::DecodeOptions::default();
        assert_eq!(max_detections, detect::onnx::DEFAULT_MAX_DETECTIONS);
    }

    #[cfg(feature = "mqtt-tls")]
    {
        let tls_cfg = detect::mqtt_tls::MqttTlsConfig::new("broker.example.test", 8883);
        let detect::mqtt_tls::MqttTlsConfig { broker_port, .. } = tls_cfg;
        assert_eq!(broker_port, 8883);
    }

    let onvif::discovery::Stats { received, .. } = onvif::discovery::Stats::default();
    assert_eq!(received, 0);
}

#[deny(unreachable_patterns)]
fn guard_cli_enums() {
    let _: fn(cli::Error) -> &'static str = |v| match v {
        cli::Error::Report(..) => "report",
        cli::Error::Arguments(..) => "arguments",
        cli::Error::Service(..) => "service",
        cli::Error::Config(..) => "config",
        cli::Error::Io(..) => "io",
        cli::Error::NoCamera => "no_camera",
        cli::Error::Open(..) => "open",
        cli::Error::Probe(..) => "probe",
        cli::Error::FirstFrame(..) => "first_frame",
        cli::Error::Clock => "clock",
        cli::Error::Ports => "ports",
        cli::Error::Interface => "interface",
        cli::Error::IccUnavailable => "icc_unavailable",
        cli::Error::V4l2UnsupportedOnPlatform => "v4l2_unsupported_on_platform",
        cli::Error::MultiCameraUnsupported => "multi_camera_unsupported",
        cli::Error::VaapiUnavailable => "vaapi_unavailable",
        cli::Error::OnnxUnavailable => "onnx_unavailable",
        #[cfg(feature = "detect-onnx")]
        cli::Error::Model(..) => "model",
        cli::Error::IccFailed => "icc_failed",
        cli::Error::Quarantined => "quarantined",
        #[cfg(feature = "macos-icc")]
        cli::Error::QuarantinedReport(..) => "quarantined_report",
        cli::Error::QuarantinedProbe(..) => "quarantined_probe",
        cli::Error::Simulator => "simulator",
        cli::Error::Runtime(..) => "runtime",
        cli::Error::Status(..) => "status",
        _ => "other",
    };
    let _: fn(cli::StatusError) -> &'static str = |v| match v {
        cli::StatusError::Connect => "connect",
        cli::StatusError::Timeout => "timeout",
        cli::StatusError::Unauthorized => "unauthorized",
        cli::StatusError::UnexpectedStatus(..) => "unexpected_status",
        cli::StatusError::InvalidResponse => "invalid_response",
        cli::StatusError::Entropy => "entropy",
        cli::StatusError::Io => "io",
        cli::StatusError::Slot { .. } => "slot",
        _ => "other",
    };
    let _: fn(cli::FirstFrameCause) -> &'static str = |v| match v {
        cli::FirstFrameCause::NotRemote => "not_remote",
        cli::FirstFrameCause::Refused => "refused",
        cli::FirstFrameCause::LiveViewUnavailable => "live_view_unavailable",
        cli::FirstFrameCause::NotReady => "not_ready",
        cli::FirstFrameCause::NoFrame => "no_frame",
        cli::FirstFrameCause::Timeout => "timeout",
        cli::FirstFrameCause::Disconnected => "disconnected",
        cli::FirstFrameCause::Transport => "transport",
        cli::FirstFrameCause::Busy => "busy",
        cli::FirstFrameCause::Permission => "permission",
        cli::FirstFrameCause::Rejected => "rejected",
        cli::FirstFrameCause::Protocol => "protocol",
        cli::FirstFrameCause::Decode => "decode",
        cli::FirstFrameCause::Encoder => "encoder",
        cli::FirstFrameCause::CloseFailed => "close_failed",
        #[cfg(feature = "macos-icc")]
        cli::FirstFrameCause::NativeDeadline => "native_deadline",
        #[cfg(feature = "macos-icc")]
        cli::FirstFrameCause::Native(..) => "native",
        cli::FirstFrameCause::Quarantined => "quarantined",
        cli::FirstFrameCause::CleanupFailed => "cleanup_failed",
        cli::FirstFrameCause::Framing => "framing",
        cli::FirstFrameCause::Unclassified => "unclassified",
        _ => "other",
    };
    let _: fn(cli::DetectAction) -> &'static str = |v| match v {
        cli::DetectAction::VerifyModel { .. } => "verify_model",
        _ => "other",
    };
    let _: fn(cli::Command) -> &'static str = |v| match v {
        cli::Command::Version => "version",
        cli::Command::Help => "help",
        cli::Command::Setup => "setup",
        cli::Command::Probe => "probe",
        cli::Command::Run => "run",
        cli::Command::Doctor => "doctor",
        cli::Command::Status => "status",
        cli::Command::Cameras { .. } => "cameras",
        cli::Command::Service { .. } => "service",
        cli::Command::Detect { .. } => "detect",
        _ => "other",
    };
    let _: fn(cli::ParseError) -> &'static str = |v| match v {
        cli::ParseError::Invalid => "invalid",
        cli::ParseError::MissingPath => "missing_path",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_config_enums() {
    let _: fn(config::Error) -> &'static str = |v| match v {
        config::Error::Io(..) => "io",
        config::Error::Parse(..) => "parse",
        config::Error::Validation { .. } => "validation",
        config::Error::Permissions => "permissions",
        config::Error::ConfigDirectory => "config_directory",
        config::Error::Random => "random",
        config::Error::Serialize => "serialize",
        _ => "other",
    };
    let _: fn(config::CaptureMode) -> &'static str = |v| match v {
        config::CaptureMode::LiveView => "live_view",
        config::CaptureMode::Still => "still",
        _ => "other",
    };
    let _: fn(config::VideoEncoder) -> &'static str = |v| match v {
        config::VideoEncoder::Software => "software",
        config::VideoEncoder::Auto => "auto",
        config::VideoEncoder::Vaapi => "vaapi",
        config::VideoEncoder::VideoToolbox => "video_toolbox",
        _ => "other",
    };
    let _: fn(config::CameraBackend) -> &'static str = |v| match v {
        config::CameraBackend::Usb => "usb",
        config::CameraBackend::Icc => "icc",
        config::CameraBackend::V4l2 => "v4l2",
        _ => "other",
    };
    let _: fn(config::V4l2StreamKind) -> &'static str = |v| match v {
        config::V4l2StreamKind::Rgb => "rgb",
        config::V4l2StreamKind::Ir => "ir",
        _ => "other",
    };
    let _: fn(config::V4l2PixelFormat) -> &'static str = |v| match v {
        config::V4l2PixelFormat::Auto => "auto",
        config::V4l2PixelFormat::Mjpeg => "mjpeg",
        config::V4l2PixelFormat::Yuyv => "yuyv",
        config::V4l2PixelFormat::Nv12 => "nv12",
        config::V4l2PixelFormat::Grey => "grey",
        _ => "other",
    };
    let _: fn(config::IdleStreaming) -> &'static str = |v| match v {
        config::IdleStreaming::Stop => "stop",
        config::IdleStreaming::KeepWarm => "keep_warm",
        _ => "other",
    };
    let _: fn(config::V4l2IrEmitter) -> &'static str = |v| match v {
        config::V4l2IrEmitter::Auto => "auto",
        config::V4l2IrEmitter::On => "on",
        config::V4l2IrEmitter::Off => "off",
        _ => "other",
    };
    let _: fn(config::DetectModelFormat) -> &'static str = |v| match v {
        config::DetectModelFormat::NanoDetPlus320 => "nanodet_plus_320",
        config::DetectModelFormat::NanoDetPlus416 => "nanodet_plus_416",
        config::DetectModelFormat::YoloxNano416 => "yolox_nano_416",
        _ => "other",
    };
    let _: fn(config::DetectClass) -> &'static str = |v| match v {
        config::DetectClass::Person => "person",
        config::DetectClass::Vehicle => "vehicle",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_media_enums() {
    let _: fn(media::Profile) -> &'static str = |v| match v {
        media::Profile::Baseline => "baseline",
        media::Profile::Main => "main",
        _ => "other",
    };
    let _: fn(media::EncodeError) -> &'static str = |v| match v {
        media::EncodeError::InvalidDimensions { .. } => "invalid_dimensions",
        media::EncodeError::InvalidFrameRate(..) => "invalid_frame_rate",
        media::EncodeError::InvalidBitrate(..) => "invalid_bitrate",
        media::EncodeError::InvalidKeyframeInterval(..) => "invalid_keyframe_interval",
        media::EncodeError::LevelExceeded { .. } => "level_exceeded",
        media::EncodeError::FrameMismatch { .. } => "frame_mismatch",
        media::EncodeError::Backend(..) => "backend",
        _ => "other",
    };
    let _: fn(media::FrameError) -> &'static str = |v| match v {
        media::FrameError::InvalidDimensions { .. } => "invalid_dimensions",
        media::FrameError::OddDimensions { .. } => "odd_dimensions",
        media::FrameError::PlaneTooLarge { .. } => "plane_too_large",
        media::FrameError::StrideTooSmall { .. } => "stride_too_small",
        media::FrameError::ByteLengthMismatch { .. } => "byte_length_mismatch",
        media::FrameError::EmptyPayload => "empty_payload",
        _ => "other",
    };
    let _: fn(media::FramePayload) -> &'static str = |v| match v {
        media::FramePayload::Jpeg { .. } => "jpeg",
        media::FramePayload::Yuyv { .. } => "yuyv",
        media::FramePayload::Nv12 { .. } => "nv12",
        media::FramePayload::Grey8 { .. } => "grey8",
        media::FramePayload::Y16 { .. } => "y16",
        _ => "other",
    };
    let _: fn(media::EncoderPreference) -> &'static str = |v| match v {
        media::EncoderPreference::Software => "software",
        media::EncoderPreference::Auto => "auto",
        media::EncoderPreference::Vaapi => "vaapi",
        media::EncoderPreference::VideoToolbox => "video_toolbox",
        _ => "other",
    };
    let _: fn(media::ConfiguredEncoder) -> &'static str = |v| match v {
        media::ConfiguredEncoder::Software(..) => "software",
        media::ConfiguredEncoder::Vaapi(..) => "vaapi",
        _ => "other",
    };
    let _: fn(media::AudioError) -> &'static str = |v| match v {
        media::AudioError::UnsupportedSampleRate(..) => "unsupported_sample_rate",
        media::AudioError::UnsupportedChannels(..) => "unsupported_channels",
        media::AudioError::MisalignedInterleavedInput { .. } => "misaligned_interleaved_input",
        _ => "other",
    };
    let _: fn(media::JpegError) -> &'static str = |v| match v {
        media::JpegError::Malformed(..) => "malformed",
        media::JpegError::TooLarge { .. } => "too_large",
        media::JpegError::Frame(..) => "frame",
        _ => "other",
    };
    let _: fn(media::PacerError) -> &'static str = |v| match v {
        media::PacerError::InvalidFrameRate(..) => "invalid_frame_rate",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_service_and_detect_enums() {
    let _: fn(service::Action) -> &'static str = |v| match v {
        service::Action::Install => "install",
        service::Action::Uninstall => "uninstall",
        service::Action::Status => "status",
        _ => "other",
    };
    let _: fn(service::Error) -> &'static str = |v| match v {
        service::Error::Io(..) => "io",
        service::Error::Invalid => "invalid",
        service::Error::Conflict => "conflict",
        service::Error::ExecutableAccess => "executable_access",
        service::Error::Manager => "manager",
        service::Error::Config(..) => "config",
        service::Error::Unsupported => "unsupported",
        _ => "other",
    };
    let _: fn(service::Status) -> &'static str = |v| match v {
        service::Status::Absent => "absent",
        service::Status::Unloaded => "unloaded",
        service::Status::Inactive => "inactive",
        service::Status::Active => "active",
        service::Status::Failed => "failed",
        _ => "other",
    };
    let _: fn(detect::ObjectClass) -> &'static str = |v| match v {
        detect::ObjectClass::Person => "person",
        detect::ObjectClass::Vehicle => "vehicle",
        _ => "other",
    };
    // Invariant swap rejects `&[Self; N]` (which would unsized-coerce to `&[Self]` in a typed `let`).
    let mut empty_after_swap = detect::ObjectClass::ALL;
    let mut swapped_all: &[detect::ObjectClass] = &[];
    std::mem::swap(&mut empty_after_swap, &mut swapped_all);
    assert_ne!(swapped_all, []);
}

#[deny(unreachable_patterns)]
fn guard_sony_enums() {
    let _: fn(sony::SonyError) -> &'static str = |v| match v {
        sony::SonyError::Session(..) => "session",
        sony::SonyError::Codec(..) => "codec",
        sony::SonyError::SdioUnsupported => "sdio_unsupported",
        sony::SonyError::UnsupportedProtocol(..) => "unsupported_protocol",
        sony::SonyError::ProtocolRefused { .. } => "protocol_refused",
        sony::SonyError::ExtInfoUnavailable { .. } => "ext_info_unavailable",
        sony::SonyError::UnknownProperty(..) => "unknown_property",
        sony::SonyError::NotWritable(..) => "not_writable",
        sony::SonyError::ValueNotAllowed { .. } => "value_not_allowed",
        sony::SonyError::SilentStateUnconfirmed => "silent_state_unconfirmed",
        sony::SonyError::TypeMismatch { .. } => "type_mismatch",
        sony::SonyError::UnsupportedControl(..) => "unsupported_control",
        sony::SonyError::LiveViewUnsupported => "live_view_unsupported",
        sony::SonyError::CaptureUnsupported => "capture_unsupported",
        sony::SonyError::LiveViewNotReady => "live_view_not_ready",
        sony::SonyError::LiveView(..) => "live_view",
        sony::SonyError::CaptureTimeout { .. } => "capture_timeout",
        sony::SonyError::CaptureRefused { .. } => "capture_refused",
        _ => "other",
    };
    let _: fn(sony::LiveViewError) -> &'static str = |v| match v {
        sony::LiveViewError::TooLarge { .. } => "too_large",
        sony::LiveViewError::Truncated(..) => "truncated",
        sony::LiveViewError::OffsetInsideHeader(..) => "offset_inside_header",
        sony::LiveViewError::OutOfBounds { .. } => "out_of_bounds",
        sony::LiveViewError::NotJpeg => "not_jpeg",
        _ => "other",
    };
    let _: fn(sony::SonyEvent) -> &'static str = |v| match v {
        sony::SonyEvent::PropertyChanged(..) => "property_changed",
        sony::SonyEvent::ObjectAdded { .. } => "object_added",
        sony::SonyEvent::Other(..) => "other_event",
        _ => "other",
    };
    let _: fn(sony::Capability) -> &'static str = |v| match v {
        sony::Capability::LiveView => "live_view",
        sony::Capability::StillCapture => "still_capture",
        sony::Capability::SetProperty => "set_property",
        sony::Capability::Battery => "battery",
        sony::Capability::PriorityMode => "priority_mode",
        sony::Capability::SilentShooting => "silent_shooting",
        sony::Capability::UsbPowerSupply => "usb_power_supply",
        _ => "other",
    };
    let _: fn(sony::Protocol) -> &'static str = |v| match v {
        sony::Protocol::V200 => "v200",
        sony::Protocol::V300 => "v300",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_supervisor_enums() {
    let _: fn(supervisor::OpenError) -> &'static str = |v| match v {
        supervisor::OpenError::Permission => "permission",
        supervisor::OpenError::Mode => "mode",
        supervisor::OpenError::Busy => "busy",
        supervisor::OpenError::Disconnected => "disconnected",
        supervisor::OpenError::Discovery => "discovery",
        supervisor::OpenError::Worker => "worker",
        supervisor::OpenError::Ambiguous => "ambiguous",
        supervisor::OpenError::EmptyListing { .. } => "empty_listing",
        _ => "other",
    };
    let _: fn(supervisor::CameraStatus) -> &'static str = |v| match v {
        supervisor::CameraStatus::Disconnected => "disconnected",
        supervisor::CameraStatus::Ready { .. } => "ready",
        supervisor::CameraStatus::Stopped => "stopped",
        _ => "other",
    };
    let _: fn(supervisor::SupervisorError) -> &'static str = |v| match v {
        supervisor::SupervisorError::FrameInterval => "frame_interval",
        _ => "other",
    };
    let _: fn(supervisor::PipelineError) -> &'static str = |v| match v {
        supervisor::PipelineError::Jpeg(..) => "jpeg",
        supervisor::PipelineError::Encode(..) => "encode",
        supervisor::PipelineError::Pacer(..) => "pacer",
        supervisor::PipelineError::H264(..) => "h264",
        supervisor::PipelineError::RtpJpeg(..) => "rtp_jpeg",
        supervisor::PipelineError::Random => "random",
        supervisor::PipelineError::Worker => "worker",
        _ => "other",
    };
    let _: fn(supervisor::RunError) -> &'static str = |v| match v {
        supervisor::RunError::Config(..) => "config",
        supervisor::RunError::Supervisor(..) => "supervisor",
        supervisor::RunError::Pipeline(..) => "pipeline",
        supervisor::RunError::Rtsp(..) => "rtsp",
        supervisor::RunError::Http(..) => "http",
        supervisor::RunError::Model(..) => "model",
        supervisor::RunError::Auth(..) => "auth",
        supervisor::RunError::OnvifAuth(..) => "onvif_auth",
        supervisor::RunError::OnvifSetup(..) => "onvif_setup",
        supervisor::RunError::CameraStopped => "camera_stopped",
        supervisor::RunError::Worker => "worker",
        supervisor::RunError::Discovery => "discovery",
        supervisor::RunError::Output(..) => "output",
        supervisor::RunError::DetectionUnavailable => "detection_unavailable",
        supervisor::RunError::DetectionModel => "detection_model",
        supervisor::RunError::Mqtt(..) => "mqtt",
        supervisor::RunError::MqttTlsUnavailable => "mqtt_tls_unavailable",
        supervisor::RunError::MqttTls => "mqtt_tls",
        supervisor::RunError::Lifecycle(..) => "lifecycle",
        _ => "other",
    };
    let _: fn(supervisor::CameraError) -> &'static str = |v| match v {
        supervisor::CameraError::StillUnsupported => "still_unsupported",
        supervisor::CameraError::StillRefused { .. } => "still_refused",
        supervisor::CameraError::StillTimeout { .. } => "still_timeout",
        supervisor::CameraError::StillInvalid(..) => "still_invalid",
        supervisor::CameraError::Disconnected => "disconnected",
        supervisor::CameraError::Timeout => "timeout",
        supervisor::CameraError::Busy => "busy",
        supervisor::CameraError::Permission => "permission",
        supervisor::CameraError::Protocol(..) => "protocol",
        supervisor::CameraError::Transport(..) => "transport",
        supervisor::CameraError::Sony(..) => "sony",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_transport_enums() {
    let _: fn(transport::TransportError) -> &'static str = |v| match v {
        transport::TransportError::Stall => "stall",
        transport::TransportError::Timeout => "timeout",
        transport::TransportError::Disconnected => "disconnected",
        transport::TransportError::Other(..) => "other_error",
        _ => "other",
    };
    let _: fn(transport::usb::UsbError) -> &'static str = |v| match v {
        transport::usb::UsbError::NoCamera => "no_camera",
        transport::usb::UsbError::Ambiguous => "ambiguous",
        transport::usb::UsbError::WrongMode(..) => "wrong_mode",
        transport::usb::UsbError::Descriptor(..) => "descriptor",
        transport::usb::UsbError::PermissionDenied => "permission_denied",
        transport::usb::UsbError::Busy => "busy",
        transport::usb::UsbError::Disconnected => "disconnected",
        transport::usb::UsbError::Other(..) => "other_error",
        _ => "other",
    };
    let _: fn(transport::usb::DescriptorError) -> &'static str = |v| match v {
        transport::usb::DescriptorError::Malformed => "malformed",
        transport::usb::DescriptorError::NoInterface => "no_interface",
        _ => "other",
    };
    let _: fn(transport::usb::PortError) -> &'static str = |v| match v {
        transport::usb::PortError::Stall => "stall",
        transport::usb::PortError::Disconnected => "disconnected",
        transport::usb::PortError::Timeout => "timeout",
        transport::usb::PortError::Other(..) => "other_error",
        _ => "other",
    };
    let _: fn(transport::v4l2::V4l2Error) -> &'static str = |v| match v {
        transport::v4l2::V4l2Error::Io(..) => "io",
        transport::v4l2::V4l2Error::PermissionDenied => "permission_denied",
        transport::v4l2::V4l2Error::Busy => "busy",
        transport::v4l2::V4l2Error::Disconnected => "disconnected",
        transport::v4l2::V4l2Error::NoDevice => "no_device",
        transport::v4l2::V4l2Error::Ambiguous { .. } => "ambiguous",
        transport::v4l2::V4l2Error::NoSupportedFormat => "no_supported_format",
        transport::v4l2::V4l2Error::UnsupportedFormat { .. } => "unsupported_format",
        transport::v4l2::V4l2Error::Unsupported => "unsupported",
        transport::v4l2::V4l2Error::InvalidFrame(..) => "invalid_frame",
        transport::v4l2::V4l2Error::FrameTooLarge { .. } => "frame_too_large",
        transport::v4l2::V4l2Error::InvalidSelector(..) => "invalid_selector",
        transport::v4l2::V4l2Error::NotStreaming => "not_streaming",
        transport::v4l2::V4l2Error::Worker => "worker",
        _ => "other",
    };
    let _: fn(transport::v4l2::StreamKind) -> &'static str = |v| match v {
        transport::v4l2::StreamKind::Rgb => "rgb",
        transport::v4l2::StreamKind::Ir => "ir",
        _ => "other",
    };
    let _: fn(transport::v4l2::PixelFormatPreference) -> &'static str = |v| match v {
        transport::v4l2::PixelFormatPreference::Auto => "auto",
        transport::v4l2::PixelFormatPreference::Mjpeg => "mjpeg",
        transport::v4l2::PixelFormatPreference::Yuyv => "yuyv",
        transport::v4l2::PixelFormatPreference::Nv12 => "nv12",
        transport::v4l2::PixelFormatPreference::Grey => "grey",
        _ => "other",
    };
    let _: fn(transport::v4l2::IdlePolicy) -> &'static str = |v| match v {
        transport::v4l2::IdlePolicy::Stop => "stop",
        transport::v4l2::IdlePolicy::KeepWarm => "keep_warm",
        _ => "other",
    };
    let _: fn(transport::v4l2::IrEmitterMode) -> &'static str = |v| match v {
        transport::v4l2::IrEmitterMode::Auto => "auto",
        transport::v4l2::IrEmitterMode::On => "on",
        transport::v4l2::IrEmitterMode::Off => "off",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_rtp_and_rtsp_enums() {
    let _: fn(rtp::ConfigError) -> &'static str = |v| match v {
        rtp::ConfigError::PayloadType(..) => "payload_type",
        rtp::ConfigError::MtuTooSmall { .. } => "mtu_too_small",
        _ => "other",
    };
    let _: fn(rtp::h264::H264Error) -> &'static str = |v| match v {
        rtp::h264::H264Error::Config(..) => "config",
        rtp::h264::H264Error::NoNalUnits => "no_nal_units",
        _ => "other",
    };
    let _: fn(rtp::h264::ParameterSetError) -> &'static str = |v| match v {
        rtp::h264::ParameterSetError::MissingSps => "missing_sps",
        rtp::h264::ParameterSetError::MissingPps => "missing_pps",
        _ => "other",
    };
    let _: fn(rtp::jpeg::JpegError) -> &'static str = |v| match v {
        rtp::jpeg::JpegError::Config(..) => "config",
        rtp::jpeg::JpegError::NotJpeg => "not_jpeg",
        rtp::jpeg::JpegError::Malformed => "malformed",
        rtp::jpeg::JpegError::BadMarker => "bad_marker",
        rtp::jpeg::JpegError::Progressive => "progressive",
        rtp::jpeg::JpegError::UnsupportedFrameType(..) => "unsupported_frame_type",
        rtp::jpeg::JpegError::UnsupportedPrecision => "unsupported_precision",
        rtp::jpeg::JpegError::UnsupportedComponents => "unsupported_components",
        rtp::jpeg::JpegError::UnsupportedSampling => "unsupported_sampling",
        rtp::jpeg::JpegError::ZeroDimension => "zero_dimension",
        rtp::jpeg::JpegError::DimensionTooLarge(..) => "dimension_too_large",
        rtp::jpeg::JpegError::UnsupportedHuffman => "unsupported_huffman",
        rtp::jpeg::JpegError::UnsupportedScan => "unsupported_scan",
        rtp::jpeg::JpegError::UnalignedDimension(..) => "unaligned_dimension",
        rtp::jpeg::JpegError::DuplicateFrame => "duplicate_frame",
        rtp::jpeg::JpegError::MissingFrame => "missing_frame",
        rtp::jpeg::JpegError::MissingTable(..) => "missing_table",
        rtp::jpeg::JpegError::BadTableId(..) => "bad_table_id",
        rtp::jpeg::JpegError::UnsupportedTableLayout => "unsupported_table_layout",
        rtp::jpeg::JpegError::MissingScan => "missing_scan",
        rtp::jpeg::JpegError::MultipleScans => "multiple_scans",
        rtp::jpeg::JpegError::MissingEoi => "missing_eoi",
        rtp::jpeg::JpegError::EmptyScan => "empty_scan",
        rtp::jpeg::JpegError::ScanTooLarge(..) => "scan_too_large",
        _ => "other",
    };
    let _: fn(rtp::audio::PcmuError) -> &'static str = |v| match v {
        rtp::audio::PcmuError::Config(..) => "config",
        rtp::audio::PcmuError::InvalidPacketBytes { .. } => "invalid_packet_bytes",
        _ => "other",
    };
    let _: fn(rtsp::ServerError) -> &'static str = |v| match v {
        rtsp::ServerError::Bind(..) => "bind",
        rtsp::ServerError::LocalAddress(..) => "local_address",
        rtsp::ServerError::Track(..) => "track",
        rtsp::ServerError::Config(..) => "config",
        _ => "other",
    };
    let _: fn(rtsp::DigestError) -> &'static str = |v| match v {
        rtsp::DigestError::InvalidCredentials(..) => "invalid_credentials",
        rtsp::DigestError::Random(..) => "random",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_onvif_enums() {
    let _: fn(onvif::http::ServerError) -> &'static str = |v| match v {
        onvif::http::ServerError::Bind(..) => "bind",
        onvif::http::ServerError::Spawn(..) => "spawn",
        _ => "other",
    };
    let _: fn(onvif::model::ModelError) -> &'static str = |v| match v {
        onvif::model::ModelError::ProfileCount => "profile_count",
        onvif::model::ModelError::DuplicateToken(..) => "duplicate_token",
        onvif::model::ModelError::BadToken(..) => "bad_token",
        onvif::model::ModelError::ZeroValue(..) => "zero_value",
        onvif::model::ModelError::BadPath(..) => "bad_path",
        onvif::model::ModelError::EmptyField(..) => "empty_field",
        onvif::model::ModelError::BadHwAddress => "bad_hw_address",
        _ => "other",
    };
    let _: fn(onvif::auth::AuthError) -> &'static str = |v| match v {
        onvif::auth::AuthError::Missing => "missing",
        onvif::auth::AuthError::UnsupportedPasswordType => "unsupported_password_type",
        onvif::auth::AuthError::Malformed(..) => "malformed",
        onvif::auth::AuthError::Stale => "stale",
        onvif::auth::AuthError::Replay => "replay",
        onvif::auth::AuthError::ReplayCacheFull => "replay_cache_full",
        onvif::auth::AuthError::Invalid => "invalid",
        onvif::auth::AuthError::Entropy => "entropy",
        _ => "other",
    };
    let _: fn(onvif::service::SetupError) -> &'static str = |v| match v {
        onvif::service::SetupError::Auth(..) => "auth",
        _ => "other",
    };
    let _: fn(onvif::discovery::ConfigError) -> &'static str = |v| match v {
        onvif::discovery::ConfigError::NoInterfaces => "no_interfaces",
        onvif::discovery::ConfigError::TooManyInterfaces => "too_many_interfaces",
        onvif::discovery::ConfigError::InvalidInterface(..) => "invalid_interface",
        onvif::discovery::ConfigError::InvalidEndpoint(..) => "invalid_endpoint",
        onvif::discovery::ConfigError::InvalidScope(..) => "invalid_scope",
        onvif::discovery::ConfigError::TooManyScopes => "too_many_scopes",
        onvif::discovery::ConfigError::InvalidServicePath(..) => "invalid_service_path",
        onvif::discovery::ConfigError::DescriptionTooLarge(..) => "description_too_large",
        _ => "other",
    };
    let _: fn(onvif::discovery::DispatcherError) -> &'static str = |v| match v {
        onvif::discovery::DispatcherError::NoEndpoints => "no_endpoints",
        onvif::discovery::DispatcherError::TooManyEndpoints => "too_many_endpoints",
        onvif::discovery::DispatcherError::DuplicateEndpoint(..) => "duplicate_endpoint",
        onvif::discovery::DispatcherError::Config(..) => "config",
        _ => "other",
    };
    let _: fn(onvif::discovery::Error) -> &'static str = |v| match v {
        onvif::discovery::Error::Io(..) => "io",
        onvif::discovery::Error::NoSuchInterface(..) => "no_such_interface",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_onvif_model_service_and_discovery_enums() {
    let _: fn(onvif::discovery::Dropped) -> &'static str = |v| match v {
        onvif::discovery::Dropped::TooLarge => "too_large",
        onvif::discovery::Dropped::BadSource => "bad_source",
        onvif::discovery::Dropped::OffLink => "off_link",
        onvif::discovery::Dropped::RateLimited => "rate_limited",
        onvif::discovery::Dropped::Malformed(..) => "malformed",
        onvif::discovery::Dropped::Duplicate => "duplicate",
        onvif::discovery::Dropped::NoMatch => "no_match",
        onvif::discovery::Dropped::ReplyTooLarge => "reply_too_large",
        _ => "other",
    };
    let _: fn(onvif::model::VideoCodec) -> &'static str = |v| match v {
        onvif::model::VideoCodec::H264(..) => "h264",
        onvif::model::VideoCodec::Jpeg => "jpeg",
        _ => "other",
    };
    let _: fn(onvif::model::H264Profile) -> &'static str = |v| match v {
        onvif::model::H264Profile::Baseline => "baseline",
        onvif::model::H264Profile::Main => "main",
        onvif::model::H264Profile::High => "high",
        _ => "other",
    };
    let _: fn(onvif::service::EventSnapshot) -> &'static str = |v| match v {
        onvif::service::EventSnapshot::Ready(..) => "ready",
        onvif::service::EventSnapshot::InFlight => "in_flight",
        onvif::service::EventSnapshot::Empty => "empty",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_onvif_ptz_and_imaging_enums() {
    let _: fn(onvif::ptz::PtzError) -> &'static str = |v| match v {
        onvif::ptz::PtzError::OutOfRange { .. } => "out_of_range",
        onvif::ptz::PtzError::InvalidNumber { .. } => "invalid_number",
        onvif::ptz::PtzError::InvalidBoolean { .. } => "invalid_boolean",
        onvif::ptz::PtzError::MissingArgument { .. } => "missing_argument",
        onvif::ptz::PtzError::InvalidToken { .. } => "invalid_token",
        onvif::ptz::PtzError::InvalidPresetName => "invalid_preset_name",
        onvif::ptz::PtzError::InvalidTimeout => "invalid_timeout",
        onvif::ptz::PtzError::NoProfile => "no_profile",
        onvif::ptz::PtzError::NoConfig => "no_config",
        onvif::ptz::PtzError::NoNode => "no_node",
        onvif::ptz::PtzError::NoPreset => "no_preset",
        onvif::ptz::PtzError::TooManyPresets { .. } => "too_many_presets",
        onvif::ptz::PtzError::Unsupported => "unsupported",
        onvif::ptz::PtzError::Controller(..) => "controller",
        _ => "other",
    };
    let _: fn(onvif::ptz::PtzRequest) -> &'static str = |v| match v {
        onvif::ptz::PtzRequest::GetServiceCapabilities => "get_service_capabilities",
        onvif::ptz::PtzRequest::GetConfigurations => "get_configurations",
        onvif::ptz::PtzRequest::GetConfiguration { .. } => "get_configuration",
        onvif::ptz::PtzRequest::GetConfigurationOptions { .. } => "get_configuration_options",
        onvif::ptz::PtzRequest::GetNodes => "get_nodes",
        onvif::ptz::PtzRequest::GetNode { .. } => "get_node",
        onvif::ptz::PtzRequest::GetStatus { .. } => "get_status",
        onvif::ptz::PtzRequest::AbsoluteMove { .. } => "absolute_move",
        onvif::ptz::PtzRequest::RelativeMove { .. } => "relative_move",
        onvif::ptz::PtzRequest::ContinuousMove { .. } => "continuous_move",
        onvif::ptz::PtzRequest::Stop { .. } => "stop",
        onvif::ptz::PtzRequest::GetPresets { .. } => "get_presets",
        onvif::ptz::PtzRequest::SetPreset { .. } => "set_preset",
        onvif::ptz::PtzRequest::GotoPreset { .. } => "goto_preset",
        onvif::ptz::PtzRequest::RemovePreset { .. } => "remove_preset",
        _ => "other",
    };
    let _: fn(onvif::imaging::ImagingError) -> &'static str = |v| match v {
        onvif::imaging::ImagingError::OutOfRange { .. } => "out_of_range",
        onvif::imaging::ImagingError::InvalidRange { .. } => "invalid_range",
        onvif::imaging::ImagingError::InvalidNumber { .. } => "invalid_number",
        onvif::imaging::ImagingError::InvalidBoolean { .. } => "invalid_boolean",
        onvif::imaging::ImagingError::InvalidEnum { .. } => "invalid_enum",
        onvif::imaging::ImagingError::MissingArgument { .. } => "missing_argument",
        onvif::imaging::ImagingError::InvalidToken => "invalid_token",
        onvif::imaging::ImagingError::NoSource => "no_source",
        onvif::imaging::ImagingError::UnsupportedSetting { .. } => "unsupported_setting",
        onvif::imaging::ImagingError::Controller(..) => "controller",
        _ => "other",
    };
    let _: fn(onvif::imaging::ImagingRequest) -> &'static str = |v| match v {
        onvif::imaging::ImagingRequest::GetServiceCapabilities => "get_service_capabilities",
        onvif::imaging::ImagingRequest::GetImagingSettings { .. } => "get_imaging_settings",
        onvif::imaging::ImagingRequest::SetImagingSettings { .. } => "set_imaging_settings",
        onvif::imaging::ImagingRequest::GetOptions { .. } => "get_options",
        onvif::imaging::ImagingRequest::GetStatus { .. } => "get_status",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_detect_enums() {
    let _: fn(detect::MqttError) -> &'static str = |v| match v {
        detect::MqttError::InvalidConfig(..) => "invalid_config",
        detect::MqttError::InvalidTopic(..) => "invalid_topic",
        detect::MqttError::StringTooLong { .. } => "string_too_long",
        detect::MqttError::PacketTooLarge { .. } => "packet_too_large",
        detect::MqttError::MalformedPacket(..) => "malformed_packet",
        detect::MqttError::Truncated => "truncated",
        detect::MqttError::ConnectRejected(..) => "connect_rejected",
        detect::MqttError::UnexpectedPacket(..) => "unexpected_packet",
        detect::MqttError::PubackMismatch { .. } => "puback_mismatch",
        detect::MqttError::Timeout => "timeout",
        detect::MqttError::Io(..) => "io",
        _ => "other",
    };
    let _: fn(detect::LifecycleError) -> &'static str = |v| match v {
        detect::LifecycleError::InvalidRunId => "invalid_run_id",
        detect::LifecycleError::InvalidConfidenceThreshold { .. } => "invalid_confidence_threshold",
        detect::LifecycleError::ZeroMinHits => "zero_min_hits",
        detect::LifecycleError::ZeroUpdateInterval => "zero_update_interval",
        detect::LifecycleError::ZeroIdleTimeout => "zero_idle_timeout",
        _ => "other",
    };
    let _: fn(detect::DetectError) -> &'static str = |v| match v {
        detect::DetectError::InvalidFrame(..) => "invalid_frame",
        detect::DetectError::Inference(..) => "inference",
        detect::DetectError::Unavailable(..) => "unavailable",
        _ => "other",
    };
    let _: fn(detect::PreprocessError) -> &'static str = |v| match v {
        detect::PreprocessError::InputTooLarge { .. } => "input_too_large",
        detect::PreprocessError::MalformedJpeg(..) => "malformed_jpeg",
        detect::PreprocessError::ImageTooLarge { .. } => "image_too_large",
        detect::PreprocessError::InvalidTargetDimensions { .. } => "invalid_target_dimensions",
        detect::PreprocessError::InvalidNormalization => "invalid_normalization",
        detect::PreprocessError::Frame(..) => "frame",
        detect::PreprocessError::Payload(..) => "payload",
        _ => "other",
    };
    let _: fn(detect::TypeError) -> &'static str = |v| match v {
        detect::TypeError::InvalidBox { .. } => "invalid_box",
        detect::TypeError::InvalidConfidence { .. } => "invalid_confidence",
        detect::TypeError::InvalidFrameDimensions { .. } => "invalid_frame_dimensions",
        detect::TypeError::FrameTooLarge { .. } => "frame_too_large",
        detect::TypeError::FrameByteLengthMismatch { .. } => "frame_byte_length_mismatch",
        _ => "other",
    };
    let _: fn(detect::EndReason) -> &'static str = |v| match v {
        detect::EndReason::IdleTimeout => "idle_timeout",
        detect::EndReason::Shutdown => "shutdown",
        _ => "other",
    };
    let _: fn(detect::Qos) -> &'static str = |v| match v {
        detect::Qos::AtMostOnce => "at_most_once",
        detect::Qos::AtLeastOnce => "at_least_once",
        _ => "other",
    };
    let _: fn(detect::ServerPacket) -> &'static str = |v| match v {
        detect::ServerPacket::Connack { .. } => "connack",
        detect::ServerPacket::Puback { .. } => "puback",
        detect::ServerPacket::Pingresp => "pingresp",
        _ => "other",
    };
    let _: fn(detect::EventKind) -> &'static str = |v| match v {
        detect::EventKind::Start => "start",
        detect::EventKind::Update => "update",
        detect::EventKind::End { .. } => "end",
        detect::EventKind::Unavailable => "unavailable",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_ptp_and_remaining_transport_enums() {
    let _: fn(ptp::session::SessionError) -> &'static str = |v| match v {
        ptp::session::SessionError::Transport(..) => "transport",
        ptp::session::SessionError::Container(..) => "container",
        ptp::session::SessionError::Response { .. } => "response",
        ptp::session::SessionError::UnexpectedContainer { .. } => "unexpected_container",
        ptp::session::SessionError::TransactionMismatch { .. } => "transaction_mismatch",
        ptp::session::SessionError::UnsupportedLength => "unsupported_length",
        ptp::session::SessionError::BoundedReceiveUnsupported => "bounded_receive_unsupported",
        ptp::session::SessionError::DeadlineExceeded(..) => "deadline_exceeded",
        ptp::session::SessionError::DataTooLarge { .. } => "data_too_large",
        ptp::session::SessionError::TooManyEmptyReads => "too_many_empty_reads",
        ptp::session::SessionError::NotOpen => "not_open",
        ptp::session::SessionError::AlreadyOpen => "already_open",
        ptp::session::SessionError::Unrecoverable(..) => "unrecoverable",
        #[cfg(feature = "macos-icc")]
        ptp::session::SessionError::Icc(..) => "icc",
        _ => "other",
    };
    let _: fn(transport::usb::UsbVendor) -> &'static str = |v| match v {
        transport::usb::UsbVendor::Sony => "sony",
        transport::usb::UsbVendor::Canon => "canon",
        transport::usb::UsbVendor::Nikon => "nikon",
        transport::usb::UsbVendor::Fujifilm => "fujifilm",
        _ => "other",
    };
    let _: fn(transport::usb::Mode) -> &'static str = |v| match v {
        transport::usb::Mode::PcRemote => "pc_remote",
        transport::usb::Mode::Mtp => "mtp",
        transport::usb::Mode::MassStorage => "mass_storage",
        transport::usb::Mode::Other(..) => "other_mode",
        _ => "other",
    };
    let _: fn(transport::usb::BusSpeed) -> &'static str = |v| match v {
        transport::usb::BusSpeed::Low => "low",
        transport::usb::BusSpeed::Full => "full",
        transport::usb::BusSpeed::High => "high",
        transport::usb::BusSpeed::Super => "super",
        transport::usb::BusSpeed::SuperPlus => "super_plus",
        transport::usb::BusSpeed::Unknown => "unknown",
        _ => "other",
    };
    let _: fn(transport::usb::CameraEvent) -> &'static str = |v| match v {
        transport::usb::CameraEvent::Arrived(..) => "arrived",
        transport::usb::CameraEvent::Removed(..) => "removed",
        _ => "other",
    };
    let _: fn(transport::v4l2::V4l2ControlKind) -> &'static str = |v| match v {
        transport::v4l2::V4l2ControlKind::Integer => "integer",
        transport::v4l2::V4l2ControlKind::Boolean => "boolean",
        transport::v4l2::V4l2ControlKind::Menu => "menu",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_canon_enums() {
    let _: fn(canon::LiveViewError) -> &'static str = |v| match v {
        canon::LiveViewError::TooLarge { .. } => "too_large",
        canon::LiveViewError::Truncated(..) => "truncated",
        canon::LiveViewError::MissingSoi => "missing_soi",
        canon::LiveViewError::MissingEoi => "missing_eoi",
        canon::LiveViewError::SegmentHeaderTruncated { .. } => "segment_header_truncated",
        canon::LiveViewError::InvalidSegmentLength { .. } => "invalid_segment_length",
        canon::LiveViewError::SegmentOverrun { .. } => "segment_overrun",
        canon::LiveViewError::NoJpegSegment => "no_jpeg_segment",
        _ => "other",
    };
    let _: fn(canon::EventStreamError) -> &'static str = |v| match v {
        canon::EventStreamError::TruncatedHeader { .. } => "truncated_header",
        canon::EventStreamError::InvalidRecordSize { .. } => "invalid_record_size",
        canon::EventStreamError::RecordTooLarge { .. } => "record_too_large",
        canon::EventStreamError::TruncatedRecord { .. } => "truncated_record",
        canon::EventStreamError::TooManyRecords { .. } => "too_many_records",
        _ => "other",
    };
    let _: fn(canon::CanonError) -> &'static str = |v| match v {
        canon::CanonError::Session(..) => "session",
        canon::CanonError::Codec(..) => "codec",
        canon::CanonError::Unsupported => "unsupported",
        canon::CanonError::IdentityUnverified => "identity_unverified",
        canon::CanonError::EventDrainMalformed(..) => "event_drain_malformed",
        canon::CanonError::EventDrainExhausted { .. } => "event_drain_exhausted",
        canon::CanonError::LiveViewNotReady => "live_view_not_ready",
        canon::CanonError::InvalidFrame(..) => "invalid_frame",
        canon::CanonError::CaptureRefused { .. } => "capture_refused",
        canon::CanonError::CaptureTimeout { .. } => "capture_timeout",
        canon::CanonError::InvalidStill { .. } => "invalid_still",
        _ => "other",
    };
    let _: fn(canon::CanonEvent) -> &'static str = |v| match v {
        canon::CanonEvent::ObjectAdded { .. } => "object_added",
        canon::CanonEvent::RequestObjectTransfer { .. } => "request_object_transfer",
        canon::CanonEvent::PropertyChanged { .. } => "property_changed",
        canon::CanonEvent::Unknown { .. } => "unknown",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_fujifilm_enums() {
    let _: fn(fujifilm::LiveViewError) -> &'static str = |v| match v {
        fujifilm::LiveViewError::TooLarge { .. } => "too_large",
        fujifilm::LiveViewError::Truncated(..) => "truncated",
        fujifilm::LiveViewError::MissingSoi => "missing_soi",
        fujifilm::LiveViewError::MissingEoi => "missing_eoi",
        _ => "other",
    };
    let _: fn(fujifilm::PropParseError) -> &'static str = |v| match v {
        fujifilm::PropParseError::Empty => "empty",
        fujifilm::PropParseError::UnsupportedLength { .. } => "unsupported_length",
        fujifilm::PropParseError::Codec(..) => "codec",
        _ => "other",
    };
    let _: fn(fujifilm::EventParseError) -> &'static str = |v| match v {
        fujifilm::EventParseError::Container(..) => "container",
        fujifilm::EventParseError::UnexpectedKind => "unexpected_kind",
        fujifilm::EventParseError::InvalidParamLength { .. } => "invalid_param_length",
        fujifilm::EventParseError::TooManyRecords { .. } => "too_many_records",
        _ => "other",
    };
    let _: fn(fujifilm::FujifilmError) -> &'static str = |v| match v {
        fujifilm::FujifilmError::Session(..) => "session",
        fujifilm::FujifilmError::Codec(..) => "codec",
        fujifilm::FujifilmError::PropParse(..) => "prop_parse",
        fujifilm::FujifilmError::Unsupported => "unsupported",
        fujifilm::FujifilmError::IdentityUnverified => "identity_unverified",
        fujifilm::FujifilmError::LiveViewNotReady => "live_view_not_ready",
        fujifilm::FujifilmError::InvalidFrame(..) => "invalid_frame",
        fujifilm::FujifilmError::CaptureUnsupported => "capture_unsupported",
        fujifilm::FujifilmError::CaptureRefused { .. } => "capture_refused",
        fujifilm::FujifilmError::CaptureTimeout { .. } => "capture_timeout",
        _ => "other",
    };
    let _: fn(fujifilm::FujifilmEvent) -> &'static str = |v| match v {
        fujifilm::FujifilmEvent::ObjectAdded { .. } => "object_added",
        fujifilm::FujifilmEvent::RequestObjectTransfer { .. } => "request_object_transfer",
        fujifilm::FujifilmEvent::DevicePropChanged { .. } => "device_prop_changed",
        fujifilm::FujifilmEvent::CaptureComplete { .. } => "capture_complete",
        fujifilm::FujifilmEvent::Other { .. } => "other_event",
        _ => "other",
    };
    let _: fn(fujifilm::LiveViewMethod) -> &'static str = |v| match v {
        fujifilm::LiveViewMethod::Auto => "auto",
        fujifilm::LiveViewMethod::GetThumb => "get_thumb",
        fujifilm::LiveViewMethod::GetObject => "get_object",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_nikon_enums() {
    let _: fn(nikon::LiveViewError) -> &'static str = |v| match v {
        nikon::LiveViewError::TooLarge { .. } => "too_large",
        nikon::LiveViewError::Truncated(..) => "truncated",
        nikon::LiveViewError::HeaderTooLarge { .. } => "header_too_large",
        nikon::LiveViewError::MissingSoi => "missing_soi",
        nikon::LiveViewError::MissingEoi => "missing_eoi",
        _ => "other",
    };
    let _: fn(nikon::EventStreamError) -> &'static str = |v| match v {
        nikon::EventStreamError::TruncatedCount { .. } => "truncated_count",
        nikon::EventStreamError::TruncatedRecord { .. } => "truncated_record",
        nikon::EventStreamError::TooManyRecords { .. } => "too_many_records",
        _ => "other",
    };
    let _: fn(nikon::NikonError) -> &'static str = |v| match v {
        nikon::NikonError::Session(..) => "session",
        nikon::NikonError::Codec(..) => "codec",
        nikon::NikonError::Unsupported => "unsupported",
        nikon::NikonError::IdentityUnverified => "identity_unverified",
        nikon::NikonError::LiveViewProhibited { .. } => "live_view_prohibited",
        nikon::NikonError::LiveViewNotReady => "live_view_not_ready",
        nikon::NikonError::InvalidFrame(..) => "invalid_frame",
        nikon::NikonError::CaptureUnsupported => "capture_unsupported",
        nikon::NikonError::CaptureRefused { .. } => "capture_refused",
        nikon::NikonError::CaptureTimeout => "capture_timeout",
        nikon::NikonError::EventStreamMalformed(..) => "event_stream_malformed",
        nikon::NikonError::InvalidStill { .. } => "invalid_still",
        _ => "other",
    };
    let _: fn(nikon::NikonEvent) -> &'static str = |v| match v {
        nikon::NikonEvent::ObjectAdded { .. } => "object_added",
        nikon::NikonEvent::ObjectAddedInSdram { .. } => "object_added_in_sdram",
        nikon::NikonEvent::CaptureCompleteRecInSdram { .. } => "capture_complete_rec_in_sdram",
        nikon::NikonEvent::CaptureComplete { .. } => "capture_complete",
        nikon::NikonEvent::PropertyChanged { .. } => "property_changed",
        nikon::NikonEvent::AdvancedTransfer { .. } => "advanced_transfer",
        nikon::NikonEvent::Unknown { .. } => "unknown",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_ptp_rtp_rtsp_wire_error_enums() {
    let _: fn(ptp::CodecError) -> &'static str = |v| match v {
        ptp::CodecError::Truncated { .. } => "truncated",
        ptp::CodecError::InvalidUtf16 => "invalid_utf16",
        ptp::CodecError::MissingTerminator => "missing_terminator",
        ptp::CodecError::StringTooLong(..) => "string_too_long",
        ptp::CodecError::CollectionTooLong(..) => "collection_too_long",
        ptp::CodecError::UnknownDataType(..) => "unknown_data_type",
        ptp::CodecError::UnknownGetSet(..) => "unknown_get_set",
        ptp::CodecError::UnknownFormFlag(..) => "unknown_form_flag",
        ptp::CodecError::DataTypeMismatch { .. } => "data_type_mismatch",
        _ => "other",
    };
    let _: fn(ptp::ContainerError) -> &'static str = |v| match v {
        ptp::ContainerError::TruncatedHeader(..) => "truncated_header",
        ptp::ContainerError::LengthTooSmall(..) => "length_too_small",
        ptp::ContainerError::UnknownKind(..) => "unknown_kind",
        ptp::ContainerError::TruncatedPayload { .. } => "truncated_payload",
        ptp::ContainerError::PayloadTooLarge(..) => "payload_too_large",
        ptp::ContainerError::TooManyParams(..) => "too_many_params",
        _ => "other",
    };
    let _: fn(rtp::HeaderError) -> &'static str = |v| match v {
        rtp::HeaderError::Truncated => "truncated",
        rtp::HeaderError::Version => "version",
        rtp::HeaderError::UnsupportedFlags => "unsupported_flags",
        rtp::HeaderError::PayloadType => "payload_type",
        _ => "other",
    };
    let _: fn(rtsp::rtcp::RtpParseError) -> &'static str = |v| match v {
        rtsp::rtcp::RtpParseError::Header => "header",
        rtsp::rtcp::RtpParseError::Version => "version",
        rtsp::rtcp::RtpParseError::Extension => "extension",
        rtsp::rtcp::RtpParseError::Padding => "padding",
        _ => "other",
    };
    let _: fn(rtsp::ParseError) -> &'static str = |v| match v {
        rtsp::ParseError::Malformed(..) => "malformed",
        rtsp::ParseError::HeadTooLarge { .. } => "head_too_large",
        rtsp::ParseError::TooManyHeaders { .. } => "too_many_headers",
        rtsp::ParseError::BodyTooLarge { .. } => "body_too_large",
        rtsp::ParseError::UnsupportedVersion => "unsupported_version",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_onvif_wire_error_enums() {
    let _: fn(onvif::http::HttpError) -> &'static str = |v| match v {
        onvif::http::HttpError::Closed => "closed",
        onvif::http::HttpError::Io(..) => "io",
        onvif::http::HttpError::HeaderTooLarge => "header_too_large",
        onvif::http::HttpError::BodyTooLarge => "body_too_large",
        onvif::http::HttpError::Malformed(..) => "malformed",
        onvif::http::HttpError::UnsupportedTransferEncoding => "unsupported_transfer_encoding",
        onvif::http::HttpError::LengthRequired => "length_required",
        _ => "other",
    };
    let _: fn(onvif::soap::SoapError) -> &'static str = |v| match v {
        onvif::soap::SoapError::TooLarge(..) => "too_large",
        onvif::soap::SoapError::NotUtf8 => "not_utf8",
        onvif::soap::SoapError::TooDeep(..) => "too_deep",
        onvif::soap::SoapError::Preflight(..) => "preflight",
        onvif::soap::SoapError::Xml(..) => "xml",
        onvif::soap::SoapError::NameTooLong => "name_too_long",
        onvif::soap::SoapError::AllocationBudget => "allocation_budget",
        onvif::soap::SoapError::VersionMismatch => "version_mismatch",
        onvif::soap::SoapError::NotEnvelope => "not_envelope",
        onvif::soap::SoapError::Structure => "structure",
        onvif::soap::SoapError::BodyElements => "body_elements",
        _ => "other",
    };
    let _: fn(onvif::discovery::ParseError) -> &'static str = |v| match v {
        onvif::discovery::ParseError::Xml(..) => "xml",
        onvif::discovery::ParseError::NotEnvelope => "not_envelope",
        onvif::discovery::ParseError::MissingHeader => "missing_header",
        onvif::discovery::ParseError::MissingBody => "missing_body",
        onvif::discovery::ParseError::MissingAction => "missing_action",
        onvif::discovery::ParseError::MissingMessageId => "missing_message_id",
        onvif::discovery::ParseError::MessageIdTooLong => "message_id_too_long",
        onvif::discovery::ParseError::NotARequest => "not_a_request",
        onvif::discovery::ParseError::ActionMismatch => "action_mismatch",
        onvif::discovery::ParseError::ListTooLong => "list_too_long",
        onvif::discovery::ParseError::MissingEndpoint => "missing_endpoint",
        _ => "other",
    };
    let _: fn(onvif::discovery::SyntaxError) -> &'static str = |v| match v {
        onvif::discovery::SyntaxError::NotUtf8 => "not_utf8",
        onvif::discovery::SyntaxError::Malformed(..) => "malformed",
        onvif::discovery::SyntaxError::Doctype => "doctype",
        onvif::discovery::SyntaxError::TooDeep => "too_deep",
        onvif::discovery::SyntaxError::TooManyElements => "too_many_elements",
        onvif::discovery::SyntaxError::UnboundPrefix => "unbound_prefix",
        _ => "other",
    };
}

#[deny(unreachable_patterns)]
fn guard_feature_error_enums() {
    #[cfg(feature = "mqtt-tls")]
    let _: fn(detect::mqtt_tls::MqttTlsError) -> &'static str = |v| match v {
        detect::mqtt_tls::MqttTlsError::Io(..) => "io",
        detect::mqtt_tls::MqttTlsError::NonRegularFile => "non_regular_file",
        detect::mqtt_tls::MqttTlsError::CertFileTooLarge { .. } => "cert_file_too_large",
        detect::mqtt_tls::MqttTlsError::InvalidCaCert(..) => "invalid_ca_cert",
        detect::mqtt_tls::MqttTlsError::InvalidServerName => "invalid_server_name",
        detect::mqtt_tls::MqttTlsError::TlsConfig(..) => "tls_config",
        _ => "other",
    };
    #[cfg(feature = "detect-onnx")]
    let _: fn(detect::onnx::OnnxError) -> &'static str = |v| match v {
        detect::onnx::OnnxError::InvalidSha256Hex => "invalid_sha256_hex",
        detect::onnx::OnnxError::InvalidConfig(..) => "invalid_config",
        detect::onnx::OnnxError::Io(..) => "io",
        detect::onnx::OnnxError::NonRegularFile => "non_regular_file",
        detect::onnx::OnnxError::ModelTooLarge { .. } => "model_too_large",
        detect::onnx::OnnxError::ChecksumMismatch => "checksum_mismatch",
        detect::onnx::OnnxError::ModelLoad(..) => "model_load",
        detect::onnx::OnnxError::InvalidModelIo { .. } => "invalid_model_io",
        detect::onnx::OnnxError::OutputShapeMismatch { .. } => "output_shape_mismatch",
        detect::onnx::OnnxError::OutputLengthMismatch { .. } => "output_length_mismatch",
        _ => "other",
    };
    #[cfg(feature = "detect-onnx")]
    let _: fn(detect::onnx::ModelFormat) -> &'static str = |v| match v {
        detect::onnx::ModelFormat::NanoDetPlus320 => "nanodet_plus_320",
        detect::onnx::ModelFormat::NanoDetPlus416 => "nanodet_plus_416",
        detect::onnx::ModelFormat::YoloxNano416 => "yolox_nano_416",
        _ => "other",
    };
    #[cfg(feature = "detect-onnx")]
    let _: fn(cli::ModelVerifyError) -> &'static str = |v| match v {
        cli::ModelVerifyError::InvalidPath => "invalid_path",
        cli::ModelVerifyError::NonRegularFile => "non_regular_file",
        cli::ModelVerifyError::TooLarge { .. } => "too_large",
        cli::ModelVerifyError::InvalidModel => "invalid_model",
        cli::ModelVerifyError::InvalidModelIo { .. } => "invalid_model_io",
        cli::ModelVerifyError::OutputShapeMismatch { .. } => "output_shape_mismatch",
        _ => "other",
    };
}

fn assert_onvif_and_rtsp_semver_guards() -> Result<(), Box<dyn std::error::Error>> {
    let _: fn(&onvif::soap::Element) -> bool = onvif::soap::Element::is_xsi_nil;
    let soap = format!(
        r#"<s:Envelope xmlns:s="{}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><s:Body><Op xsi:nil="true"/></s:Body></s:Envelope>"#,
        onvif::soap::NS_SOAP12
    );
    let env = onvif::soap::Envelope::parse(soap.as_bytes(), &onvif::soap::SoapLimits::default())?;
    assert!(env.operation.is_xsi_nil());
    let onvif::soap::Element { name, .. } = env.operation;
    assert_eq!(name, "Op");

    let _: fn(onvif::discovery::Outgoing) -> usize =
        |onvif::discovery::Outgoing { interface, .. }| interface;

    let hdr = rtsp::rtcp::RtpHeader::parse(&[0x80, 96, 0, 7, 0, 0, 0, 1, 0, 0, 0, 2])?;
    let rtsp::rtcp::RtpHeader { sequence, .. } = hdr;
    assert_eq!(sequence, 7);

    let bad_track = rtsp::TrackInfo {
        kind: rtsp::MediaKind::Video,
        payload_type: 96,
        codec: "H264".into(),
        clock_rate: 0,
        fmtp: None,
        control: "trackID=0".into(),
    };
    let Err(sdp_err) = bad_track.validate() else {
        return Err("zero clock rate must fail".into());
    };
    assert_ne!(sdp_err.to_string(), "");
    let _: &dyn std::error::Error = &sdp_err;

    let onvif::imaging::ImagingSettings { brightness, .. } =
        onvif::imaging::ImagingSettings::default();
    assert_eq!(brightness, None);
    let onvif::imaging::ImagingOptions { brightness, .. } =
        onvif::imaging::ImagingOptions::default();
    assert!(brightness.is_some());
    let onvif::imaging::ImagingStatus { focus_position, .. } =
        onvif::imaging::ImagingStatus::default();
    assert_eq!(focus_position.to_bits(), 0.0_f32.to_bits());

    let onvif::ptz::PtzCapabilities { max_presets, .. } = onvif::ptz::PtzCapabilities::default();
    assert_eq!(max_presets, onvif::ptz::MAX_PRESETS);
    let onvif::ptz::PtzStatus { utc_time_secs, .. } = onvif::ptz::PtzStatus::default();
    assert_eq!(utc_time_secs, 0);

    #[cfg(feature = "test-support")]
    {
        let _: fn() -> onvif::model::DeviceModel = onvif::model::example_model;
        let model = onvif::model::example_model();
        assert_ne!(model.profiles(), []);
    }
    Ok(())
}

fn assert_detect_media_sony_transport_semver_guards() {
    let detect::LifecycleConfig {
        min_consecutive_hits,
        ..
    } = detect::LifecycleConfig::default();
    assert_eq!(min_consecutive_hits, 2);
    let detect::LifecycleStats {
        frames_processed, ..
    } = detect::LifecycleStats::default();
    assert_eq!(frames_processed, 0);
    let _: fn(detect::DetectionEvent) -> String =
        |detect::DetectionEvent { event_id, .. }| event_id;

    let media::PacerStats { emitted, .. } = media::PacerStats::default();
    assert_eq!(emitted, 0);
    let mut pacer = media::Pacer::new(15, media::ManualClock::new()).unwrap();
    pacer.push(0_u8);
    let Some(media::Paced { slot, .. }) = pacer.poll() else {
        panic!("first paced frame must be due immediately");
    };
    assert_eq!(slot, 0);

    let sony::Quirks { usb_pd_capable, .. } = sony::Quirks::default();
    assert!(!usb_pd_capable);
    let _: fn(Option<u8>, sony::PowerSource) -> sony::Battery = sony::Battery::new;
    let battery = sony::Battery::new(Some(80), sony::PowerSource::Battery);
    let sony::Battery {
        percent,
        indicator,
        source,
        ..
    } = battery;
    assert_eq!(percent, Some(80));
    assert_eq!(indicator, None);
    assert_eq!(source, sony::PowerSource::Battery);
    let _: fn(sony::UsbPowerStatus) -> bool =
        |sony::UsbPowerStatus { usb_pd_capable, .. }| usb_pd_capable;
    let _: fn(sony::SilentShooting) -> Option<sony::SilentMode> =
        |sony::SilentShooting { silent_mode, .. }| silent_mode;
    let _: fn(sony::LiveViewHeader) -> u32 = |sony::LiveViewHeader { jpeg_offset, .. }| jpeg_offset;

    let _: fn(transport::usb::CameraInfo) -> u16 =
        |transport::usb::CameraInfo { vendor_id, .. }| vendor_id;

    let _: fn(std::path::PathBuf, String, String, String, u32) -> transport::v4l2::V4l2DeviceInfo =
        transport::v4l2::V4l2DeviceInfo::new;
    let v4l2_info = transport::v4l2::V4l2DeviceInfo::new(
        std::path::PathBuf::from("/dev/video0"),
        "uvcvideo".into(),
        "Synthetic Cam".into(),
        "usb-0000:00:14.0-1".into(),
        transport::v4l2::V4L2_CAP_VIDEO_CAPTURE | transport::v4l2::V4L2_CAP_STREAMING,
    );
    let transport::v4l2::V4l2DeviceInfo {
        driver,
        vendor_id,
        product_id,
        serial,
        usb_port,
        node_index,
        ..
    } = v4l2_info;
    assert_eq!(driver, "uvcvideo");
    assert_eq!(
        (vendor_id, product_id, usb_port, node_index),
        (None, None, None, None)
    );
    assert!(serial.is_none());
}

// Explicit arms catch variant removal; `#[deny(unreachable_patterns)]` on `_ =>` catches
// accidental `#[non_exhaustive]` removal.
#[test]
fn non_exhaustive_enum_guards() {
    guard_cli_enums();
    guard_config_enums();
    guard_media_enums();
    guard_service_and_detect_enums();
    guard_sony_enums();
    guard_supervisor_enums();
    guard_transport_enums();
    guard_rtp_and_rtsp_enums();
    guard_onvif_enums();
    guard_onvif_model_service_and_discovery_enums();
    guard_onvif_ptz_and_imaging_enums();
    guard_detect_enums();
    guard_ptp_and_remaining_transport_enums();
    guard_canon_enums();
    guard_fujifilm_enums();
    guard_nikon_enums();
    guard_ptp_rtp_rtsp_wire_error_enums();
    guard_onvif_wire_error_enums();
    guard_feature_error_enums();
}

#[test]
fn non_exhaustive_public_types_support_wildcard_match_and_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    assert_config_structs_non_exhaustive()?;
    assert_supervisor_non_exhaustive()?;
    assert_cli_and_service_non_exhaustive()?;
    assert_media_and_transport_non_exhaustive()?;
    assert_detect_and_discovery_structs_non_exhaustive();
    assert_onvif_and_rtsp_semver_guards()?;
    assert_detect_media_sony_transport_semver_guards();
    Ok(())
}

type EncodeFn = fn(
    &mut media::SoftwareH264Encoder,
    &media::I420Frame,
    &mut Vec<u8>,
) -> Result<media::EncodedFrame, media::EncodeError>;
type JpegDimsFn = fn(&[u8]) -> Result<(u32, u32), media::JpegError>;
type JpegDecoderDimsFn = fn(&media::JpegDecoder, &[u8]) -> Result<(u32, u32), media::JpegError>;
type RtpPacketizeFn<P, E> = fn(&mut P, &[u8], u32, &mut rtp::PacketPool) -> Result<(), E>;
type LetterboxSpecNewFn = fn(
    u32,
    u32,
    detect::PixelLayout,
    [f32; 3],
    [f32; 3],
    f32,
) -> Result<detect::LetterboxSpec, detect::PreprocessError>;
type ToNormalizedBoxFn = fn(
    &detect::LetterboxTransform,
    f32,
    f32,
    f32,
    f32,
) -> Result<detect::NormalizedBox, detect::TypeError>;

fn annexb_new(bytes: &[u8]) -> rtp::h264::AnnexB<'_> {
    rtp::h264::AnnexB::new(bytes)
}

fn parse_jpeg_info(data: &[u8]) -> Result<rtp::jpeg::JpegInfo<'_>, rtp::jpeg::JpegError> {
    rtp::jpeg::JpegInfo::parse(data)
}

fn jpeg_info_tables<'a, 'b>(info: &'b rtp::jpeg::JpegInfo<'a>) -> &'b [&'a [u8]; 2] {
    info.tables()
}

#[test]
fn media_public_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}
    fn accepts_clock<C: media::Clock>() {}
    fn accepts_encoder<E: media::Encoder>() {}

    accepts_clock::<media::SystemClock>();
    let _: fn() -> media::SystemClock = media::SystemClock::new;
    let _: fn(&media::SystemClock) -> std::time::Duration = media::Clock::now;

    accepts_encoder::<media::SoftwareH264Encoder>();
    let _: fn(media::EncoderConfig) -> Result<media::SoftwareH264Encoder, media::EncodeError> =
        media::Encoder::configure;
    let _: fn(&media::SoftwareH264Encoder) -> &media::EncoderConfig = media::Encoder::config;
    let _: fn(&media::SoftwareH264Encoder) -> &[u8] = media::Encoder::sps;
    let _: fn(&media::SoftwareH264Encoder) -> &[u8] = media::Encoder::pps;
    let _: fn(&mut media::SoftwareH264Encoder) = media::Encoder::force_keyframe;
    let _: EncodeFn = media::Encoder::encode;

    let _: fn() -> media::JpegDecoder = media::JpegDecoder::new;
    let _: fn(u64) -> media::JpegDecoder = media::JpegDecoder::with_max_pixels;
    let _: JpegDimsFn = media::JpegDecoder::dimensions;
    let _: JpegDecoderDimsFn = media::JpegDecoder::dimensions_within;

    let _: [u8; 6] = [
        media::annexb::NAL_SLICE,
        media::annexb::NAL_IDR,
        media::annexb::NAL_SEI,
        media::annexb::NAL_SPS,
        media::annexb::NAL_PPS,
        media::annexb::NAL_AUD,
    ];
    accepts_type::<media::annexb::NalUnits<'_>>();
    let _: fn(&[u8]) -> media::annexb::NalUnits<'_> = media::annexb::nal_units;
    let _: fn(&[u8]) -> Option<u8> = media::annexb::nal_unit_type;
    let _: fn(&[u8]) -> bool = media::annexb::contains_idr;
    let _: fn(&[u8]) -> Option<[u8; 3]> = media::annexb::sps_profile_level_id;
}

#[test]
fn rtp_and_detect_public_entry_points_remain_reachable() {
    fn accepts_type<T: ?Sized>() {}

    let _ = rtp::Header {
        marker: true,
        payload_type: rtp::jpeg::PAYLOAD_TYPE,
        sequence: 1,
        timestamp: 2,
        ssrc: 3,
    };
    let _: fn(rtp::Header, &mut [u8]) -> Result<(), rtp::HeaderError> = rtp::Header::encode;
    let _: fn(&[u8]) -> Result<rtp::Header, rtp::HeaderError> = rtp::Header::decode;
    let _ = rtp::StreamConfig {
        payload_type: 96,
        ssrc: 1,
        mtu: 1200,
        initial_sequence: 0,
    };
    let _: fn(std::time::Duration, u32) -> u32 = rtp::timestamp_from_duration;
    let _: fn(std::time::Instant, std::time::Instant, u32) -> u32 = rtp::timestamp_from_instants;

    accepts_type::<rtp::h264::AnnexB<'_>>();
    let _: fn(&[u8]) -> rtp::h264::AnnexB<'_> = annexb_new;
    let _: fn(rtp::StreamConfig) -> Result<rtp::h264::H264Packetizer, rtp::h264::H264Error> =
        rtp::h264::H264Packetizer::new;
    let _: fn(&rtp::h264::H264Packetizer) -> u16 = rtp::h264::H264Packetizer::next_sequence;
    let _: RtpPacketizeFn<rtp::h264::H264Packetizer, rtp::h264::H264Error> =
        rtp::h264::H264Packetizer::packetize;
    let _ = rtp::h264::ParameterSets {
        sps: Vec::new(),
        pps: Vec::new(),
    };
    let _: fn(&[u8]) -> Result<rtp::h264::ParameterSets, rtp::h264::ParameterSetError> =
        rtp::h264::ParameterSets::from_annex_b;
    let _: fn(&rtp::h264::ParameterSets) -> String = rtp::h264::ParameterSets::sprop_parameter_sets;
    let _: fn(&rtp::h264::ParameterSets) -> Option<String> =
        rtp::h264::ParameterSets::profile_level_id;

    let _: u8 = rtp::jpeg::PAYLOAD_TYPE;
    let _: u16 = rtp::jpeg::MAX_DIMENSION;
    let _: [rtp::jpeg::Sampling; 2] = [rtp::jpeg::Sampling::Yuv422, rtp::jpeg::Sampling::Yuv420];
    accepts_type::<rtp::jpeg::JpegInfo<'_>>();
    let _ = parse_jpeg_info;
    let _ = jpeg_info_tables;
    let _: fn(rtp::StreamConfig) -> Result<rtp::jpeg::JpegPacketizer, rtp::jpeg::JpegError> =
        rtp::jpeg::JpegPacketizer::new;
    let _: fn(&rtp::jpeg::JpegPacketizer) -> u16 = rtp::jpeg::JpegPacketizer::next_sequence;
    let _: RtpPacketizeFn<rtp::jpeg::JpegPacketizer, rtp::jpeg::JpegError> =
        rtp::jpeg::JpegPacketizer::packetize;

    let _: [detect::PixelLayout; 2] = [detect::PixelLayout::Chw, detect::PixelLayout::Hwc];
    let _: LetterboxSpecNewFn = detect::LetterboxSpec::new;
    let _: fn(u32, u32) -> Result<detect::LetterboxSpec, detect::PreprocessError> =
        detect::LetterboxSpec::nanodet_plus;
    let _: fn(u32, u32) -> Result<detect::LetterboxSpec, detect::PreprocessError> =
        detect::LetterboxSpec::yolox;
    let _: fn(&detect::LetterboxSpec) -> u32 = detect::LetterboxSpec::target_width;
    let _: fn(&detect::LetterboxSpec) -> u32 = detect::LetterboxSpec::target_height;
    let _: fn(&detect::LetterboxSpec) -> detect::PixelLayout = detect::LetterboxSpec::layout;
    let _: fn(&detect::LetterboxSpec) -> [f32; 3] = detect::LetterboxSpec::mean_bgr;
    let _: fn(&detect::LetterboxSpec) -> [f32; 3] = detect::LetterboxSpec::std_bgr;
    let _: fn(&detect::LetterboxSpec) -> f32 = detect::LetterboxSpec::pad_value;
    let _: fn(&detect::LetterboxSpec) -> usize = detect::LetterboxSpec::tensor_len;
    accepts_type::<detect::LetterboxTransform>();
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::src_width;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::src_height;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::target_width;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::target_height;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::resized_width;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::resized_height;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::pad_x;
    let _: fn(&detect::LetterboxTransform) -> u32 = detect::LetterboxTransform::pad_y;
    let _: fn(&detect::LetterboxTransform) -> f32 = detect::LetterboxTransform::scale_x;
    let _: fn(&detect::LetterboxTransform) -> f32 = detect::LetterboxTransform::scale_y;
    let _: ToNormalizedBoxFn = detect::LetterboxTransform::to_normalized_box;
    let _: fn(Vec<detect::Detection>, f32, usize) -> Vec<detect::Detection> = detect::nms;
}
