//! Authentication for the ONVIF endpoint.
//!
//! Two mechanisms, both against one [`Credentials`] pair:
//!
//! - [`wsse`]: WS-Security `UsernameToken` with `PasswordDigest`
//! - [`digest`]: HTTP Digest (`qop=auth`, MD5) as the alternative
//!
//! Credentials are compared in constant time and never appear in `Debug` output.
//!
//! References:
//! - [WS-Security UsernameToken Profile 1.1](https://docs.oasis-open.org/wss/v1.1/wss-v1.1-spec-os-UsernameTokenProfile.pdf)
//! - [HTTP Digest, RFC 7616](https://www.rfc-editor.org/rfc/rfc7616)

pub mod digest;
pub mod wsse;

use thiserror::Error;

use crate::secret::Secret;

/// Why authentication failed. On the wire every variant becomes the same `NotAuthorized`
/// fault; the distinction is for in-process callers and tests.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AuthError {
    /// No credentials were presented.
    #[error("no credentials presented")]
    Missing,
    /// `PasswordText` or an unknown password type.
    #[error("unsupported password type")]
    UnsupportedPasswordType,
    /// The security header is structurally unusable.
    #[error("malformed credentials: {0}")]
    Malformed(&'static str),
    /// `Created` is outside the clock-skew window.
    #[error("timestamp outside the allowed window")]
    Stale,
    /// The nonce was seen before inside the window.
    #[error("nonce replayed")]
    Replay,
    /// The replay cache is full of unexpired nonces. Fails closed.
    #[error("replay cache full")]
    ReplayCacheFull,
    /// Username or password digest does not match.
    #[error("invalid credentials")]
    Invalid,
    /// The system random source failed.
    #[error("random source unavailable")]
    Entropy,
}

/// The single username and password the endpoint accepts.
#[derive(Debug, Clone)]
pub struct Credentials {
    username: Secret,
    password: Secret,
}

impl Credentials {
    /// Build credentials. Both parts must be non-empty; there is no default.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Malformed`] when either part is empty.
    pub fn new(
        username: impl Into<String>, password: impl Into<String>,
    ) -> Result<Self, AuthError> {
        let (username, password) = (username.into(), password.into());
        if username.is_empty() || password.is_empty() {
            return Err(AuthError::Malformed("empty credential"));
        }
        Ok(Self {
            username: Secret::new(username),
            password: Secret::new(password),
        })
    }

    /// The username.
    #[must_use]
    pub fn username(&self) -> &str {
        self.username.expose()
    }

    pub(crate) fn password(&self) -> &[u8] {
        self.password.expose().as_bytes()
    }

    pub(crate) fn into_parts(self) -> (Secret, Secret) {
        (self.username, self.password)
    }

    /// Constant-time username comparison.
    pub(crate) fn username_matches(&self, candidate: &str) -> bool {
        ct_eq(self.username.expose().as_bytes(), candidate.as_bytes())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_semantics() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"abc", b""));
    }

    #[test]
    fn debug_redacts_password() {
        let c = Credentials::new("alice-synthetic", "hunter2-synthetic").unwrap();
        assert_eq!(c.username(), "alice-synthetic");
        let shown = format!("{c:?}");
        assert!(!shown.contains("alice-synthetic"));
        assert!(!shown.contains("hunter2"));
        assert!(shown.contains("[REDACTED]"));
    }

    #[test]
    fn empty_credentials_rejected() {
        assert!(Credentials::new("", "x").is_err());
        assert!(Credentials::new("x", "").is_err());
    }
}
