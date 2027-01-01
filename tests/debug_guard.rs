//! Guard against deriving `Debug` directly on raw credential fields and header maps.
//!
//! References:
//! - <https://docs.rs/syn/2/syn/visit/trait.Visit.html>
//! - <https://github.com/nredd/tethercam/blob/main/docs/architecture.md#security-model>

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use syn::visit::Visit;
use tethercam::onvif::discovery;

#[derive(Default)]
struct Guard {
    violations: Vec<String>,
}

fn derives_debug(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("derive"))
        .any(|a| {
            a.parse_args_with(
                syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|paths| {
                paths
                    .iter()
                    .any(|p| p.segments.last().is_some_and(|s| s.ident == "Debug"))
            })
        })
}

fn is_raw_secret_field(name: &str) -> bool {
    matches!(
        name,
        "username"
            | "password"
            | "ha1"
            | "ha1_sha256"
            | "ha1_md5"
            | "secret"
            | "camera_id"
            | "camera_serial"
            | "serial"
            | "serial_number"
            | "authorization"
            | "response"
            | "headers"
            | "nonce"
            | "nonces"
            | "nonce_counts"
            | "cnonce"
            | "www_authenticate"
            | "subscription_token"
            | "hw_address"
    )
}

fn is_camera_metadata_field(type_name: &str, name: &str) -> bool {
    (name == "filename"
        && matches!(
            type_name,
            "CanonEventObjectAdded" | "CanonEventRequestObjectTransfer" | "ObjectInfo"
        ))
        || (name == "value" && type_name == "CanonEventPropertyChanged")
        || (name == "properties" && type_name == "PropertyTable")
        || (matches!(name, "factory_default" | "current" | "form")
            && matches!(type_name, "SonyProperty" | "DevicePropDesc"))
}

fn is_payload_buffer_field(type_name: &str, name: &str) -> bool {
    (name == "payload" && matches!(type_name, "Container" | "IncomingInterleaved" | "Outgoing"))
        || (name == "replied" && type_name == "Outgoing")
        || (matches!(name, "buffer" | "leftover") && type_name == "Session")
        || (matches!(name, "y" | "u" | "v") && type_name == "I420Frame")
        || (name == "scratch"
            && matches!(
                type_name,
                "UsbTransport" | "JpegDecoder" | "SoftwareH264Encoder"
            ))
        || (name == "data"
            && matches!(
                type_name,
                "CapturedImage"
                    | "CapturedStill"
                    | "Outcome"
                    | "JpegFrame"
                    | "IccReply"
                    | "PacketPool"
                    | "RgbFrame"
                    | "StillObject"
            ))
        || (matches!(name, "scan" | "tables") && matches!(type_name, "JpegInfo" | "ParsedJpeg"))
        || (name == "pending" && matches!(type_name, "PcmuPacketizer" | "Dispatcher"))
        || (name == "rest" && type_name == "NalUnits")
        || (name == "buf" && matches!(type_name, "Reader" | "Writer" | "Dispatcher"))
        || (name == "bytes"
            && (type_name.starts_with("FramePayload")
                || matches!(type_name, "V4l2Buffer" | "RawV4l2Frame" | "ParsedJpeg")))
        || (name == "jpeg" && type_name == "EventStill")
        || (name == "jpeg_scratch" && matches!(type_name, "Preprocessor" | "DecodeCache"))
        || (name == "tensor_buf" && type_name == "OnnxDetector")
        || (name == "nv12_scratch" && type_name == "VaapiH264Encoder")
        || (name == "will_payload" && type_name == "ConnectPacket")
}

fn is_session_handle_field(type_name: &str, name: &str) -> bool {
    (name == "session"
        && matches!(
            type_name,
            "SonyDriver" | "CanonCamera" | "NikonCamera" | "FujifilmCamera"
        ))
        || (name == "transport" && matches!(type_name, "Session" | "Dispatcher"))
        || (name == "dispatcher" && type_name == "Responder")
        || (name == "inner" && type_name == "Engine")
        || (matches!(name, "admission" | "endpoints") && type_name == "MultiEngine")
}

fn sensitive_fields(type_name: &str, fields: &syn::Fields) -> bool {
    fields.iter().any(|field| {
        let Some(name) = &field.ident else {
            return false;
        };
        let name = name.to_string();
        let sensitive_body =
            name == "body" && (type_name.contains("Request") || type_name.contains("Response"));
        let replay_cache = (name == "seen" && matches!(type_name, "WsseVerifier" | "Dedup"))
            || (name == "buckets" && type_name == "SourceLimiter");
        let xml_attributes = name == "attributes" && type_name == "Element";
        let sensitive = sensitive_body
            || replay_cache
            || xml_attributes
            || is_raw_secret_field(&name)
            || is_camera_metadata_field(type_name, &name)
            || is_payload_buffer_field(type_name, &name)
            || is_session_handle_field(type_name, &name);
        sensitive && !redacted(&field.ty)
    })
}

/// A type whose `Debug` is safe: a redacting wrapper, or an `Option` of one.
fn redacted(ty: &syn::Type) -> bool {
    let syn::Type::Path(path) = ty else {
        return false;
    };
    let Some(last) = path.path.segments.last() else {
        return false;
    };
    if last.ident == "Option"
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && let [syn::GenericArgument::Type(inner)] = args.args.iter().collect::<Vec<_>>().as_slice()
    {
        return redacted(inner);
    }
    last.ident == "Secret" || last.ident == "Headers" || last.ident == "u16"
}

