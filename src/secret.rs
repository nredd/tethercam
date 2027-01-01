//! Private shared security primitives: redacting [`Secret`] wrapper, constant-time byte
//! comparison ([`ct_eq`]), unprintable-character filter, RFC 9110 token validator, header-value
//! control check (`is_clean_header_value`), hexadecimal helpers (`hex_lower`, `hex_nibble`), and
//! HTTP Digest parsing helpers (`KnownDigestKey`, `strip_digest_scheme`, `parse_digest_params`)
//! shared across layers without introducing upward dependencies on `config`.
//!
//! References:
//! - [HTTP Digest, RFC 7616](https://www.rfc-editor.org/rfc/rfc7616)
//! - [HTTP Semantics, RFC 9110 Section 5.6.2 (Tokens)](https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2)
//! - [Unicode 17.0 General Categories (`Cc`, `Cf`, `Zl`, `Zp`)](https://www.unicode.org/versions/Unicode17.0.0/)
//! - `docs/architecture.md`, security model

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

/// A secret string, redacted when formatted and cleared on drop.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Construct a secret from an owned string.
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// Expose the secret to an authentication implementation.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Compare two secrets in constant time with respect to their contents.
    #[must_use]
    pub fn constant_time_eq(&self, other: &Self) -> bool {
        constant_time_eq::constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Constant-time equality. Runs over the longer input regardless of where they differ; only
/// the length difference itself is observable.
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// A character that must never reach a terminal, topic, or log line from outside input: a control
/// character (escape sequences, newlines, NUL), a Unicode format character (`Cf`: bidirectional
/// overrides and isolates, zero-width and joiner characters, the BOM, tag characters) or a line or
/// paragraph separator (`Zl`, `Zp`).
///
/// `char::is_control` is the only category the standard library exposes, so the `Cf`, `Zl` and
/// `Zp` ranges are listed explicitly instead of through a new dependency. They are the complete
/// set for Unicode 17.0; a character a later Unicode version adds to those categories is not
/// covered until this list is extended.
pub(crate) fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{AD}'
                | '\u{600}'..='\u{605}'
                | '\u{61C}'
                | '\u{6DD}'
                | '\u{70F}'
                | '\u{890}'..='\u{891}'
                | '\u{8E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

/// Whether `b` is an RFC 9110 Section 5.6.2 token character (`tchar`).
const fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Whether `s` is a non-empty RFC 9110 Section 5.6.2 `token` (`1*tchar`).
pub(crate) fn is_valid_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_tchar)
}

/// Whether `c` is allowed inside an HTTP or RTSP header value (`'\t'` or non-control).
pub(crate) fn is_clean_header_char(c: char) -> bool {
    c == '\t' || !c.is_control()
}

/// Whether `value` contains only printable ASCII (`0x20..=0x7e`), `'\t'`, or non-control
/// Unicode characters (rejecting C0, DEL, and C1 controls such as `\u{0085}`).
pub(crate) fn is_clean_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        || value.chars().all(is_clean_header_char)
}

/// Format bytes as lowercase hexadecimal.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decode one case-insensitive ASCII hexadecimal digit (`0-9`, `a-f`, `A-F`).
pub(crate) const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Recognized RFC 7616 HTTP Digest parameter names, ordered so the eight `qop=auth` required
/// fields occupy bits `0..=7`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum KnownDigestKey {
    Username = 0,
    Realm = 1,
    Nonce = 2,
    Uri = 3,
    Response = 4,
    Qop = 5,
    Nc = 6,
    Cnonce = 7,
    Algorithm = 8,
}

impl KnownDigestKey {
    /// Bitmask covering the eight required RFC 7616 `qop=auth` parameters (`username`..=`cnonce`).
    pub(crate) const REQUIRED_QOP_MASK: u16 = 0x00ff;

    /// Match a parameter name ASCII-case-insensitively.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("username") {
            Some(Self::Username)
        } else if name.eq_ignore_ascii_case("realm") {
            Some(Self::Realm)
        } else if name.eq_ignore_ascii_case("nonce") {
            Some(Self::Nonce)
        } else if name.eq_ignore_ascii_case("uri") {
            Some(Self::Uri)
        } else if name.eq_ignore_ascii_case("response") {
            Some(Self::Response)
        } else if name.eq_ignore_ascii_case("qop") {
            Some(Self::Qop)
        } else if name.eq_ignore_ascii_case("nc") {
            Some(Self::Nc)
        } else if name.eq_ignore_ascii_case("cnonce") {
            Some(Self::Cnonce)
        } else if name.eq_ignore_ascii_case("algorithm") {
            Some(Self::Algorithm)
        } else {
            None
        }
    }

    /// Single-bit presence mask for this parameter.
    pub(crate) const fn bit(self) -> u16 {
        1_u16 << (self as u8)
    }
}

