//! Guard against deriving `Debug` directly on raw credential fields and header maps.
//!
//! References:
//! - <https://docs.rs/syn/2/syn/visit/trait.Visit.html>
//! - <https://github.com/nredd/tethercam/blob/main/docs/architecture.md#security-model>

use std::fs;
use std::path::Path;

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
            || (name == "data" && (type_name == "CapturedImage" || type_name == "CapturedStill"));
        let usb_payload_buffer = name == "scratch" && type_name == "UsbTransport";
        if !sensitive_body
            && !replay_cache
            && !camera_metadata
            && !usb_payload_buffer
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
            "UsbTransport"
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
