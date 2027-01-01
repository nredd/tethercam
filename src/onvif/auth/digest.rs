//! HTTP Digest authentication (`qop=auth`, `algorithm=MD5`).
//!
//! Server nonces are stateless and self-authenticating: `{time}{counter}{mac}` where `mac` is
//! `SHA1(secret || time || counter)` under a per-process random secret. A nonce expires after
//! [`NONCE_LIFETIME_SECONDS`]. The nonce count (`nc`) must strictly increase per nonce, which
//! bounds replay of a captured `Authorization` header; the table is bounded and fails closed.
//!
//! `qop` is mandatory: the RFC 2069 legacy form with no `cnonce` is refused.
//!
//! References:
//! - [HTTP Digest, RFC 7616](https://www.rfc-editor.org/rfc/rfc7616)
//! - [HTTP Digest (MD5), RFC 2617](https://www.rfc-editor.org/rfc/rfc2617)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use md5::Md5;
use sha1::{Digest, Sha1};
use zeroize::{Zeroize, Zeroizing};

use super::{AuthError, Credentials, ct_eq};
use crate::onvif::time::Clock;
use crate::secret::{
    KnownDigestKey, Secret, hex_lower, is_valid_token, parse_digest_nc, parse_digest_params,
    strip_digest_scheme,
};

/// How long a server nonce stays valid.
pub const NONCE_LIFETIME_SECONDS: i64 = 300;
/// Maximum nonces tracked for `nc` ordering.
const MAX_TRACKED_NONCES: usize = 1024;
/// Maximum `Authorization` header length considered.
const MAX_HEADER_LEN: usize = 2048;
/// Maximum client nonce length considered.
const MAX_CNONCE_LEN: usize = 128;
/// Maximum byte length of `realm` or `nonce` accepted from a server `Digest` challenge.
const MAX_CHALLENGE_FIELD_BYTES: usize = 256;

/// Parsed `Authorization: Digest` parameters.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct DigestParams {
    /// `username`.
    pub username: String,
    /// `realm`.
    pub realm: String,
    /// `nonce`.
    pub nonce: String,
    /// `uri`.
    pub uri: String,
    /// `response`.
    pub response: String,
    /// `qop`.
    pub qop: String,
    /// `nc`.
    pub nc: String,
    /// `cnonce`.
    pub cnonce: String,
    /// `algorithm`, if sent.
    pub algorithm: Option<String>,
}

impl std::fmt::Debug for DigestParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestParams")
            .field("contents", &"<redacted>")
            .finish()
    }
}

/// Parse an `Authorization` header value. Total.
///
/// # Errors
///
/// Returns [`AuthError::Malformed`] for anything that is not a well-formed `Digest` header
/// with every required parameter.
pub fn parse_authorization(value: &str) -> Result<DigestParams, AuthError> {
    const BAD: AuthError = AuthError::Malformed("digest header");
    if value.len() > MAX_HEADER_LEN {
        return Err(BAD);
    }
    let rest = strip_digest_scheme(value).ok_or(BAD)?;
    let mut params = DigestParams::default();
    let mut seen = 0_u16;
    parse_digest_params(rest, BAD, |key, val| {
        let Some(known) = KnownDigestKey::parse(key) else {
            return Ok(());
        };
        let mask = known.bit();
        if seen & mask != 0 {
            return Err(BAD);
        }
        seen |= mask;
        match known {
            KnownDigestKey::Username => params.username = val,
            KnownDigestKey::Realm => params.realm = val,
            KnownDigestKey::Nonce => params.nonce = val,
            KnownDigestKey::Uri => params.uri = val,
            KnownDigestKey::Response => params.response = val,
            KnownDigestKey::Qop => params.qop = val,
            KnownDigestKey::Nc => params.nc = val,
            KnownDigestKey::Cnonce => params.cnonce = val,
            KnownDigestKey::Algorithm => params.algorithm = Some(val),
        }
        Ok(())
    })?;
    if (seen & KnownDigestKey::REQUIRED_QOP_MASK) == KnownDigestKey::REQUIRED_QOP_MASK {
        Ok(params)
    } else {
        Err(BAD)
    }
}

fn md5_hex_parts(parts: &[&[u8]]) -> String {
    let mut h = Md5::new();
    for part in parts {
        h.update(part);
    }
    hex_lower(&h.finalize())
}

fn is_safe_quoted_char(c: char) -> bool {
    c != '"' && c != '\\' && !c.is_control()
}

fn is_valid_realm(realm: &str) -> bool {
    !realm.is_empty() && realm.chars().all(is_safe_quoted_char)
}

fn sanitize_realm(realm: String) -> String {
    if realm.chars().all(is_safe_quoted_char) {
        realm
    } else {
        realm.chars().filter(|&c| is_safe_quoted_char(c)).collect()
    }
}

fn has_forbidden_quoted_chars(s: &str) -> bool {
    !s.chars().all(is_safe_quoted_char)
}

fn take_challenge_param(input: &str) -> Option<(&str, &str, Option<&str>)> {
    let s = input.trim_start_matches([' ', '\t']);
    let (raw_key, after_eq) = s.split_once('=')?;
    let key = raw_key.trim_end_matches([' ', '\t']);
    if !is_valid_token(key) {
        return None;
    }
    let val_start = after_eq.trim_start_matches([' ', '\t']);
    if let Some(after_quote) = val_start.strip_prefix('"') {
        let (val, after_close) = after_quote.split_once('"')?;
        if has_forbidden_quoted_chars(val) {
            return None;
        }
        let after_close = after_close.trim_start_matches([' ', '\t']);
        if after_close.is_empty() {
            return Some((key, val, None));
        }
        let next = after_close.strip_prefix(',')?;
        return Some((key, val, Some(next)));
    }
    let (raw_val, next) = match val_start.split_once(',') {
        Some((v, t)) => (v, Some(t)),
        None => (val_start, None),
    };
    let val = raw_val.trim_end_matches([' ', '\t']);
    if !is_valid_token(val) {
        return None;
    }
    Some((key, val, next))
}

