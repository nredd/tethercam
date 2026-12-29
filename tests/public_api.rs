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
    let _: fn(&supervisor::CounterSnapshot) -> [u64; 5] = |c| {
        [
            c.snapshots_fallback,
            c.resolution_changes,
            c.event_stills_captured,
            c.event_stills_skipped,
            c.event_stills_failed,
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
    let _: [u16; 11] = [
        canon::op::GET_OBJECT,
        canon::op::REMOTE_RELEASE,
        canon::op::SET_DEVICE_PROP_VALUE_EX,
        canon::op::SET_REMOTE_MODE,
        canon::op::SET_EVENT_MODE,
        canon::op::GET_EVENT_DATA,
        canon::op::TRANSFER_COMPLETE,
        canon::op::CANCEL_TRANSFER,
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
    let _ = canon::CanonConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
    )
    .with_capture_timeout(std::time::Duration::from_secs(15));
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
    let _ = fujifilm::FujifilmConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(15),
    );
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
    let _ = nikon::NikonConfig::new(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(15),
    );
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

fn assert_config_enums_non_exhaustive() {
    let err_tag = match config::Error::ConfigDirectory {
        config::Error::ConfigDirectory => "config_dir",
        _ => "other",
    };
    assert_eq!(err_tag, "config_dir");
    let capture_tag = match config::CaptureMode::default() {
        config::CaptureMode::LiveView => "live_view",
        _ => "other",
    };
    assert_eq!(capture_tag, "live_view");
    let encoder_tag = match config::VideoEncoder::default() {
        config::VideoEncoder::Software => "software",
        _ => "other",
    };
    assert_eq!(encoder_tag, "software");
    let backend_tag = match config::CameraBackend::default() {
        config::CameraBackend::Usb => "usb",
        _ => "other",
    };
    assert_eq!(backend_tag, "usb");
    let stream_tag = match config::V4l2StreamKind::default() {
        config::V4l2StreamKind::Rgb => "rgb",
        _ => "other",
    };
    assert_eq!(stream_tag, "rgb");
    let fmt_tag = match config::V4l2PixelFormat::default() {
        config::V4l2PixelFormat::Auto => "auto",
        _ => "other",
    };
    assert_eq!(fmt_tag, "auto");
    let idle_tag = match config::IdleStreaming::default() {
        config::IdleStreaming::Stop => "stop",
        _ => "other",
    };
    assert_eq!(idle_tag, "stop");
    let ir_tag = match config::V4l2IrEmitter::Auto {
        config::V4l2IrEmitter::Auto => "auto",
        _ => "other",
    };
    assert_eq!(ir_tag, "auto");
    let model_tag = match config::DetectModelFormat::default() {
        config::DetectModelFormat::NanoDetPlus320 => "nanodet_plus_320",
        _ => "other",
    };
    assert_eq!(model_tag, "nanodet_plus_320");
    let class_tag = match config::DetectClass::Person {
        config::DetectClass::Person => "person",
        _ => "other",
    };
    assert_eq!(class_tag, "person");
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
    let open_tag = match supervisor::OpenError::Disconnected {
        supervisor::OpenError::Disconnected => "disconnected",
        _ => "other",
    };
    assert_eq!(open_tag, "disconnected");
    let run_tag = match supervisor::RunError::CameraStopped {
        supervisor::RunError::CameraStopped => "camera_stopped",
        _ => "other",
    };
    assert_eq!(run_tag, "camera_stopped");
    let Err(sup_err) = supervisor::Supervisor::new(
        DummyFactory,
        sony::SonyConfig::default(),
        ptp::session::SessionConfig::default(),
        std::time::Duration::ZERO,
    ) else {
        return Err("zero frame interval must fail".into());
    };
    let sup_tag = match sup_err {
        supervisor::SupervisorError::FrameInterval => "frame_interval",
        _ => "other",
    };
    assert_eq!(sup_tag, "frame_interval");
    let Ok((_, control)) = supervisor::Supervisor::new(
        DummyFactory,
        sony::SonyConfig::default(),
        ptp::session::SessionConfig::default(),
        std::time::Duration::from_millis(100),
    ) else {
        return Err("valid frame interval must succeed".into());
    };
    let status_tag = match control.status() {
        supervisor::CameraStatus::Disconnected => "disconnected",
        _ => "other",
    };
    assert_eq!(status_tag, "disconnected");
    let pipe_tag = match supervisor::PipelineError::Worker {
        supervisor::PipelineError::Worker => "worker",
        _ => "other",
    };
    assert_eq!(pipe_tag, "worker");
    let _: &[detect::ObjectClass] = detect::ObjectClass::ALL;
    let supervisor::CounterSnapshot { frames_fetched, .. } = control.counters();
    assert_eq!(frames_fetched, 0);
    Ok(())
}

fn assert_cli_and_service_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let cli_err_tag = match cli::Error::NoCamera {
        cli::Error::NoCamera => "no_camera",
        _ => "other",
    };
    assert_eq!(cli_err_tag, "no_camera");
    let cause_tag = match cli::FirstFrameCause::Timeout {
        cli::FirstFrameCause::Timeout => "timeout",
        _ => "other",
    };
    assert_eq!(cause_tag, "timeout");
    let Err(parse_err) = cli::Options::parse(["--unknown".into()]) else {
        return Err("unknown option must fail".into());
    };
    let parse_tag = match parse_err {
        cli::ParseError::Invalid => "invalid",
        _ => "other",
    };
    assert_eq!(parse_tag, "invalid");
    let cli::Options {
        command, report, ..
    } = cli::Options::parse(["--version".into()])?;
    assert!(!report);
    let command_tag = match command {
        cli::Command::Version => "version",
        _ => "other",
    };
    assert_eq!(command_tag, "version");
    let args = ["detect".into(), "verify-model".into(), "model.onnx".into()];
    let cli::Options { command, .. } = cli::Options::parse(args)?;
    let detect_tag = match command {
        cli::Command::Detect { action } => match action {
            cli::DetectAction::VerifyModel { .. } => "verify_model",
            _ => "other_action",
        },
        _ => "other_command",
    };
    assert_eq!(detect_tag, "verify_model");
    let action_tag = match service::Action::Status {
        service::Action::Status => "status",
        _ => "other",
    };
    assert_eq!(action_tag, "status");
    let svc_err_tag = match service::Error::Invalid {
        service::Error::Invalid => "invalid",
        _ => "other",
    };
    assert_eq!(svc_err_tag, "invalid");
    let svc_status_tag = match service::Status::Absent {
        service::Status::Absent => "absent",
        _ => "other",
    };
    assert_eq!(svc_status_tag, "absent");
    Ok(())
}

