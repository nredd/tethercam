//! Guard against deriving `Debug` directly on raw credential fields and header maps.
//!
//! References:
//! - <https://docs.rs/syn/2/syn/visit/trait.Visit.html>
//! - <https://github.com/nredd/tethercam/blob/main/docs/architecture.md#security-model>

use std::fs;
use std::path::Path;
use std::time::Duration;

use syn::visit::Visit;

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

fn sensitive_fields(type_name: &str, fields: &syn::Fields) -> bool {
    fields.iter().any(|field| {
        let Some(name) = &field.ident else {
            return false;
        };
        let name = name.to_string();
        let sensitive_body =
            name == "body" && (type_name.contains("Request") || type_name.contains("Response"));
        let replay_cache = name == "seen" && type_name == "WsseVerifier";
        let camera_metadata = (name == "filename"
            && (type_name == "CanonEventObjectAdded"
                || type_name == "CanonEventRequestObjectTransfer"
                || type_name == "ObjectInfo"))
            || (name == "value" && type_name == "CanonEventPropertyChanged")
            || (name == "properties" && type_name == "PropertyTable")
            || (name == "session" && type_name == "SonyDriver")
            || (name == "data"
                && matches!(
                    type_name,
                    "CapturedImage" | "CapturedStill" | "Outcome" | "JpegFrame" | "IccReply"
                ));
        let payload_buffer = (name == "payload" && type_name == "Container")
            || (matches!(name.as_str(), "transport" | "buffer" | "leftover")
                && type_name == "Session")
            || (matches!(name.as_str(), "y" | "u" | "v") && type_name == "I420Frame")
            || (name == "scratch" && matches!(type_name, "UsbTransport" | "JpegDecoder"));
        if !sensitive_body
            && !replay_cache
            && !camera_metadata
            && !payload_buffer
            && ![
                "username",
                "password",
                "ha1",
                "ha1_sha256",
                "ha1_md5",
                "secret",
                "camera_id",
                "camera_serial",
                "serial",
                "serial_number",
                "authorization",
                "response",
                "headers",
                "nonce",
                "nonces",
                "nonce_counts",
                "cnonce",
                "www_authenticate",
                "subscription_token",
            ]
            .contains(&name.as_str())
        {
            return false;
        }
        !redacted(&field.ty)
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
        if derives_debug(&item.attrs)
            && (item.ident == "Headers" || sensitive_fields(&item.ident.to_string(), &item.fields))
        {
            self.violations.push(item.ident.to_string());
        }
        syn::visit::visit_item_struct(self, item);
    }

    fn visit_item_enum(&mut self, item: &'ast syn::ItemEnum) {
        if derives_debug(&item.attrs)
            && item.variants.iter().any(|variant| {
                sensitive_fields(&format!("{}{}", item.ident, variant.ident), &variant.fields)
            })
        {
            self.violations.push(item.ident.to_string());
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

#[test]
fn guard_detects_raw_secrets_and_header_maps() {
    let file = syn::parse_file(
        r"
        #[derive(Debug)] struct Bad { password: String }
        #[derive(Debug)] struct AlsoBad { authorization: Option<String> }
        #[derive(Debug)] struct Headers(Vec<(String, String)>);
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
    ",
    )
    .unwrap();
    let mut guard = Guard::default();
    guard.visit_file(&file);
    assert_eq!(
        guard.violations,
        [
            "Bad",
            "AlsoBad",
            "Headers",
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
            "JpegDecoder"
        ]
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
