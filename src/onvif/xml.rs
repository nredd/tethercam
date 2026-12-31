//! Shared bounded XML and SOAP parsing helpers for ONVIF service modules.
//!
//! References:
//! - [SOAP 1.2 Part 1](https://www.w3.org/TR/soap12-part1/)
//! - [XML Schema Part 2: Datatypes](https://www.w3.org/TR/xmlschema-2/)

use super::soap::{Element, Envelope, Fault, SoapError, SoapLimits};

/// Maximum length in bytes of an ONVIF reference token accepted by PTZ and Imaging handlers.
pub(super) const MAX_TOKEN_LEN: usize = 64;

/// Maximum length in Unicode scalar values of a human-readable label (such as a preset name).
pub(super) const MAX_LABEL_LEN: usize = 64;

/// Parse raw HTTP body bytes as a bounded SOAP 1.2 envelope, mapping errors onto SOAP faults.
pub(super) fn parse_soap_envelope(body: &[u8]) -> Result<Envelope, Fault> {
    Envelope::parse(body, &SoapLimits::default()).map_err(|err| match err {
        SoapError::VersionMismatch => Fault::version_mismatch(),
        _ => Fault::malformed(),
    })
}

/// Whether `token` is a non-empty bounded ASCII ONVIF reference token (`[A-Za-z0-9_.-]`).
pub(crate) fn is_valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Whether `label` is a non-empty bounded display name with no control characters.
pub(crate) fn is_valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.chars().count() <= MAX_LABEL_LEN
        && !label.chars().any(char::is_control)
}

/// Parse an `xs:float` string, rejecting non-finite (`NaN`, `inf`, `-inf`) and malformed inputs.
pub(super) fn parse_finite_f32(raw: &str) -> Option<f32> {
    let value = raw.trim().parse::<f32>().ok()?;
    value.is_finite().then(|| normalize_zero(value))
}

/// Parse an `xs:boolean` lexical value (`true`, `false`, `1`, `0`).
pub(super) fn parse_xs_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Replace `-0.0` with `0.0` so serialized XML coordinates never emit `-0`.
pub(super) fn normalize_zero(value: f32) -> f32 {
    if value == 0.0 { 0.0 } else { value }
}

/// Validate that `value` is finite and within `min..=max`, normalizing `-0.0` to `0.0`.
pub(super) fn checked_finite_range(value: f32, min: f32, max: f32) -> Option<f32> {
    (value.is_finite() && value >= min && value <= max).then(|| normalize_zero(value))
}

/// Return the first child element named `child_name` unless it carries `xsi:nil="true"` or
/// `xsi:nil="1"`.
pub(super) fn non_nil_child<'a>(op: &'a Element, child_name: &str) -> Option<&'a Element> {
    op.child(child_name).filter(|el| !el.is_xsi_nil())
}

/// Extract trimmed text from an optional child element `child_name`, treating missing, empty, or
/// `xsi:nil="true"` / `xsi:nil="1"` elements as `None`.
pub(super) fn optional_child_text<'a>(op: &'a Element, child_name: &str) -> Option<&'a str> {
    let text = non_nil_child(op, child_name)?.text.trim();
    if text.is_empty() { None } else { Some(text) }
}