/// Strip a leading ASCII-case-insensitive `Digest` authentication scheme and SP/HTAB
/// separator, returning the remaining parameter text.
pub(crate) fn strip_digest_scheme(header: &str) -> Option<&str> {
    let (scheme, rest) = header.trim_matches([' ', '\t']).split_once([' ', '\t'])?;
    scheme.eq_ignore_ascii_case("digest").then_some(rest)
}

/// Parse a non-zero 8-digit hexadecimal HTTP Digest nonce count (`nc`).
pub(crate) fn parse_digest_nc(nc: &str) -> Option<u32> {
    if nc.len() != 8 || !nc.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(nc, 16).ok().filter(|&n| n > 0)
}

fn take_digest_param(rest: &str) -> Result<Option<(&str, String, &str)>, ()> {
    let rest = rest.trim_start_matches([' ', '\t', ',']);
    if rest.is_empty() {
        return Ok(None);
    }
    let (key, after) = rest.split_once('=').ok_or(())?;
    let key = key.trim_matches([' ', '\t']);
    if !is_valid_token(key) {
        return Err(());
    }
    let after = after.trim_start_matches([' ', '\t']);
    let (value, remainder) = if let Some(quoted) = after.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = quoted.char_indices();
        loop {
            match chars.next().ok_or(())? {
                (_, '"') => break,
                (_, '\\') => value.push(chars.next().ok_or(())?.1),
                (_, c) => value.push(c),
            }
        }
        let tail = chars.as_str().trim_start_matches([' ', '\t']);
        let remainder = if tail.is_empty() {
            ""
        } else {
            tail.strip_prefix(',').ok_or(())?
        };
        (value, remainder)
    } else {
        let (value, remainder) = after.split_once(',').unwrap_or((after, ""));
        (value.trim_matches([' ', '\t']).to_owned(), remainder)
    };
    Ok(Some((key, value, remainder)))
}