impl<'ast> Visit<'ast> for Guard {
    fn visit_item_struct(&mut self, item: &'ast syn::ItemStruct) {
        let name = item.ident.to_string();
        if derives_debug(&item.attrs)
            && (matches!(
                name.as_str(),
                "Headers" | "Packet" | "Secret" | "IccDeviceId"
            ) || sensitive_fields(&name, &item.fields))
        {
            self.violations.push(name);
        }
        syn::visit::visit_item_struct(self, item);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        let name = item.ident.to_string();
        if derives_debug(&item.attrs)
            && (name == "EventSnapshot"
                || item.variants.iter().any(|variant| {
                    sensitive_fields(&format!("{name}{}", variant.ident), &variant.fields)
                }))
        {
            self.violations.push(name);
        }
        syn::visit::visit_item_enum(self, item);
    }
}

fn scan_dir(path: &Path, guard: &mut Guard) -> Result<(), Box<dyn std::error::Error>> {
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if path.is_dir() {
            scan_dir(&path, guard)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source = fs::read_to_string(&path)?;
            let file = syn::parse_file(&source)?;
            guard.visit_file(&file);
        }
    }
    Ok(())
}

#[test]
fn no_derived_debug_on_raw_secrets() -> Result<(), Box<dyn std::error::Error>> {
    let mut guard = Guard::default();
    scan_dir(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path(),
        &mut guard,
    )?;
    assert!(guard.violations.is_empty(), "{:?}", guard.violations);
    Ok(())
}