fn for_each_challenge_param<'a>(
    challenge: &'a str, mut on_param: impl FnMut(&'a str, &'a str) -> Option<()>,
) -> Option<()> {
    let rest = strip_digest_scheme(challenge)?;
    let mut next = Some(rest);
    while let Some(remaining) = next {
        let (key, val, tail) = take_challenge_param(remaining)?;
        on_param(key, val)?;
        next = tail;
    }
    Some(())
}

fn parse_digest_challenge(challenge: &str) -> Option<(String, String)> {
    let mut realm: Option<&str> = None;
    let mut nonce: Option<&str> = None;
    let mut saw_qop = false;
    let mut saw_algorithm = false;
    for_each_challenge_param(challenge, |key, val| {
        match KnownDigestKey::parse(key) {
            Some(KnownDigestKey::Realm) => {
                if realm.is_some() || val.is_empty() || val.len() > MAX_CHALLENGE_FIELD_BYTES {
                    return None;
                }
                realm = Some(val);
            }
            Some(KnownDigestKey::Nonce) => {
                if nonce.is_some() || val.is_empty() || val.len() > MAX_CHALLENGE_FIELD_BYTES {
                    return None;
                }
                nonce = Some(val);
            }
            Some(KnownDigestKey::Qop) => {
                if saw_qop
                    || !val
                        .split(',')
                        .any(|opt| opt.trim_matches(' ').eq_ignore_ascii_case("auth"))
                {
                    return None;
                }
                saw_qop = true;
            }
            Some(KnownDigestKey::Algorithm) => {
                if saw_algorithm || !val.eq_ignore_ascii_case("md5") {
                    return None;
                }
                saw_algorithm = true;
            }
            _ => {}
        }
        Some(())
    })?;
    if !saw_qop {
        return None;
    }
    Some((realm?.to_owned(), nonce?.to_owned()))
}

struct NonceCache {
    nonce_counts: HashMap<String, u32>,
    min_valid_counter: u64,
}

fn parse_nonce_prefix(nonce: &str) -> (u64, u64) {
    let time = u64::from_str_radix(nonce.get(..16).unwrap_or_default(), 16).unwrap_or(0);
    let counter = u64::from_str_radix(nonce.get(16..32).unwrap_or_default(), 16).unwrap_or(0);
    (time, counter)
}

/// Issues Digest challenges and verifies responses.
pub struct DigestAuth {
    username: Secret,
    ha1: Zeroizing<String>,
    realm: String,
    clock: Arc<dyn Clock>,
    secret: Zeroizing<[u8; 32]>,
    counter: AtomicU64,
    /// Nonce replay table and eviction counter watermark.
    nonce_counts: Mutex<NonceCache>,
}

