//! Private shared security primitives: redacting [`Secret`] wrapper, constant-time byte
//! comparison ([`ct_eq`]), unprintable-character filter, and RFC 9110 token validator shared
//! across layers without introducing upward dependencies on `config`.
//!
//! References:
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
pub(crate) const fn is_tchar(b: u8) -> bool {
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

#[cfg(test)]
mod tests {
    use super::{ct_eq, is_tchar, is_valid_token};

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
}