fn assert_media_and_transport_non_exhaustive() -> Result<(), Box<dyn std::error::Error>> {
    let Err(frame_err) = media::I420Frame::new(0, 0) else {
        return Err("zero frame dimensions must fail".into());
    };
    let frame_err_tag = match frame_err {
        media::FrameError::InvalidDimensions { .. } => "invalid_dimensions",
        _ => "other",
    };
    assert_eq!(frame_err_tag, "invalid_dimensions");
    let payload = media::FramePayload::jpeg(std::sync::Arc::from([0xFF_u8, 0xD8]), 2, 2)?;
    let payload_tag = match payload {
        media::FramePayload::Jpeg { .. } => "jpeg",
        _ => "other",
    };
    assert_eq!(payload_tag, "jpeg");
    let profile_tag = match media::Profile::default() {
        media::Profile::Baseline => "baseline",
        _ => "other",
    };
    assert_eq!(profile_tag, "baseline");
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
    let enc_err_tag = match enc_err {
        media::EncodeError::InvalidFrameRate(_) => "invalid_frame_rate",
        _ => "other",
    };
    assert_eq!(enc_err_tag, "invalid_frame_rate");
    let pref_tag = match media::EncoderPreference::default() {
        media::EncoderPreference::Software => "software",
        _ => "other",
    };
    assert_eq!(pref_tag, "software");
    let configured = media::configure_encoder(enc_cfg, media::EncoderPreference::Software, None)?;
    let configured_tag = match configured {
        media::ConfiguredEncoder::Software(_) => "software",
        _ => "other",
    };
    assert_eq!(configured_tag, "software");
    let transport_tag = match transport::TransportError::Timeout {
        transport::TransportError::Timeout => "timeout",
        _ => "other",
    };
    assert_eq!(transport_tag, "timeout");
    let usb_tag = match transport::usb::UsbError::NoCamera {
        transport::usb::UsbError::NoCamera => "no_camera",
        _ => "other",
    };
    assert_eq!(usb_tag, "no_camera");
    let v4l2_tag = match transport::v4l2::V4l2Error::NoDevice {
        transport::v4l2::V4l2Error::NoDevice => "no_device",
        _ => "other",
    };
    assert_eq!(v4l2_tag, "no_device");
    let sony_tag = match sony::SonyError::LiveViewNotReady {
        sony::SonyError::LiveViewNotReady => "live_view_not_ready",
        _ => "other",
    };
    assert_eq!(sony_tag, "live_view_not_ready");
    Ok(())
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

#[test]
fn non_exhaustive_enum_variant_removal_guards() {
    guard_cli_enums();
    guard_config_enums();
    guard_media_enums();
    guard_service_and_detect_enums();
    guard_sony_enums();
    guard_supervisor_enums();
    guard_transport_enums();
}

#[test]
fn non_exhaustive_public_types_support_wildcard_match_and_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    assert_config_enums_non_exhaustive();
    assert_config_structs_non_exhaustive()?;
    assert_supervisor_non_exhaustive()?;
    assert_cli_and_service_non_exhaustive()?;
    assert_media_and_transport_non_exhaustive()?;
    Ok(())
}