/// Parse an optional `xs:boolean` child element, returning `Some(default)` when absent, empty, or
/// `xsi:nil="true"` / `xsi:nil="1"`, or `None` when present with an invalid lexical boolean.
pub(super) fn parse_optional_bool(op: &Element, child_name: &str, default: bool) -> Option<bool> {
    match optional_child_text(op, child_name) {
        Some(raw) => parse_xs_bool(raw),
        None => Some(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::soap::{FaultCode, NS_SOAP11, NS_SOAP12};

    #[test]
    fn soap_envelope_maps_version_mismatch_and_malformed() {
        let soap11 =
            format!(r#"<s:Envelope xmlns:s="{NS_SOAP11}"><s:Body><x/></s:Body></s:Envelope>"#);
        let err11 = parse_soap_envelope(soap11.as_bytes()).unwrap_err();
        assert_eq!(err11.code, FaultCode::VersionMismatch);

        let err_bad = parse_soap_envelope(b"not xml").unwrap_err();
        assert_eq!(err_bad.code, FaultCode::Sender);

        let soap12 =
            format!(r#"<s:Envelope xmlns:s="{NS_SOAP12}"><s:Body><x/></s:Body></s:Envelope>"#);
        let env = parse_soap_envelope(soap12.as_bytes()).unwrap();
        assert_eq!(env.operation.name, "x");
    }

    #[test]
    fn validates_tokens_labels_floats_and_booleans() {
        assert!(is_valid_token("main_0.1-a"));
        assert!(!is_valid_token(""));
        assert!(!is_valid_token(&"a".repeat(MAX_TOKEN_LEN + 1)));
        assert!(!is_valid_token("bad space"));
        assert!(!is_valid_token("ctrl\x07"));

        assert!(is_valid_label("Front Door 1"));
        assert!(!is_valid_label("   "));
        assert!(!is_valid_label(&"x".repeat(MAX_LABEL_LEN + 1)));
        assert!(!is_valid_label("line\nbreak"));

        assert_eq!(parse_finite_f32(" 0.5 "), Some(0.5));
        assert_eq!(
            parse_finite_f32("-0.0").unwrap().to_bits(),
            0.0_f32.to_bits()
        );
        assert_eq!(parse_finite_f32("NaN"), None);
        assert_eq!(parse_finite_f32("inf"), None);
        assert_eq!(parse_finite_f32("-inf"), None);
        assert_eq!(parse_finite_f32("abc"), None);

        assert_eq!(parse_xs_bool("true"), Some(true));
        assert_eq!(parse_xs_bool("1"), Some(true));
        assert_eq!(parse_xs_bool("false"), Some(false));
        assert_eq!(parse_xs_bool("0"), Some(false));
        assert_eq!(parse_xs_bool("yes"), None);

        assert_eq!(
            checked_finite_range(-0.0, -1.0, 1.0).unwrap().to_bits(),
            0.0_f32.to_bits()
        );
        assert_eq!(checked_finite_range(f32::NAN, 0.0, 1.0), None);
        assert_eq!(checked_finite_range(-0.1, 0.0, 1.0), None);
        assert_eq!(checked_finite_range(1.1, 0.0, 1.0), None);

        let soap_bool = format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:foo="urn:other"><s:Body><op><Flag>1</Flag><Empty/><Blank>   </Blank><NilTrue xsi:nil="true">nope</NilTrue><NilOne xsi:nil="1">nope</NilOne><NilFalse xsi:nil="false">0</NilFalse><NilZero xsi:nil="0">val</NilZero><Unprefixed nil="true">nope</Unprefixed><Foreign foo:nil="1">nope</Foreign><Shadowed foo:nil="false" xsi:nil="true">nope</Shadowed><Bad>nope</Bad></op></s:Body></s:Envelope>"#
        );
        let op = parse_soap_envelope(soap_bool.as_bytes()).unwrap().operation;
        assert!(op.child("NilTrue").unwrap().is_xsi_nil());
        assert!(op.child("NilOne").unwrap().is_xsi_nil());
        assert!(op.child("Shadowed").unwrap().is_xsi_nil());
        assert!(!op.child("NilFalse").unwrap().is_xsi_nil());
        assert!(!op.child("NilZero").unwrap().is_xsi_nil());
        assert!(!op.child("Unprefixed").unwrap().is_xsi_nil());
        assert!(!op.child("Foreign").unwrap().is_xsi_nil());
        assert!(!op.child("Flag").unwrap().is_xsi_nil());

        assert!(non_nil_child(&op, "Flag").is_some());
        assert!(non_nil_child(&op, "NilTrue").is_none());
        assert!(non_nil_child(&op, "NilOne").is_none());
        assert!(non_nil_child(&op, "NilFalse").is_some());
        assert!(non_nil_child(&op, "Missing").is_none());

        assert_eq!(optional_child_text(&op, "Flag"), Some("1"));
        assert_eq!(optional_child_text(&op, "Empty"), None);
        assert_eq!(optional_child_text(&op, "Blank"), None);
        assert_eq!(optional_child_text(&op, "NilTrue"), None);
        assert_eq!(optional_child_text(&op, "NilOne"), None);
        assert_eq!(optional_child_text(&op, "Shadowed"), None);
        assert_eq!(optional_child_text(&op, "NilFalse"), Some("0"));
        assert_eq!(optional_child_text(&op, "NilZero"), Some("val"));
        assert_eq!(optional_child_text(&op, "Unprefixed"), Some("nope"));
        assert_eq!(optional_child_text(&op, "Foreign"), Some("nope"));
        assert_eq!(optional_child_text(&op, "Missing"), None);

        assert_eq!(parse_optional_bool(&op, "Flag", false), Some(true));
        assert_eq!(parse_optional_bool(&op, "Missing", true), Some(true));
        assert_eq!(parse_optional_bool(&op, "Empty", true), Some(true));
        assert_eq!(parse_optional_bool(&op, "Blank", false), Some(false));
        assert_eq!(parse_optional_bool(&op, "NilTrue", true), Some(true));
        assert_eq!(parse_optional_bool(&op, "NilOne", false), Some(false));
        assert_eq!(parse_optional_bool(&op, "Shadowed", true), Some(true));
        assert_eq!(parse_optional_bool(&op, "NilFalse", true), Some(false));
        assert_eq!(parse_optional_bool(&op, "Unprefixed", true), None);
        assert_eq!(parse_optional_bool(&op, "Foreign", true), None);
        assert_eq!(parse_optional_bool(&op, "Bad", true), None);
    }
}