impl std::fmt::Debug for DigestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DigestAuth")
            .field("realm", &self.realm)
            .field("secret", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl DigestAuth {
    /// Create with a fresh random secret.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Malformed`] when `realm` is empty or contains `"`, `\`, or control
    /// characters, and [`AuthError::Entropy`] when the system random source fails.
    pub fn new(
        credentials: Credentials, realm: impl Into<String>, clock: Arc<dyn Clock>,
    ) -> Result<Self, AuthError> {
        Self::with_entropy(credentials, realm, clock, getrandom::fill)
    }

    fn from_validated_realm(
        credentials: Credentials, realm: String, clock: Arc<dyn Clock>, secret: Zeroizing<[u8; 32]>,
    ) -> Self {
        let (username, password) = credentials.into_parts();
        let ha1 = Zeroizing::new(md5_hex_parts(&[
            username.expose().as_bytes(),
            b":",
            realm.as_bytes(),
            b":",
            password.expose().as_bytes(),
        ]));
        drop(password);
        Self {
            username,
            ha1,
            realm,
            clock,
            secret,
            counter: AtomicU64::new(0),
            nonce_counts: Mutex::new(NonceCache {
                nonce_counts: HashMap::new(),
                min_valid_counter: 0,
            }),
        }
    }

    fn with_entropy(
        credentials: Credentials, realm: impl Into<String>, clock: Arc<dyn Clock>,
        fill: fn(&mut [u8]) -> Result<(), getrandom::Error>,
    ) -> Result<Self, AuthError> {
        let realm = realm.into();
        if !is_valid_realm(&realm) {
            return Err(AuthError::Malformed("realm"));
        }
        let mut secret = Zeroizing::new([0_u8; 32]);
        fill(secret.as_mut_slice()).map_err(|_| AuthError::Entropy)?;
        Ok(Self::from_validated_realm(
            credentials,
            realm,
            clock,
            secret,
        ))
    }

    /// Create with a fixed secret, for deterministic tests.
    ///
    /// Characters disallowed in a quoted HTTP Digest realm (`"`, `\`, and control characters)
    /// are stripped; clean realms are reused without reallocating.
    #[must_use]
    pub fn with_secret(
        credentials: Credentials, realm: impl Into<String>, clock: Arc<dyn Clock>,
        mut secret: [u8; 32],
    ) -> Self {
        let realm = sanitize_realm(realm.into());
        let wrapped = Zeroizing::new(secret);
        secret.zeroize();
        Self::from_validated_realm(credentials, realm, clock, wrapped)
    }

    fn mac(&self, time: u64, counter: u64) -> String {
        let mut h = Sha1::new();
        h.update(self.secret.as_slice());
        h.update(time.to_be_bytes());
        h.update(counter.to_be_bytes());
        hex_lower(&h.finalize())
    }

    fn mint_nonce(&self) -> String {
        let time = u64::try_from(self.clock.now_unix()).unwrap_or(0);
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{time:016x}{counter:016x}{}", self.mac(time, counter))
    }

    /// Verify `nonce` format and MAC without touching shared cache state.
    fn parse_verified_nonce(&self, nonce: &str) -> Option<(i64, u64)> {
        if nonce.len() != 72
            || !nonce
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        let (time, counter) = parse_nonce_prefix(nonce);
        let mac = nonce.get(32..).unwrap_or_default();
        if !ct_eq(mac.as_bytes(), self.mac(time, counter).as_bytes()) {
            return None;
        }
        Some((i64::try_from(time).unwrap_or(i64::MAX), counter))
    }

    /// A `WWW-Authenticate` header value with a fresh nonce.
    #[must_use]
    pub fn challenge(&self, stale: bool) -> String {
        format!(
            r#"Digest realm="{}", qop="auth", algorithm=MD5, nonce="{}"{}"#,
            self.realm,
            self.mint_nonce(),
            if stale { ", stale=true" } else { "" }
        )
    }

    /// Verify an `Authorization` header for a request with this `method` and request-target.
    ///
    /// # Errors
    ///
    /// [`AuthError::Stale`] means the credentials were correct for a nonce that is expired,
    /// unknown or forged: answer with `challenge(true)`. Every other
    /// variant is a plain failure.
    pub fn verify(&self, method: &str, target: &str, authorization: &str) -> Result<(), AuthError> {
        let p = parse_authorization(authorization)?;
        if !p.qop.eq_ignore_ascii_case("auth")
            || p.algorithm
                .as_deref()
                .is_some_and(|a| !a.eq_ignore_ascii_case("md5"))
        {
            return Err(AuthError::UnsupportedPasswordType);
        }
        if p.cnonce.is_empty() || p.cnonce.len() > MAX_CNONCE_LEN {
            return Err(AuthError::Malformed("cnonce"));
        }
        let nc = parse_digest_nc(&p.nc).ok_or(AuthError::Malformed("nc"))?;

        let ha2 = md5_hex_parts(&[method.as_bytes(), b":", p.uri.as_bytes()]);
        let expected = md5_hex_parts(&[
            self.ha1.as_bytes(),
            b":",
            p.nonce.as_bytes(),
            b":",
            p.nc.as_bytes(),
            b":",
            p.cnonce.as_bytes(),
            b":auth:",
            ha2.as_bytes(),
        ]);
        let ok = ct_eq(
            expected.as_bytes(),
            p.response.to_ascii_lowercase().as_bytes(),
        ) & ct_eq(self.username.expose().as_bytes(), p.username.as_bytes())
            & ct_eq(p.realm.as_bytes(), self.realm.as_bytes())
            & ct_eq(p.uri.as_bytes(), target.as_bytes());
        if !ok {
            return Err(AuthError::Invalid);
        }
        // Credentials are right but the nonce is expired, forged or from before a restart:
        // RFC 7616 `stale=true`, so the client retries with a fresh nonce.
        let (nonce_time, nonce_counter) = self
            .parse_verified_nonce(&p.nonce)
            .ok_or(AuthError::Stale)?;

        let mut cache = self
            .nonce_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now_unix();
        if nonce_counter < cache.min_valid_counter
            || !(0..=NONCE_LIFETIME_SECONDS).contains(&now.saturating_sub(nonce_time))
        {
            return Err(AuthError::Stale);
        }
        if cache.nonce_counts.len() >= MAX_TRACKED_NONCES
            && !cache.nonce_counts.contains_key(&p.nonce)
        {
            let mut min_valid = cache.min_valid_counter;
            cache.nonce_counts.retain(|n, _| {
                let (t, c) = parse_nonce_prefix(n);
                let age = now.saturating_sub(i64::try_from(t).unwrap_or(i64::MAX));
                let keep = (0..=NONCE_LIFETIME_SECONDS).contains(&age);
                if !keep {
                    min_valid = min_valid.max(c.saturating_add(1));
                }
                keep
            });
            if min_valid > cache.min_valid_counter {
                cache.min_valid_counter = min_valid;
                cache
                    .nonce_counts
                    .retain(|n, _| parse_nonce_prefix(n).1 >= min_valid);
            }
            if nonce_counter < cache.min_valid_counter {
                return Err(AuthError::Stale);
            }
            if cache.nonce_counts.len() >= MAX_TRACKED_NONCES {
                return Err(AuthError::ReplayCacheFull);
            }
        }
        match cache.nonce_counts.get(&p.nonce) {
            Some(&last) if nc <= last => return Err(AuthError::Replay),
            _ => {
                cache.nonce_counts.insert(p.nonce, nc);
            }
        }
        Ok(())
    }

    /// Whether `challenge` is a well-formed RFC 7616 `Digest` challenge with `stale=true`.
    ///
    /// Strictly parses `challenge` on RFC 9110/7616 token boundaries and rejects malformed or
    /// duplicate `stale` parameters so `realm="stale=true"` and invalid challenges return
    /// `false`.
    #[must_use]
    pub(crate) fn is_stale_challenge(challenge: &str) -> bool {
        let mut stale: Option<bool> = None;
        for_each_challenge_param(challenge, |key, val| {
            if key.eq_ignore_ascii_case("stale") {
                if stale.is_some() {
                    return None;
                }
                stale = Some(val.eq_ignore_ascii_case("true"));
            }
            Some(())
        })
        .is_some()
            && stale == Some(true)
    }

    /// Build the `Authorization` header value for an RFC 7616 `Digest` challenge (`qop=auth`,
    /// `algorithm=MD5`). Used by `cli::status`, tests, benches, and examples.
    ///
    /// Strictly parses `challenge` on RFC 9110/7616 token boundaries and returns `None` for
    /// non-`Digest` schemes, malformed or duplicate parameters, unsupported `qop`/`algorithm`,
    /// missing/oversized `realm`/`nonce`, `nc == 0`, or `"`, `\`, or control characters in
    /// `username`, `target`, or `cnonce`.
    #[must_use]
    pub fn client_response(
        username: &str, password: &str, method: &str, target: &str, challenge: &str, nc: u32,
        cnonce: &str,
    ) -> Option<String> {
        if nc == 0
            || [username, target, cnonce]
                .into_iter()
                .any(has_forbidden_quoted_chars)
        {
            return None;
        }
        let (realm, nonce) = parse_digest_challenge(challenge)?;
        let nc_hex = format!("{nc:08x}");
        let ha1 = Zeroizing::new(md5_hex_parts(&[
            username.as_bytes(),
            b":",
            realm.as_bytes(),
            b":",
            password.as_bytes(),
        ]));
        let ha2 = md5_hex_parts(&[method.as_bytes(), b":", target.as_bytes()]);
        let response = md5_hex_parts(&[
            ha1.as_bytes(),
            b":",
            nonce.as_bytes(),
            b":",
            nc_hex.as_bytes(),
            b":",
            cnonce.as_bytes(),
            b":auth:",
            ha2.as_bytes(),
        ]);
        Some(format!(
            r#"Digest username="{username}", realm="{realm}", nonce="{nonce}", uri="{target}", qop=auth, nc={nc_hex}, cnonce="{cnonce}", response="{response}", algorithm=MD5"#
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parsed_digest_debug_redacts_response() {
        let value = "Digest username=alice, realm=test, nonce=abc, uri=/, response=synthetic-secret, qop=auth, nc=00000001, cnonce=abc";
        let params = super::parse_authorization(value).unwrap();
        assert!(!format!("{params:?}").contains("synthetic-secret"));
    }
    use super::*;
    use crate::onvif::time::ManualClock;
    use proptest::prelude::*;

    const URI: &str = "/onvif/snapshot/main";

    fn auth() -> (DigestAuth, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_750_000_000));
        let a = DigestAuth::with_secret(
            Credentials::new("operator", "synthetic-pass").unwrap(),
            "tethercam",
            clock.clone(),
            [7; 32],
        );
        (a, clock)
    }

    fn respond(pass: &str, nc: u32, challenge: &str) -> String {
        DigestAuth::client_response("operator", pass, "GET", URI, challenge, nc, "cn0nce").unwrap()
    }

    fn fail_fill(_: &mut [u8]) -> Result<(), getrandom::Error> {
        Err(getrandom::Error::UNSUPPORTED)
    }

    #[test]
    fn realm_validation_and_sanitization() {
        let creds = || Credentials::new("operator", "synthetic-pass").unwrap();
        let clock = Arc::new(ManualClock::new(1_750_000_000));
        for bad_realm in [
            "",
            "a\"b",
            "a\\b",
            "a\r\nb",
            "a\x00b",
            "a\x7fb",
            "a\u{0085}b",
        ] {
            assert_eq!(
                DigestAuth::with_entropy(creds(), bad_realm, clock.clone(), fail_fill).unwrap_err(),
                AuthError::Malformed("realm"),
                "{bad_realm:?}"
            );
            assert_eq!(
                DigestAuth::new(creds(), bad_realm, clock.clone()).unwrap_err(),
                AuthError::Malformed("realm"),
                "{bad_realm:?}"
            );
        }
        let clean = DigestAuth::with_secret(creds(), "clean-realm", clock.clone(), [2; 32]);
        assert!(clean.challenge(false).contains("realm=\"clean-realm\""));
        let sanitized =
            DigestAuth::with_secret(creds(), "cam\"era\\test\r\n\u{0085}", clock, [3; 32]);
        let sanitized_challenge = sanitized.challenge(false);
        assert!(
            sanitized_challenge.contains("realm=\"cameratest\""),
            "{sanitized_challenge}"
        );
        let sanitized_auth = DigestAuth::client_response(
            "operator",
            "synthetic-pass",
            "GET",
            URI,
            &sanitized_challenge,
            1,
            "cn0nce",
        )
        .unwrap();
        assert_eq!(sanitized.verify("GET", URI, &sanitized_auth), Ok(()));
    }

    #[test]
    fn deterministic_error_and_cache_paths() {
        let creds = || Credentials::new("operator", "synthetic-pass").unwrap();
        let clock = Arc::new(ManualClock::new(1_750_000_000));
        assert_eq!(
            DigestAuth::with_entropy(creds(), "tethercam", clock.clone(), fail_fill)
                .unwrap_err()
                .to_string(),
            AuthError::Entropy.to_string()
        );
        assert!(DigestAuth::with_entropy(creds(), "tethercam", clock, |_| Ok(())).is_ok());
        let (a, clock) = auth();
        let header = respond("synthetic-pass", 1, &a.challenge(false));
        assert_eq!(
            a.verify(
                "GET",
                URI,
                &header.replace("algorithm=MD5", "algorithm=SHA-256")
            ),
            Err(AuthError::UnsupportedPasswordType)
        );
        let bad_qop = header.replace("qop=auth", "qop=auth-int");
        assert_eq!(
            a.verify("GET", URI, &bad_qop),
            Err(AuthError::UnsupportedPasswordType)
        );
        let ch = a.challenge(false);
        let upper_qop = respond("synthetic-pass", 1, &ch);
        let upper_qop = upper_qop.replace("qop=auth", "qop=AUTH");
        assert_eq!(a.verify("GET", URI, &upper_qop), Ok(()));
        let long_cnonce = format!("cnonce=\"{}\"", "c".repeat(MAX_CNONCE_LEN + 1));
        for bad_cnonce in ["cnonce=\"\"", long_cnonce.as_str()] {
            let candidate = header.replace("cnonce=\"cn0nce\"", bad_cnonce);
            assert_eq!(
                a.verify("GET", URI, &candidate),
                Err(AuthError::Malformed("cnonce")),
                "{bad_cnonce}"
            );
        }
        for bad_nc in ["nc=1", "nc=00000000", "nc=+0000001", "nc=zzzzzzzz"] {
            assert_eq!(
                a.verify("GET", URI, &header.replace("nc=00000001", bad_nc)),
                Err(AuthError::Malformed("nc")),
                "{bad_nc}"
            );
        }
        assert!(a.parse_verified_nonce("bad").is_none());
        for input in [
            format!("Digest {}", "a".repeat(MAX_HEADER_LEN)),
            "Digest key".into(),
            "Digest key=\"unterminated".into(),
            "Digest key=\"\\".into(),
        ] {
            assert!(parse_authorization(&input).is_err());
        }
        assert!(parse_authorization(&(header.clone() + ", ignored=value")).is_ok());
        assert!(DigestAuth::client_response("u", "p", "GET", "/", "missing", 1, "c").is_none());
        assert!(DigestAuth::client_response("u", "p", "GET", "/", "realm=\"x\"", 1, "c").is_none());
        let first = a.mint_nonce();
        {
            let mut cache = a.nonce_counts.lock().unwrap();
            for _ in 0..MAX_TRACKED_NONCES {
                cache.nonce_counts.insert(a.mint_nonce(), 1);
            }
        }
        let challenge = format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{first}\"");
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &challenge)),
            Err(AuthError::ReplayCacheFull)
        );
        clock.advance(NONCE_LIFETIME_SECONDS + 1);
        let fresh = a.challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &fresh)),
            Ok(())
        );
    }

    #[test]
    fn parse_verified_nonce_rejects_non_canonical_hex_variants_as_stale() {
        let (a, _) = auth();
        let canonical = a.mint_nonce();
        assert_eq!(canonical.len(), 72);

        let upper_all = canonical.to_ascii_uppercase();
        let upper_prefix = format!(
            "{}{}",
            canonical[..32].to_ascii_uppercase(),
            &canonical[32..]
        );
        let plus_time = format!("+{}", &canonical[1..]);
        let plus_counter = format!("{}+{}", &canonical[..16], &canonical[17..]);
        let too_short = canonical[..71].to_owned();
        let too_long = format!("{canonical}0");

        for variant in [
            upper_all,
            upper_prefix,
            plus_time,
            plus_counter,
            too_short,
            too_long,
        ] {
            let challenge =
                format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{variant}\"");
            assert_eq!(
                a.verify("GET", URI, &respond("synthetic-pass", 1, &challenge)),
                Err(AuthError::Stale),
                "{variant}"
            );
        }
        assert_eq!(a.nonce_counts.lock().unwrap().nonce_counts.len(), 0);

        let valid_challenge =
            format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{canonical}\"");
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &valid_challenge)),
            Ok(())
        );
        assert_eq!(a.nonce_counts.lock().unwrap().nonce_counts.len(), 1);
    }

    #[test]
    fn backward_clock_step_evicts_future_nonces_from_full_cache_and_blocks_replay() {
        let (a, clock) = auth();
        let mut evicted_samples = Vec::new();
        {
            let mut cache = a.nonce_counts.lock().unwrap();
            for i in 0..MAX_TRACKED_NONCES {
                let nonce = a.mint_nonce();
                if i == 0 || i + 1 == MAX_TRACKED_NONCES {
                    evicted_samples.push(nonce.clone());
                }
                cache.nonce_counts.insert(nonce, 1);
            }
        }
        clock.set(1_750_000_000 - 60);
        let fresh = a.challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &fresh)),
            Ok(())
        );
        assert_eq!(a.nonce_counts.lock().unwrap().nonce_counts.len(), 1);

        // Once wall time catches back up to the original timestamp, evicted future nonces
        // cannot be replayed with `nc = 1` and must be rejected as `Stale`.
        clock.set(1_750_000_000);
        for old_nonce in evicted_samples {
            let old_challenge =
                format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{old_nonce}\"");
            assert_eq!(
                a.verify("GET", URI, &respond("synthetic-pass", 1, &old_challenge)),
                Err(AuthError::Stale)
            );
        }
        let restored = a.challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &restored)),
            Ok(())
        );
    }

    #[test]
    fn expired_eviction_then_backward_clock_step_blocks_replay() {
        let (a, clock) = auth();
        clock.set(1000);
        let mut evicted_samples = Vec::new();
        {
            let mut cache = a.nonce_counts.lock().unwrap();
            for i in 0..MAX_TRACKED_NONCES {
                let nonce = a.mint_nonce();
                if i == 0 || i + 1 == MAX_TRACKED_NONCES {
                    evicted_samples.push(nonce.clone());
                }
                cache.nonce_counts.insert(nonce, 1);
            }
        }
        // Evict all entries as expired at T=1400, advancing the counter watermark.
        clock.set(1400);
        let fresh_after_expiry = a.challenge(false);
        assert_eq!(
            a.verify(
                "GET",
                URI,
                &respond("synthetic-pass", 1, &fresh_after_expiry)
            ),
            Ok(())
        );
        assert_eq!(a.nonce_counts.lock().unwrap().nonce_counts.len(), 1);

        // Step clock back to T=1100 (within the original lifetime of T=1000 nonces).
        // Evicted nonces must still be rejected as `Stale`, never replayed.
        clock.set(1100);
        for old_nonce in evicted_samples {
            let old_challenge =
                format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{old_nonce}\"");
            assert_eq!(
                a.verify("GET", URI, &respond("synthetic-pass", 1, &old_challenge)),
                Err(AuthError::Stale)
            );
        }
        let fresh_after_step_back = a.challenge(false);
        assert_eq!(
            a.verify(
                "GET",
                URI,
                &respond("synthetic-pass", 1, &fresh_after_step_back)
            ),
            Ok(())
        );
    }

    #[test]
    fn watermark_eviction_purges_invalidated_entries_and_rejects_trigger_nonce() {
        let (a, clock) = auth();
        clock.set(1000);
        let unused_nonce = a.mint_nonce();
        {
            let mut cache = a.nonce_counts.lock().unwrap();
            for _ in 1..MAX_TRACKED_NONCES {
                cache.nonce_counts.insert(a.mint_nonce(), 1);
            }
        }
        // Step back to T=800 and fill the 1024th slot with counter=1024.
        clock.set(800);
        let step_back_challenge = a.challenge(false);
        assert_eq!(
            a.verify(
                "GET",
                URI,
                &respond("synthetic-pass", 1, &step_back_challenge)
            ),
            Ok(())
        );
        assert_eq!(
            a.nonce_counts.lock().unwrap().nonce_counts.len(),
            MAX_TRACKED_NONCES
        );

        // At T=1101, counter=1024 is expired (age 301) while counters 1..1023 have age 101.
        // Presenting unused counter=0 evicts counter=1024, raises min_valid_counter=1025,
        // purges invalidated counters 1..1023, and rejects counter=0 itself as `Stale`.
        clock.set(1101);
        let trigger_challenge =
            format!("Digest realm=\"tethercam\", qop=\"auth\", nonce=\"{unused_nonce}\"");
        assert_eq!(
            a.verify(
                "GET",
                URI,
                &respond("synthetic-pass", 1, &trigger_challenge)
            ),
            Err(AuthError::Stale)
        );
        assert_eq!(a.nonce_counts.lock().unwrap().nonce_counts.len(), 0);

        // Fresh T=1101 nonces succeed (no ReplayCacheFull lockout).
        for _ in 0..2 {
            let fresh = a.challenge(false);
            assert_eq!(
                a.verify("GET", URI, &respond("synthetic-pass", 1, &fresh)),
                Ok(())
            );
        }

        // Also exercise the `>= min_valid` true branch: an older nonce expires while newer
        // live entries survive the watermark purge.
        let (b, b_clock) = auth();
        b_clock.set(1000);
        {
            let mut cache = b.nonce_counts.lock().unwrap();
            cache.nonce_counts.insert(b.mint_nonce(), 1);
            b_clock.set(1200);
            for _ in 1..MAX_TRACKED_NONCES {
                cache.nonce_counts.insert(b.mint_nonce(), 1);
            }
        }
        b_clock.set(1301);
        let survivor_trigger = b.challenge(false);
        assert_eq!(
            b.verify("GET", URI, &respond("synthetic-pass", 1, &survivor_trigger)),
            Ok(())
        );
        assert_eq!(
            b.nonce_counts.lock().unwrap().nonce_counts.len(),
            MAX_TRACKED_NONCES
        );
    }

    #[test]
    fn rfc2617_vector() {
        // RFC 2617 section 3.5 example, MD5, qop=auth.
        let ha1 = md5_hex_parts(&[b"Mufasa:testrealm@host.com:Circle Of Life"]);
        let ha2 = md5_hex_parts(&[b"GET:/dir/index.html"]);
        let r = md5_hex_parts(&[
            ha1.as_bytes(),
            b":dcd98b7102dd2f0e8b11d0f600bfb0c093:00000001:0a4f113b:auth:",
            ha2.as_bytes(),
        ]);
        assert_eq!(r, "6629fae49393a05397450978507c4ef1");
    }

    #[test]
    fn accepts_valid_then_rejects_replay_and_old_nc() {
        let (a, _) = auth();
        let ch = a.challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &ch)),
            Ok(())
        );
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 2, &ch)),
            Ok(())
        );
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 2, &ch)),
            Err(AuthError::Replay)
        );
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &ch)),
            Err(AuthError::Replay)
        );
    }

    #[test]
    fn rejects_wrong_password_method_and_uri() {
        let (a, _) = auth();
        let ch = a.challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("wrong", 1, &ch)),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            a.verify("POST", URI, &respond("synthetic-pass", 1, &ch)),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            a.verify("GET", "/other", &respond("synthetic-pass", 1, &ch)),
            Err(AuthError::Invalid)
        );
    }

    #[test]
    fn forged_unknown_and_expired_nonces_are_stale_only_with_valid_credentials() {
        let (a, clock) = auth();
        let ch = a.challenge(false);
        let forged = ch.replace("nonce=\"0", "nonce=\"1");
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &forged)),
            Err(AuthError::Stale)
        );
        // Wrong password is a plain failure even on a bad nonce: no stale oracle.
        assert_eq!(
            a.verify("GET", URI, &respond("wrong", 1, &forged)),
            Err(AuthError::Invalid)
        );
        // A nonce minted by a previous process (different secret) is unknown here.
        let old = DigestAuth::with_secret(
            Credentials::new("operator", "synthetic-pass").unwrap(),
            "tethercam",
            Arc::new(ManualClock::new(1_750_000_000)),
            [1; 32],
        )
        .challenge(false);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &old)),
            Err(AuthError::Stale)
        );
        clock.advance(NONCE_LIFETIME_SECONDS + 1);
        assert_eq!(
            a.verify("GET", URI, &respond("synthetic-pass", 1, &ch)),
            Err(AuthError::Stale)
        );
        assert!(a.challenge(true).contains("stale=true"));
    }

    #[test]
    fn debug_hides_secret_and_credentials() {
        let (a, _) = auth();
        let nonce = a.mint_nonce();
        a.nonce_counts
            .lock()
            .unwrap()
            .nonce_counts
            .insert(nonce.clone(), 1);
        let ha1 = md5_hex_parts(&[b"operator:tethercam:synthetic-pass"]);
        let shown = format!("{a:?}");
        assert!(shown.contains("redacted"));
        assert!(!shown.contains("operator"));
        assert!(!shown.contains("synthetic-pass"));
        assert!(!shown.contains(&ha1));
        assert!(!shown.contains(&nonce));
        assert!(!shown.contains("[7, 7"));
    }

    #[test]
    fn nonces_are_unique_and_secret_dependent() {
        let (a, _) = auth();
        assert_ne!(a.challenge(false), a.challenge(false));
        let clock = Arc::new(ManualClock::new(1_750_000_000));
        let b = DigestAuth::with_secret(
            Credentials::new("operator", "x").unwrap(),
            "tethercam",
            clock,
            [8; 32],
        );
        assert_ne!(a.mint_nonce().get(32..), b.mint_nonce().get(32..));
    }

    #[test]
    fn parser_handles_quoting_and_rejects_duplicates() {
        let h = r#"Digest username="o\"p", realm="r", nonce="n", uri="/", response="x", qop=auth, nc=00000001, cnonce="c""#;
        let p = parse_authorization(h).unwrap();
        assert_eq!(p.username, "o\"p");
        assert_eq!(p.qop, "auth");
        assert!(parse_authorization(&format!("{h}, algorithm=MD5")).is_ok());
        let dup_alg = format!("{h}, algorithm=MD5, algorithm=MD5");
        assert!(parse_authorization(&dup_alg).is_err());
        assert!(parse_authorization(&format!("{h}, realm=\"again\"")).is_err());
        assert!(parse_authorization(&format!("{h}, REALM=\"again\"")).is_err());
        assert!(parse_authorization("Basic abc").is_err());
        assert!(parse_authorization("Digest username=\"x\"").is_err());

        let tab_mixed = "Digest\tUserName=\"o\\\"p\", REALM=\"r\", Nonce=\"n\", URI=\"/\", Response=\"x\", QoP=auth, NC=00000001, CNonce=\"c\", Algorithm=MD5";
        let parsed_mixed = parse_authorization(tab_mixed).unwrap();
        assert_eq!(parsed_mixed.username, "o\"p");
        assert_eq!(parsed_mixed.realm, "r");
        assert_eq!(parsed_mixed.algorithm.as_deref(), Some("MD5"));

        // Optional SP/HTAB before the comma following a quoted value is permitted.
        let spaced = h.replace(r#"username="o\"p","#, "username=\"o\\\"p\" \t,");
        assert_eq!(parse_authorization(&spaced).unwrap().username, "o\"p");

        // Invalid parameter keys and trailing garbage after a closing quote are rejected.
        for bad in [
            format!("{h}, bad key=1"),
            format!("{h}, =1"),
            format!("{h}, user@name=1"),
            h.replace(r#"username="o\"p""#, r#"username="o\"p"garbage"#),
            h.replace(r#"username="o\"p""#, r#"username="o\"p" garbage"#),
            h.replace(r#"username="o\"p", "#, r#"username="o\"p""#),
            h.replace(r#"username="o\"p","#, "username=\"o\\\"p\"\r\n,"),
        ] {
            assert!(parse_authorization(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn client_response_rejects_zero_nc_and_forbidden_field_bytes() {
        let challenge = r#"Digest realm="tethercam", qop="auth", nonce="real""#;
        assert_eq!(
            DigestAuth::client_response("operator", "p", "GET", URI, challenge, 0, "cn0nce"),
            None
        );
        for bad in [
            "a\"b",
            "a\\b",
            "a\x00b",
            "a\nb",
            "a\rb",
            "a\x7fb",
            "a\u{0085}b",
        ] {
            assert_eq!(
                DigestAuth::client_response(bad, "p", "GET", URI, challenge, 1, "cn0nce"),
                None,
                "username={bad:?}"
            );
            assert_eq!(
                DigestAuth::client_response("operator", "p", "GET", bad, challenge, 1, "cn0nce"),
                None,
                "target={bad:?}"
            );
            assert_eq!(
                DigestAuth::client_response("operator", "p", "GET", URI, challenge, 1, bad),
                None,
                "cnonce={bad:?}"
            );
        }
    }

    #[test]
    fn client_response_parses_structured_digest_challenges_and_rejects_malformed() {
        let pad = "a".repeat(300);
        let with_opaque = format!(
            r#"Digest opaque="nonce=", pad="{pad}", realm="tethercam", qop="auth", nonce="real""#
        );
        let auth_opaque =
            DigestAuth::client_response("operator", "p", "GET", URI, &with_opaque, 1, "c").unwrap();
        let parsed = parse_authorization(&auth_opaque).unwrap();
        assert_eq!(parsed.realm, "tethercam");
        assert_eq!(parsed.nonce, "real");

        let comma_in_realm = r#"Digest realm="foo, nonce=", qop="auth", nonce="real""#;
        let auth_comma =
            DigestAuth::client_response("operator", "p", "GET", URI, comma_in_realm, 1, "c")
                .unwrap();
        let parsed_comma = parse_authorization(&auth_comma).unwrap();
        assert_eq!(parsed_comma.realm, "foo, nonce=");
        assert_eq!(parsed_comma.nonce, "real");

        let mixed = r#"Digest REALM = "tethercam", QOP = auth, NONCE = "real", ALGORITHM = md5"#;
        let auth_mixed =
            DigestAuth::client_response("operator", "p", "GET", URI, mixed, 1, "c").unwrap();
        let parsed_mixed = parse_authorization(&auth_mixed).unwrap();
        assert_eq!(parsed_mixed.realm, "tethercam");
        assert_eq!(parsed_mixed.nonce, "real");

        let multi_qop = r#"Digest realm="tethercam", qop="auth-int, auth", nonce="real""#;
        assert!(
            DigestAuth::client_response("operator", "p", "GET", URI, multi_qop, 1, "c").is_some()
        );

        let overlong = "r".repeat(257);
        let long_realm = format!("Digest realm=\"{overlong}\", qop=\"auth\", nonce=\"n\"");
        let long_nonce = format!("Digest realm=\"r\", qop=\"auth\", nonce=\"{overlong}\"");
        for bad in [
            "Digest",
            r#"Basic realm="evil", qop="auth", nonce="0123""#,
            "Digest badparam",
            r#"Digest bad key="v", realm="r", qop="auth", nonce="n""#,
            r#"Digest ="v", realm="r", qop="auth", nonce="n""#,
            r#"Digest realm="unterminated"#,
            "Digest realm=\"r\", qop=\"auth\", nonce=\"0123\nX-Injected: 1\"",
            "Digest realm=\"r\", qop=\"auth\", nonce=\"01\x7f\"",
            "Digest realm=\"r\", qop=\"auth\", nonce=\"01\u{0085}2\"",
            r#"Digest realm="r", qop="auth", nonce="0123\\x""#,
            r#"Digest realm="r" trailing, qop="auth", nonce="n""#,
            r#"Digest realm="r", qop="auth", nonce="n","#,
            r#"Digest realm="r", qop="auth", nonce=bad token"#,
            r#"Digest realm="", qop="auth", nonce="n""#,
            r#"Digest realm="r", qop="auth", nonce="""#,
            &long_realm,
            &long_nonce,
            r#"Digest realm="a", realm="b", qop="auth", nonce="n""#,
            r#"Digest realm="a", qop="auth", nonce="1", nonce="2""#,
            r#"Digest realm="a", qop="auth", qop="auth", nonce="1""#,
            r#"Digest realm="a", nonce="1""#,
            r#"Digest realm="a", qop="auth-int", nonce="1""#,
            "Digest realm=\"a\", qop=\"\u{00a0}auth\", nonce=\"1\"",
            // HTAB inside quoted `qop` is rejected by `is_safe_quoted_char` in
            // `take_challenge_param` before `parse_digest_challenge` runs.
            "Digest realm=\"tethercam\", qop=\"auth-int,\tauth\t\", nonce=\"real\"",
            r#"Digest realm="a", qop="auth", nonce="1", algorithm=MD5, algorithm=MD5"#,
            r#"Digest realm="a", qop="auth", nonce="1", algorithm=SHA-256"#,
            r#"Digest qop="auth", nonce="1""#,
            r#"Digest realm="a", qop="auth""#,
        ] {
            assert_eq!(
                DigestAuth::client_response("operator", "p", "GET", URI, bad, 1, "c"),
                None,
                "{bad}"
            );
        }
    }

    #[test]
    fn is_stale_challenge_checks_token_boundaries_and_rejects_malformed() {
        for stale in [
            r#"Digest realm="tethercam", qop="auth", algorithm=MD5, nonce="abc", stale=true"#,
            r#"Digest realm="tethercam", nonce="abc", STALE="TRUE""#,
            " \tDigest stale=True, realm=\"tethercam\"",
        ] {
            assert!(DigestAuth::is_stale_challenge(stale), "{stale}");
        }

        for not_stale in [
            r#"Digest realm="tethercam", qop="auth", nonce="abc", stale=false"#,
            r#"Digest realm="tethercam", qop="auth", nonce="abc", stale="FALSE""#,
            r#"Digest realm="tethercam", qop="auth", nonce="abc""#,
            r#"Digest realm="stale=true", qop="auth", nonce="abc""#,
            r#"Digest realm="tethercam", stale=true, stale=true"#,
            r#"Digest realm="tethercam", stale=false, stale=true"#,
            r#"Basic realm="tethercam", stale=true"#,
            "Digest",
            "Digest stale=true, badparam",
            "Digest stale=true,",
            r#"Digest realm="unterminated, stale=true"#,
        ] {
            assert!(!DigestAuth::is_stale_challenge(not_stale), "{not_stale}");
        }
    }

    proptest! {
        #[test]
        fn parse_never_panics(s in any::<String>()) {
            let _ = parse_authorization(&s);
            let _ = parse_authorization(&format!("Digest {s}"));
        }

        #[test]
        fn client_response_never_panics(challenge in any::<String>()) {
            let _ = DigestAuth::client_response("operator", "p", "GET", "/", &challenge, 1, "c");
            let _ = DigestAuth::is_stale_challenge(&challenge);
            let prefixed = format!("Digest {challenge}");
            let _ = DigestAuth::client_response("operator", "p", "GET", "/", &prefixed, 1, "c");
            let _ = DigestAuth::is_stale_challenge(&prefixed);
        }

        #[test]
        fn verify_never_panics(s in ".*", t in ".*") {
            let (a, _) = auth();
            let _ = a.verify("GET", &t, &s);
        }

        #[test]
        fn verify_never_panics_on_shaped_headers(
            nonce in "[0-9a-f]{0,80}", nc in "[0-9a-f]{0,10}", resp in "[0-9a-f]{0,40}",
        ) {
            let (a, _) = auth();
            let h = format!(
                r#"Digest username="operator", realm="tethercam", nonce="{nonce}", uri="/", response="{resp}", qop=auth, nc={nc}, cnonce="c""#
            );
            let _ = a.verify("GET", "/", &h);
        }
    }
}