/// Parse comma-separated HTTP Digest `key=value` parameters (quoted with `\` escapes or
/// unquoted), invoking `on_param` with each valid token key (preserving original case) and
/// decoded value.
pub(crate) fn parse_digest_params<E>(
    mut rest: &str, bad: E, mut on_param: impl FnMut(&str, String) -> Result<(), E>,
) -> Result<(), E> {
    loop {
        let (key, value, remainder) = match take_digest_param(rest) {
            Ok(Some(param)) => param,
            Ok(None) => return Ok(()),
            Err(()) => return Err(bad),
        };
        on_param(key, value)?;
        rest = remainder;
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{
        KnownDigestKey, ct_eq, hex_lower, hex_nibble, is_clean_header_value, is_tchar,
        is_valid_token, parse_digest_nc, parse_digest_params, strip_digest_scheme,
    };

    #[test]
    fn header_value_check_preserves_tab_and_rejects_c0_del_and_c1_controls() {
        for clean in ["", "abc def", "a\tb", "caf\té"] {
            assert!(is_clean_header_value(clean), "{clean:?}");
        }
        for dirty in ["\r", "\n", "\0", "\x7f", "\u{0085}", "café\u{0085}"] {
            assert!(!is_clean_header_value(dirty), "{dirty:?}");
        }
    }

    #[test]
    fn hex_nibble_decodes_all_bytes_case_insensitively() {
        for b in 0_u8..=u8::MAX {
            let expected = match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            assert_eq!(hex_nibble(b), expected, "byte 0x{b:02x}");
        }
    }

    #[test]
    fn known_digest_key_and_scheme_helpers_match_expected_contract() {
        let cases = [
            ("UserName", KnownDigestKey::Username, 0),
            ("REALM", KnownDigestKey::Realm, 1),
            ("nonce", KnownDigestKey::Nonce, 2),
            ("URI", KnownDigestKey::Uri, 3),
            ("Response", KnownDigestKey::Response, 4),
            ("QoP", KnownDigestKey::Qop, 5),
            ("NC", KnownDigestKey::Nc, 6),
            ("CNonce", KnownDigestKey::Cnonce, 7),
            ("Algorithm", KnownDigestKey::Algorithm, 8),
        ];
        let mut required = 0_u16;
        for (raw, expected, bit_idx) in cases {
            let parsed = KnownDigestKey::parse(raw).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.bit(), 1_u16 << bit_idx);
            if bit_idx < 8 {
                required |= parsed.bit();
            }
        }
        assert_eq!(required, KnownDigestKey::REQUIRED_QOP_MASK);
        assert_eq!(KnownDigestKey::parse("opaque"), None);

        assert_eq!(strip_digest_scheme("Digest a=1"), Some("a=1"));
        assert_eq!(strip_digest_scheme(" \tdIgEsT\ta=1 \t"), Some("a=1"));
        assert_eq!(strip_digest_scheme("Basic a=1"), None);
        assert_eq!(strip_digest_scheme("Digest"), None);
        assert_eq!(strip_digest_scheme("Digest\r\na=1"), None);
        assert_eq!(strip_digest_scheme(""), None);
    }

    #[test]
    fn hex_lower_and_parse_digest_nc_validate_inputs() {
        assert_eq!(hex_lower(&[]), "");
        assert_eq!(hex_lower(&[0x00, 0x0a, 0xff]), "000aff");
        assert_eq!(parse_digest_nc("00000001"), Some(1));
        assert_eq!(parse_digest_nc("0000000A"), Some(10));
        assert_eq!(parse_digest_nc("00000000"), None);
        assert_eq!(parse_digest_nc("1"), None);
        assert_eq!(parse_digest_nc("+0000001"), None);
        assert_eq!(parse_digest_nc("zzzzzzzz"), None);
    }

    #[test]
    fn ct_eq_semantics() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"abc", b""));
    }

    #[test]
    fn rfc9110_tchar_and_token_validation() {
        const EXTRA_TCHARS: &[u8] = b"!#$%&'*+-.^_`|~";
        for b in 0_u8..=u8::MAX {
            let expected = b.is_ascii_alphanumeric() || EXTRA_TCHARS.contains(&b);
            assert_eq!(is_tchar(b), expected, "byte 0x{b:02x}");
        }

        assert!(is_valid_token("Content-Length"));
        assert!(is_valid_token("OPTIONS"));
        assert!(is_valid_token("!#$%&'*+-.^_`|~09AZaz"));

        for invalid in [
            "",
            "bad name",
            "bad\tname",
            "bad:name",
            "bad/name",
            "bad=name",
            "bad,name",
            "bad\"name",
            "bad(name)",
            "bad\rname",
            "bad\x7fname",
            "café",
        ] {
            assert!(!is_valid_token(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn parse_digest_params_handles_quoting_trimming_errors_and_callbacks() {
        let collect = |input: &str| {
            let mut out = Vec::new();
            parse_digest_params(input, "bad", |k, v| {
                out.push((k.to_owned(), v));
                Ok(())
            })?;
            Ok::<_, &'static str>(out)
        };

        assert_eq!(collect(""), Ok(Vec::new()));
        assert_eq!(collect(" , \t , "), Ok(Vec::new()));

        let input = "UserName=\"a\\\"b\\\\c\" \t, QOP = auth , realm=\"r\" \t, nc = 00000001 ";
        assert_eq!(
            collect(input),
            Ok(vec![
                ("UserName".to_owned(), "a\"b\\c".to_owned()),
                ("QOP".to_owned(), "auth".to_owned()),
                ("realm".to_owned(), "r".to_owned()),
                ("nc".to_owned(), "00000001".to_owned()),
            ])
        );
        assert_eq!(
            collect("realm=\"r\" \t"),
            Ok(vec![("realm".to_owned(), "r".to_owned())])
        );

        for malformed in [
            "missing_eq",
            "=1",
            "bad key=1",
            "bad@key=1",
            "k=\"unclosed",
            "k=\"trailing\\",
            "k=\"v\"garbage",
            "k=\"v\" garbage",
            "k=\"v\"\n, next=1",
            "k\n=v",
            "k\r=v",
            "k\u{0085}=v",
        ] {
            assert_eq!(collect(malformed), Err("bad"), "{malformed}");
        }
        assert_eq!(
            collect("k=\nv, m=v\r, n=v\u{0085}, p=\n\"q\""),
            Ok(vec![
                ("k".to_owned(), "\nv".to_owned()),
                ("m".to_owned(), "v\r".to_owned()),
                ("n".to_owned(), "v\u{0085}".to_owned()),
                ("p".to_owned(), "\n\"q\"".to_owned()),
            ])
        );

        let err = parse_digest_params("a=1, b=2", "bad", |k, _| {
            if k == "b" {
                return Err("callback");
            }
            Ok(())
        });
        assert_eq!(err, Err("callback"));
    }

    proptest! {
        #[test]
        fn parse_digest_params_never_panics_on_arbitrary_strings(s in any::<String>()) {
            let mut sink = |_: &str, _: String| Ok(());
            let _ = parse_digest_params(&s, (), &mut sink);
            let _ = parse_digest_params(&format!("a=b,{s}"), (), &mut sink);
            let _ = is_clean_header_value(&s);
            let _ = KnownDigestKey::parse(&s);
            let _ = strip_digest_scheme(&s);
        }

        #[test]
        fn hex_nibble_matches_ascii_hexdigit_predicate(b in any::<u8>()) {
            prop_assert_eq!(hex_nibble(b).is_some(), b.is_ascii_hexdigit());
        }
    }
}