const SYNTHETIC_CORE_VIOLATIONS: &str = r"
    #[derive(Debug)] struct Bad { password: String }
    #[derive(Debug)] struct AlsoBad { authorization: Option<String> }
    #[derive(Debug)] struct Headers(Vec<(String, String)>);
    #[derive(Debug)] struct Secret(String);
    #[derive(Debug)] struct IccDeviceId(String);
    #[derive(Debug)] struct Request { body: Vec<u8> }
    #[derive(Debug)] struct ServiceResponse { body: Vec<u8> }
    #[derive(Debug)] struct WsseVerifier { seen: Vec<u8> }
    #[derive(Debug)] struct Response { body: Vec<u8> }
    #[derive(Debug)] struct Challenge { nonce: String, www_authenticate: String }
    #[derive(Debug)] struct Safe { username: Secret, password: Secret, ha1: Secret, headers: Headers, camera_id: Option<Secret>, serial: Option<Secret>, camera_serial: Option<Secret> }
    #[derive(std::fmt::Debug)] struct Qualified { password: String }
    #[derive(Debug)] enum BadEnum { Variant { password: String } }
    #[derive(Debug)] enum Messages { Request { body: Vec<u8> } }
    #[derive(Debug)] struct Listed { camera_id: Option<String> }
    #[derive(Debug)] struct RawSerial { serial: Option<String> }
    #[derive(Debug)] struct RawLegacySerial { camera_serial: Option<String> }
    #[derive(Debug)] struct Sub { subscription_token: String }
    #[derive(Debug)] struct RawSerialNumber { serial_number: String }
    #[derive(Debug)] enum CanonEvent { ObjectAdded { filename: String }, RequestObjectTransfer { filename: String }, PropertyChanged { value: Vec<u8> } }
    #[derive(Debug)] struct RawUsername { username: String }
    #[derive(Debug)] struct RawHa1 { ha1: String }
    #[derive(Debug)] struct RawHa1Sha256 { ha1_sha256: Zeroizing<String> }
    #[derive(Debug)] struct RawHa1Md5 { ha1_md5: String }
    #[derive(Debug)] struct RawNonceCounts { nonce_counts: Mutex<HashMap<String, u32>> }
    #[derive(Debug)] struct ObjectInfo { filename: String }
    #[derive(Debug)] struct CapturedImage { data: Vec<u8> }
    #[derive(Debug)] struct CapturedStill { data: Vec<u8> }
    #[derive(Debug)] struct RawSecret { secret: Zeroizing<[u8; 32]> }
    #[derive(Debug)] struct RawCnonce { cnonce: String }
    #[derive(Debug)] struct UsbTransport { scratch: Vec<u8> }
    #[derive(Debug)] struct SafeScratch { scratch: Vec<u8> }
    #[derive(Debug)] struct ExtDeviceInfo { properties: Vec<u16> }
    #[derive(Debug)] struct Outcome { data: Vec<u8> }
    #[derive(Debug)] struct IccReply { data: Vec<u8> }
    #[derive(Debug)] struct Container<'a> { payload: &'a [u8] }
    #[derive(Debug)] struct Session { buffer: Vec<u8> }
    mod session_leftover { #[derive(Debug)] struct Session { leftover: Vec<u8> } }
    mod session_transport { #[derive(Debug)] struct Session<T> { transport: T } }
    #[derive(Debug)] struct PropertyTable { properties: BTreeMap<u16, SonyProperty> }
    #[derive(Debug)] struct SonyDriver<S> { session: S }
    #[derive(Debug)] struct JpegFrame { data: Vec<u8> }
    #[derive(Debug)] struct I420Frame { y: Vec<u8> }
    mod i420_u { #[derive(Debug)] struct I420Frame { u: Vec<u8> } }
    mod i420_v { #[derive(Debug)] struct I420Frame { v: Vec<u8> } }
    #[derive(Debug)] struct JpegDecoder { scratch: Vec<u8> }
";

const EXPECTED_CORE_VIOLATIONS: &[&str] = &[
    "Bad",
    "AlsoBad",
    "Headers",
    "Secret",
    "IccDeviceId",
    "Request",
    "ServiceResponse",
    "WsseVerifier",
    "Response",
    "Challenge",
    "Qualified",
    "BadEnum",
    "Messages",
    "Listed",
    "RawSerial",
    "RawLegacySerial",
    "Sub",
    "RawSerialNumber",
    "CanonEvent",
    "RawUsername",
    "RawHa1",
    "RawHa1Sha256",
    "RawHa1Md5",
    "RawNonceCounts",
    "ObjectInfo",
    "CapturedImage",
    "CapturedStill",
    "RawSecret",
    "RawCnonce",
    "UsbTransport",
    "Outcome",
    "IccReply",
    "Container",
    "Session",
    "Session",
    "Session",
    "PropertyTable",
    "SonyDriver",
    "JpegFrame",
    "I420Frame",
    "I420Frame",
    "I420Frame",
    "JpegDecoder",
];

const SYNTHETIC_BUFFER_VIOLATIONS: &str = r"
    #[derive(Debug)] struct NetworkInterface { hw_address: String }
    #[derive(Debug)] struct Packet(Arc<[u8]>);
    #[derive(Debug)] struct PacketPool { data: Vec<u8> }
    #[derive(Debug)] struct JpegInfo<'a> { scan: &'a [u8] }
    mod jpeg_info_tables { #[derive(Debug)] struct JpegInfo<'a> { tables: [&'a [u8]; 2] } }
    #[derive(Debug)] struct ParsedJpeg { bytes: Arc<[u8]> }
    mod parsed_jpeg_scan { #[derive(Debug)] struct ParsedJpeg { scan: Range<usize> } }
    mod parsed_jpeg_tables { #[derive(Debug)] struct ParsedJpeg { tables: [[u8; 64]; 2] } }
    #[derive(Debug)] struct PcmuPacketizer { pending: Vec<u8> }
    #[derive(Debug)] enum Incoming { Interleaved { payload: Vec<u8> } }
    #[derive(Debug)] struct NalUnits<'a> { rest: &'a [u8] }
    #[derive(Debug)] struct Reader<'a> { buf: &'a [u8] }
    #[derive(Debug)] struct Writer { buf: Vec<u8> }
    #[derive(Debug)] struct SonyProperty { factory_default: Value }
    mod sony_prop_current { #[derive(Debug)] struct SonyProperty { current: Value } }
    mod sony_prop_form { #[derive(Debug)] struct SonyProperty { form: SonyForm } }
    #[derive(Debug)] struct DevicePropDesc { factory_default: Value }
    mod prop_desc_current { #[derive(Debug)] struct DevicePropDesc { current: Value } }
    mod prop_desc_form { #[derive(Debug)] struct DevicePropDesc { form: PropertyForm } }
    #[derive(Debug)] struct Outgoing { payload: Vec<u8> }
    mod outgoing_replied { #[derive(Debug)] struct Outgoing { replied: Option<Replied> } }
    #[derive(Debug)] struct Responder<T> { dispatcher: T }
    #[derive(Debug)] struct Dispatcher<T> { transport: T }
    mod dispatcher_buf { #[derive(Debug)] struct Dispatcher { buf: Vec<u8> } }
    mod dispatcher_pending { #[derive(Debug)] struct Dispatcher { pending: Vec<u8> } }
    #[derive(Debug)] struct RgbFrame { data: Vec<u8> }
    #[derive(Debug)] enum FramePayload { Jpeg { bytes: Arc<[u8]> } }
    #[derive(Debug)] struct StillObject { data: Vec<u8> }
    #[derive(Debug)] struct EventStill { jpeg: Arc<[u8]> }
    #[derive(Debug)] enum EventSnapshot { Ready(Vec<u8>) }
    #[derive(Debug)] struct V4l2Buffer { bytes: Arc<[u8]> }
    #[derive(Debug)] struct RawV4l2Frame { bytes: Arc<[u8]> }
    #[derive(Debug)] struct Preprocessor { jpeg_scratch: Vec<u8> }
    #[derive(Debug)] struct CanonCamera<S> { session: S }
    #[derive(Debug)] struct NikonCamera<S> { session: S }
    #[derive(Debug)] struct FujifilmCamera<S> { session: S }
    #[derive(Debug)] struct SoftwareH264Encoder { scratch: Vec<u8> }
    #[derive(Debug)] struct DecodeCache { jpeg_scratch: Vec<u8> }
    #[derive(Debug)] struct OnnxDetector { tensor_buf: Vec<f32> }
    #[derive(Debug)] struct VaapiH264Encoder { nv12_scratch: Vec<u8> }
    #[derive(Debug)] struct ConnectPacket<'a> { will_payload: &'a [u8] }
    #[derive(Debug)] struct Element { attributes: Vec<(String, String)> }
    #[derive(Debug)] struct Dedup { seen: VecDeque<String> }
    #[derive(Debug)] struct SourceLimiter { buckets: HashMap<IpAddr, u32> }
    #[derive(Debug)] struct Engine<E> { inner: E }
    #[derive(Debug)] struct MultiEngine { admission: u32 }
    mod multi_engine_endpoints { #[derive(Debug)] struct MultiEngine { endpoints: Vec<u32> } }
";

const EXPECTED_BUFFER_VIOLATIONS: &[&str] = &[
    "NetworkInterface",
    "Packet",
    "PacketPool",
    "JpegInfo",
    "JpegInfo",
    "ParsedJpeg",
    "ParsedJpeg",
    "ParsedJpeg",
    "PcmuPacketizer",
    "Incoming",
    "NalUnits",
    "Reader",
    "Writer",
    "SonyProperty",
    "SonyProperty",
    "SonyProperty",
    "DevicePropDesc",
    "DevicePropDesc",
    "DevicePropDesc",
    "Outgoing",
    "Outgoing",
    "Responder",
    "Dispatcher",
    "Dispatcher",
    "Dispatcher",
    "RgbFrame",
    "FramePayload",
    "StillObject",
    "EventStill",
    "EventSnapshot",
    "V4l2Buffer",
    "RawV4l2Frame",
    "Preprocessor",
    "CanonCamera",
    "NikonCamera",
    "FujifilmCamera",
    "SoftwareH264Encoder",
    "DecodeCache",
    "OnnxDetector",
    "VaapiH264Encoder",
    "ConnectPacket",
    "Element",
    "Dedup",
    "SourceLimiter",
    "Engine",
    "MultiEngine",
    "MultiEngine",
];

fn violations_in(source: &str) -> Vec<String> {
    let file = syn::parse_file(source).unwrap();
    let mut guard = Guard::default();
    guard.visit_file(&file);
    guard.violations
}

#[test]
fn guard_detects_raw_secrets_and_header_maps() {
    assert_eq!(
        violations_in(SYNTHETIC_CORE_VIOLATIONS),
        EXPECTED_CORE_VIOLATIONS
    );
    assert_eq!(
        violations_in(SYNTHETIC_BUFFER_VIOLATIONS),
        EXPECTED_BUFFER_VIOLATIONS
    );
}

#[test]
fn object_info_debug_redacts_filename() {
    let info = tethercam::ptp::ObjectInfo {
        object_format: 0x3801,
        filename: "PRIVATE_DSC0001.JPG".into(),
        ..tethercam::ptp::ObjectInfo::default()
    };
    let shown = format!("{info:?}");
    assert!(shown.contains("filename: \"[REDACTED]\""), "{shown}");
    assert!(!shown.contains("PRIVATE_DSC0001.JPG"), "{shown}");
}

#[test]
fn captured_image_debug_redacts_payload_and_filename() {
    let image = tethercam::sony::CapturedImage {
        info: tethercam::ptp::ObjectInfo {
            object_format: 0x3801,
            filename: "PRIVATE_DSC0002.JPG".into(),
            ..tethercam::ptp::ObjectInfo::default()
        },
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
    };
    let shown = format!("{image:?}");
    assert!(shown.contains("data_bytes: 4"), "{shown}");
    assert!(shown.contains("filename: \"[REDACTED]\""), "{shown}");
    assert!(!shown.contains("PRIVATE_DSC0002.JPG"), "{shown}");
    assert!(!shown.contains("222, 173, 190, 239"), "{shown}");
}

#[test]
fn ptp_sony_and_media_types_debug_redact_raw_buffers() {
    let outcome = tethercam::ptp::session::Outcome {
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
        params: vec![42],
    };
    let outcome_dbg = format!("{outcome:?}");
    assert!(outcome_dbg.contains("Outcome"), "{outcome_dbg}");
    assert!(outcome_dbg.contains("data_bytes: 4"), "{outcome_dbg}");
    assert!(outcome_dbg.contains("params: [42]"), "{outcome_dbg}");
    assert!(!outcome_dbg.contains("222"), "{outcome_dbg}");

    let container = tethercam::ptp::Container {
        kind: tethercam::ptp::ContainerKind::Data,
        code: 0x1009,
        transaction_id: 7,
        payload: &[0xDE, 0xAD, 0xBE, 0xEF],
    };
    let container_dbg = format!("{container:?}");
    assert!(container_dbg.contains("Container"), "{container_dbg}");
    assert!(container_dbg.contains("kind: Data"), "{container_dbg}");
    assert!(container_dbg.contains("code: 4105"), "{container_dbg}");
    assert!(
        container_dbg.contains("transaction_id: 7"),
        "{container_dbg}"
    );
    assert!(
        container_dbg.contains("payload_bytes: 4"),
        "{container_dbg}"
    );
    assert!(!container_dbg.contains("222"), "{container_dbg}");

    let mut properties = tethercam::sony::PropertyTable::new();
    properties.merge(vec![tethercam::sony::SonyProperty {
        code: tethercam::sony::prop::LIVE_VIEW_STATUS,
        get_set: 0,
        enabled: 1,
        factory_default: tethercam::ptp::Value::String("SENSITIVE_DEFAULT".into()),
        current: tethercam::ptp::Value::String("SENSITIVE_CURRENT".into()),
        form: tethercam::sony::SonyForm::None,
    }]);
    let props_dbg = format!("{properties:?}");
    assert!(props_dbg.contains("PropertyTable"), "{props_dbg}");
    assert!(props_dbg.contains("property_count: 1"), "{props_dbg}");
    assert!(!props_dbg.contains("SENSITIVE_DEFAULT"), "{props_dbg}");
    assert!(!props_dbg.contains("SENSITIVE_CURRENT"), "{props_dbg}");

    let payload = vec![0xDE, 0xAD, 0xBE, 0xEF];
    let jpeg = tethercam::media::JpegFrame::new(payload, Duration::from_secs(1));
    let jpeg_dbg = format!("{jpeg:?}");
    assert!(jpeg_dbg.contains("JpegFrame"), "{jpeg_dbg}");
    assert!(jpeg_dbg.contains("data_bytes: 4"), "{jpeg_dbg}");
    assert!(jpeg_dbg.contains("captured_at: 1s"), "{jpeg_dbg}");
    assert!(!jpeg_dbg.contains("222"), "{jpeg_dbg}");

    let mut i420 = tethercam::media::I420Frame::new(8, 8).unwrap();
    let (y, u, v) = i420.planes_mut();
    y.fill(222);
    u.fill(173);
    v.fill(190);
    let i420_dbg = format!("{i420:?}");
    assert!(i420_dbg.contains("I420Frame"), "{i420_dbg}");
    assert!(i420_dbg.contains("width: 8"), "{i420_dbg}");
    assert!(i420_dbg.contains("height: 8"), "{i420_dbg}");
    assert!(i420_dbg.contains("stride_y: 8"), "{i420_dbg}");
    assert!(i420_dbg.contains("stride_c: 4"), "{i420_dbg}");
    assert!(i420_dbg.contains("y_bytes: 64"), "{i420_dbg}");
    assert!(i420_dbg.contains("u_bytes: 16"), "{i420_dbg}");
    assert!(i420_dbg.contains("v_bytes: 16"), "{i420_dbg}");
    assert!(!i420_dbg.contains("222"), "{i420_dbg}");
    assert!(!i420_dbg.contains("173"), "{i420_dbg}");
    assert!(!i420_dbg.contains("190"), "{i420_dbg}");

    let mut encoded = Vec::new();
    tethercam::media::encode_i420_jpeg(&i420, 85, &mut encoded).unwrap();
    let mut decoder = tethercam::media::JpegDecoder::new();
    decoder.decode_into(&encoded, &mut i420).unwrap();
    let decoder_dbg = format!("{decoder:?}");
    assert!(decoder_dbg.contains("JpegDecoder"), "{decoder_dbg}");
    assert!(
        decoder_dbg.contains("max_pixels: 16777216"),
        "{decoder_dbg}"
    );
    assert!(decoder_dbg.contains("scratch_cap: "), "{decoder_dbg}");
    assert!(!decoder_dbg.contains("scratch_cap: 0"), "{decoder_dbg}");
    assert!(!decoder_dbg.contains("scratch: ["), "{decoder_dbg}");
}

#[test]
fn rtp_rtsp_media_and_ptp_codec_debug_redact_raw_buffers() {
    let cfg = tethercam::rtp::StreamConfig {
        payload_type: tethercam::rtp::audio::PAYLOAD_TYPE,
        ssrc: 0x0102_0304,
        mtu: 1400,
        initial_sequence: 10,
    };
    let mut pcmu = tethercam::rtp::PcmuPacketizer::new(cfg, 500).unwrap();
    let mut pool = tethercam::rtp::PacketPool::new();
    pcmu.packetize(&[0xDE; 160], &mut pool);
    let pool_dbg = format!("{pool:?}");
    assert!(pool_dbg.contains("PacketPool"), "{pool_dbg}");
    assert!(pool_dbg.contains("packets: 1"), "{pool_dbg}");
    assert!(pool_dbg.contains("data_bytes: 172"), "{pool_dbg}");
    assert!(pool_dbg.contains("data_cap: "), "{pool_dbg}");
    assert!(!pool_dbg.contains("222"), "{pool_dbg}");

    pcmu.packetize(&[0xDE; 50], &mut pool);
    let pcmu_dbg = format!("{pcmu:?}");
    assert!(pcmu_dbg.contains("PcmuPacketizer"), "{pcmu_dbg}");
    assert!(pcmu_dbg.contains("packet_bytes: 160"), "{pcmu_dbg}");
    assert!(pcmu_dbg.contains("packet_samples: 160"), "{pcmu_dbg}");
    assert!(pcmu_dbg.contains("pending_bytes: 50"), "{pcmu_dbg}");
    assert!(!pcmu_dbg.contains("222"), "{pcmu_dbg}");

    let packet = tethercam::rtsp::source::Packet::new(vec![0xDE, 0xAD, 0xBE, 0xEF]);
    let packet_dbg = format!("{packet:?}");
    assert!(packet_dbg.contains("Packet"), "{packet_dbg}");
    assert!(packet_dbg.contains("bytes: 4"), "{packet_dbg}");
    assert!(!packet_dbg.contains("222"), "{packet_dbg}");

    let i420 = tethercam::media::I420Frame::new(16, 16).unwrap();
    let mut encoded = Vec::new();
    tethercam::media::encode_i420_jpeg(&i420, 85, &mut encoded).unwrap();
    let info = tethercam::rtp::jpeg::JpegInfo::parse(&encoded).unwrap();
    let info_dbg = format!("{info:?}");
    assert!(info_dbg.contains("JpegInfo"), "{info_dbg}");
    assert!(info_dbg.contains("width: 16"), "{info_dbg}");
    assert!(info_dbg.contains("height: 16"), "{info_dbg}");
    assert!(info_dbg.contains("sampling: Yuv420"), "{info_dbg}");
    assert!(info_dbg.contains("restart_interval: None"), "{info_dbg}");
    assert!(
        info_dbg.contains(&format!("scan_bytes: {}", info.scan.len())),
        "{info_dbg}"
    );
    assert!(info_dbg.contains("tables: 2"), "{info_dbg}");
    assert!(
        !info_dbg.contains(&format!("{:?}", info.scan)),
        "{info_dbg}"
    );
    assert!(
        !info_dbg.contains(&format!("{:?}", info.tables()[0])),
        "{info_dbg}"
    );

    let req_wire = b"OPTIONS rtsp://synthetic-user:synthetic-pass@192.0.2.1/live RTSP/1.0\r\n\
        Authorization: Basic c2VjcmV0\r\n\r\n";
    let (incoming_req, _) =
        tethercam::rtsp::message::parse_incoming(req_wire, &tethercam::rtsp::Limits::default())
            .unwrap()
            .unwrap();
    let req_dbg = format!("{incoming_req:?}");
    assert!(req_dbg.contains("Request("), "{req_dbg}");
    assert!(req_dbg.contains("uri: \"[REDACTED]\""), "{req_dbg}");
    assert!(!req_dbg.contains("synthetic-user"), "{req_dbg}");
    assert!(!req_dbg.contains("synthetic-pass"), "{req_dbg}");
    assert!(!req_dbg.contains("c2VjcmV0"), "{req_dbg}");

    let frame = tethercam::rtsp::message::Incoming::Interleaved {
        channel: 2,
        payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
    };
    let frame_dbg = format!("{frame:?}");
    assert!(frame_dbg.contains("Interleaved"), "{frame_dbg}");
    assert!(frame_dbg.contains("channel: 2"), "{frame_dbg}");
    assert!(frame_dbg.contains("payload_bytes: 4"), "{frame_dbg}");
    assert!(!frame_dbg.contains("222"), "{frame_dbg}");

    let nals = tethercam::media::annexb::nal_units(&[0, 0, 0, 1, 0x67, 0xDE, 0xAD, 0xBE, 0xEF]);
    let nals_dbg = format!("{nals:?}");
    assert!(nals_dbg.contains("NalUnits"), "{nals_dbg}");
    assert!(nals_dbg.contains("remaining_bytes: 5"), "{nals_dbg}");
    assert!(!nals_dbg.contains("222"), "{nals_dbg}");

    let reader = tethercam::ptp::Reader::new(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let reader_dbg = format!("{reader:?}");
    assert!(reader_dbg.contains("Reader"), "{reader_dbg}");
    assert!(reader_dbg.contains("remaining_bytes: 4"), "{reader_dbg}");
    assert!(!reader_dbg.contains("222"), "{reader_dbg}");

    let mut writer = tethercam::ptp::Writer::new();
    writer.u32(0xEFBE_ADDE);
    let writer_dbg = format!("{writer:?}");
    assert!(writer_dbg.contains("Writer"), "{writer_dbg}");
    assert!(writer_dbg.contains("written_bytes: 4"), "{writer_dbg}");
    assert!(!writer_dbg.contains("222"), "{writer_dbg}");
}

struct PlainTransport;

impl discovery::Transport for PlainTransport {
    fn recv(
        &mut self, _buf: &mut [u8], _timeout: Duration,
    ) -> Result<Option<discovery::Datagram>, discovery::Error> {
        Ok(None)
    }

    fn send(
        &mut self, _interface: usize, _dest: SocketAddr, _payload: &[u8],
    ) -> Result<(), discovery::Error> {
        Ok(())
    }
}

struct PlainEntropy(u64);

impl discovery::Entropy for PlainEntropy {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1);
        self.0
    }
}

struct PlainClock(Instant);

impl discovery::Clock for PlainClock {
    fn now(&self) -> Instant {
        self.0
    }
}

#[test]
fn property_and_onvif_types_debug_redact_sensitive_fields() {
    let sony_form_val = tethercam::ptp::Value::String("SENSITIVE_SONY_FORM".into());
    let sony_prop = tethercam::sony::SonyProperty {
        code: tethercam::sony::prop::LIVE_VIEW_STATUS,
        get_set: 1,
        enabled: 1,
        factory_default: tethercam::ptp::Value::String("SENSITIVE_SONY_DEF".into()),
        current: tethercam::ptp::Value::String("SENSITIVE_SONY_CUR".into()),
        form: tethercam::sony::SonyForm::Enumeration {
            settable: vec![sony_form_val],
            reported: Vec::new(),
        },
    };
    let sony_dbg = format!("{sony_prop:?}");
    assert!(sony_dbg.contains("SonyProperty"), "{sony_dbg}");
    assert!(sony_dbg.contains("get_set: 1"), "{sony_dbg}");
    assert!(sony_dbg.contains("enabled: 1"), "{sony_dbg}");
    assert!(sony_dbg.contains("data_type: String"), "{sony_dbg}");
    assert!(
        sony_dbg.contains("factory_default: \"[REDACTED]\""),
        "{sony_dbg}"
    );
    assert!(sony_dbg.contains("current: \"[REDACTED]\""), "{sony_dbg}");
    assert!(!sony_dbg.contains("SENSITIVE_SONY_DEF"), "{sony_dbg}");
    assert!(!sony_dbg.contains("SENSITIVE_SONY_CUR"), "{sony_dbg}");
    assert!(!sony_dbg.contains("SENSITIVE_SONY_FORM"), "{sony_dbg}");

    let prop_form_val = tethercam::ptp::Value::String("SENSITIVE_PTP_FORM".into());
    let prop_desc = tethercam::ptp::DevicePropDesc {
        code: tethercam::ptp::DevicePropCode::ARTIST,
        get_set: tethercam::ptp::GetSet::GetSet,
        factory_default: tethercam::ptp::Value::String("SENSITIVE_PTP_DEF".into()),
        current: tethercam::ptp::Value::String("SENSITIVE_PTP_CUR".into()),
        form: tethercam::ptp::PropertyForm::Enumeration(vec![prop_form_val]),
    };
    let prop_dbg = format!("{prop_desc:?}");
    assert!(prop_dbg.contains("DevicePropDesc"), "{prop_dbg}");
    assert!(prop_dbg.contains("get_set: GetSet"), "{prop_dbg}");
    assert!(prop_dbg.contains("data_type: String"), "{prop_dbg}");
    assert!(
        prop_dbg.contains("factory_default: \"[REDACTED]\""),
        "{prop_dbg}"
    );
    assert!(prop_dbg.contains("current: \"[REDACTED]\""), "{prop_dbg}");
    assert!(!prop_dbg.contains("SENSITIVE_PTP_DEF"), "{prop_dbg}");
    assert!(!prop_dbg.contains("SENSITIVE_PTP_CUR"), "{prop_dbg}");
    assert!(!prop_dbg.contains("SENSITIVE_PTP_FORM"), "{prop_dbg}");

    let net_iface = tethercam::onvif::model::NetworkInterface {
        name: "eth0".into(),
        hw_address: "02:aa:bb:cc:dd:ee".into(),
    };
    let net_dbg = format!("{net_iface:?}");
    assert!(net_dbg.contains("NetworkInterface"), "{net_dbg}");
    assert!(net_dbg.contains("name: \"eth0\""), "{net_dbg}");
    assert!(net_dbg.contains("hw_address: \"[REDACTED]\""), "{net_dbg}");
    assert!(!net_dbg.contains("02:aa:bb:cc:dd:ee"), "{net_dbg}");
}

#[test]
fn discovery_outgoing_dispatcher_and_responder_debug_redact_payloads() {
    let uuid = "urn:uuid:00000000-0000-4000-8000-000000000001";
    let iface = discovery::Interface {
        addr: Ipv4Addr::new(192, 0, 2, 10).into(),
        prefix_len: 24,
        index: 1,
    };
    let cfg = discovery::Config::new(
        discovery::EndpointReference::parse(uuid).unwrap(),
        vec!["onvif://www.onvif.org/name/test".into()],
        vec![iface],
        discovery::ServiceAddress {
            port: 8080,
            path: "/onvif/device_service".into(),
        },
    )
    .unwrap();
    let now = Instant::now();

    let mut engine = discovery::Engine::new(cfg.clone(), PlainEntropy(1));
    let hello = engine.hello(now).into_iter().next().unwrap();
    assert_ne!(hello.payload, [] as [u8; 0]);
    let hello_dbg = format!("{hello:?}");
    assert!(hello_dbg.contains("Outgoing"), "{hello_dbg}");
    assert!(hello_dbg.contains("interface: 0"), "{hello_dbg}");
    assert!(hello_dbg.contains("payload_bytes: "), "{hello_dbg}");
    assert!(hello_dbg.contains("has_replied: false"), "{hello_dbg}");
    assert!(!hello_dbg.contains("payload: ["), "{hello_dbg}");
    assert!(
        !hello_dbg.contains(&format!("{:?}", hello.payload)),
        "{hello_dbg}"
    );
    assert!(!hello_dbg.contains(uuid), "{hello_dbg}");

    let msg_id = "urn:uuid:11111111-1111-4111-8111-111111111111";
    let probe = format!(
        r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Header><w:MessageID>{msg_id}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe/></e:Body></e:Envelope>"#
    );
    let peer = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 50), 40_000));
    let reply = engine.handle(now, peer, probe.as_bytes()).unwrap();
    assert_ne!(reply.payload, [] as [u8; 0]);
    let reply_dbg = format!("{reply:?}");
    assert!(reply_dbg.contains("Outgoing"), "{reply_dbg}");
    assert!(reply_dbg.contains("payload_bytes: "), "{reply_dbg}");
    assert!(reply_dbg.contains("has_replied: true"), "{reply_dbg}");
    assert!(!reply_dbg.contains("payload: ["), "{reply_dbg}");
    assert!(
        !reply_dbg.contains(&format!("{:?}", reply.payload)),
        "{reply_dbg}"
    );
    assert!(!reply_dbg.contains(msg_id), "{reply_dbg}");
    assert!(!reply_dbg.contains(uuid), "{reply_dbg}");

    let engine_dbg = format!("{engine:?}");
    assert!(engine_dbg.contains("Engine"), "{engine_dbg}");
    assert!(engine_dbg.contains("MultiEngine"), "{engine_dbg}");
    assert!(engine_dbg.contains("Admission"), "{engine_dbg}");
    assert!(engine_dbg.contains("Dedup"), "{engine_dbg}");
    assert!(engine_dbg.contains("SourceLimiter"), "{engine_dbg}");
    assert!(engine_dbg.contains("seen_len: 1"), "{engine_dbg}");
    assert!(engine_dbg.contains("buckets_len: 1"), "{engine_dbg}");
    assert!(!engine_dbg.contains(uuid), "{engine_dbg}");
    assert!(!engine_dbg.contains(msg_id), "{engine_dbg}");
    assert!(!engine_dbg.contains("192.0.2.10"), "{engine_dbg}");
    assert!(!engine_dbg.contains("192.0.2.50"), "{engine_dbg}");

    let dcfg = discovery::DispatcherConfig::new(vec![cfg.clone()]).unwrap();
    let (mut dispatcher, handles) =
        discovery::Dispatcher::new(dcfg, PlainEntropy(2), PlainTransport, PlainClock(now));
    handles[0].activate();
    dispatcher.start();
    let disp_dbg = format!("{dispatcher:?}");
    assert!(disp_dbg.contains("Dispatcher"), "{disp_dbg}");
    assert!(disp_dbg.contains("endpoints: 1"), "{disp_dbg}");
    assert!(disp_dbg.contains("pending: 2"), "{disp_dbg}");
    assert!(disp_dbg.contains("buf_cap: "), "{disp_dbg}");
    assert!(disp_dbg.contains("stats: Stats"), "{disp_dbg}");
    assert!(disp_dbg.contains("desired_interfaces: 1"), "{disp_dbg}");
    assert!(disp_dbg.contains("unbound: false"), "{disp_dbg}");
    assert!(!disp_dbg.contains("buf: ["), "{disp_dbg}");
    assert!(!disp_dbg.contains("payload: ["), "{disp_dbg}");
    assert!(!disp_dbg.contains(uuid), "{disp_dbg}");

    let mut responder =
        discovery::Responder::new(cfg, PlainEntropy(3), PlainTransport, PlainClock(now));
    responder.start();
    let resp_dbg = format!("{responder:?}");
    assert!(resp_dbg.contains("Responder"), "{resp_dbg}");
    assert!(resp_dbg.contains("dispatcher: Dispatcher"), "{resp_dbg}");
    assert!(resp_dbg.contains("endpoints: 1"), "{resp_dbg}");
    assert!(resp_dbg.contains("pending: 2"), "{resp_dbg}");
    assert!(!resp_dbg.contains("buf: ["), "{resp_dbg}");
    assert!(!resp_dbg.contains("payload: ["), "{resp_dbg}");
    assert!(!resp_dbg.contains(uuid), "{resp_dbg}");
}

#[test]
fn soap_element_encoder_connect_packet_and_secret_debug_redact_sensitive_fields() {
    use tethercam::media::Encoder as _;

    let xml = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><Op secret-attr="SENSITIVE_ATTR_VALUE">SENSITIVE_TEXT_VALUE</Op></s:Body></s:Envelope>"#;
    let env = tethercam::onvif::soap::Envelope::parse(
        xml.as_bytes(),
        &tethercam::onvif::soap::SoapLimits::default(),
    )
    .unwrap();
    let elem_dbg = format!("{:?}", env.operation);
    assert!(elem_dbg.contains("Element"), "{elem_dbg}");
    assert!(elem_dbg.contains("contents: \"<redacted>\""), "{elem_dbg}");
    assert!(!elem_dbg.contains("SENSITIVE_ATTR_VALUE"), "{elem_dbg}");
    assert!(!elem_dbg.contains("secret-attr"), "{elem_dbg}");
    assert!(!elem_dbg.contains("SENSITIVE_TEXT_VALUE"), "{elem_dbg}");

    let encoder_cfg = tethercam::media::EncoderConfig {
        width: 16,
        height: 16,
        fps: 15,
        bitrate_bps: 100_000,
        keyframe_interval: 2,
        profile: tethercam::media::Profile::Baseline,
    };
    let encoder = tethercam::media::SoftwareH264Encoder::configure(encoder_cfg).unwrap();
    let encoder_dbg = format!("{encoder:?}");
    assert!(encoder_dbg.contains("SoftwareH264Encoder"), "{encoder_dbg}");
    assert!(!encoder_dbg.contains("scratch"), "{encoder_dbg}");
    assert!(!encoder_dbg.contains("sps"), "{encoder_dbg}");
    assert!(!encoder_dbg.contains("pps"), "{encoder_dbg}");

    let username = tethercam::config::Secret::new("SENSITIVE_MQTT_USER".into());
    let password = tethercam::config::Secret::new("SENSITIVE_MQTT_PASS".into());
    assert_eq!(format!("{username:?}"), "[REDACTED]");
    assert_eq!(format!("{password:?}"), "[REDACTED]");
    let connect = tethercam::detect::ConnectPacket {
        client_id: "test-client",
        keep_alive_secs: 60,
        username: &username,
        password: &password,
        will_topic: "tethercam/availability",
        will_payload: b"SENSITIVE_WILL_PAYLOAD",
        will_retain: true,
    };
    let connect_dbg = format!("{connect:?}");
    assert!(connect_dbg.contains("ConnectPacket"), "{connect_dbg}");
    assert!(
        connect_dbg.contains("username: [REDACTED]"),
        "{connect_dbg}"
    );
    assert!(
        connect_dbg.contains("password: [REDACTED]"),
        "{connect_dbg}"
    );
    assert!(
        connect_dbg.contains("will_payload_len: 22"),
        "{connect_dbg}"
    );
    assert!(
        !connect_dbg.contains("SENSITIVE_MQTT_USER"),
        "{connect_dbg}"
    );
    assert!(
        !connect_dbg.contains("SENSITIVE_MQTT_PASS"),
        "{connect_dbg}"
    );
    assert!(
        !connect_dbg.contains("SENSITIVE_WILL_PAYLOAD"),
        "{connect_dbg}"
    );
}

#[cfg(feature = "macos-icc")]
#[test]
fn icc_device_id_debug_redacts_value() {
    let id = tethercam::transport::icc::IccDeviceId::new("SENSITIVE_ICC_DEVICE_ID".into()).unwrap();
    let shown = format!("{id:?}");
    assert_eq!(shown, "IccDeviceId(..)");
    assert!(!shown.contains("SENSITIVE_ICC_DEVICE_ID"));
}
