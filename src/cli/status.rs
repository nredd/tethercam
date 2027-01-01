//! Bounded HTTP/1.1 Digest client for `tethercam status`.
//!
//! Queries the running service's authenticated `/tethercam/status` endpoint over
//! `std::net::TcpStream` using [`DigestAuth`](crate::onvif::auth::digest::DigestAuth), with a
//! single monotonic exchange deadline across reads and writes, header and body size caps,
//! pre-sized `Zeroizing` request/authorization buffers, strict RFC 9110/7616 challenge parsing,
//! and bounded-depth RFC 8259 JSON object validation.
//!
//! References:
//! - [HTTP Semantics, RFC 9110](https://www.rfc-editor.org/rfc/rfc9110)
//! - [HTTP/1.1, RFC 9112](https://www.rfc-editor.org/rfc/rfc9112)
//! - [HTTP Digest Access Authentication, RFC 7616](https://www.rfc-editor.org/rfc/rfc7616)
//! - [JSON, RFC 8259](https://www.rfc-editor.org/rfc/rfc8259)
//! - `docs/architecture.md`, security model

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::Error;
use crate::config::{Credentials, ValidatedProcessConfig};
use crate::onvif::auth::digest::DigestAuth;
use crate::onvif::media::STATUS_PATH;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEAD_BYTES: usize = 8 * 1024;
const HEAD_DELIMITER: &[u8] = b"\r\n\r\n";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_JSON_DEPTH: usize = 16;

/// Sanitized failures when querying a running service's `/tethercam/status` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StatusError {
    /// Could not open a TCP connection to the ONVIF status listener.
    #[error("could not connect to ONVIF status listener; check that the service is running")]
    Connect,
    /// Timed out waiting to connect to or read from the ONVIF status listener.
    #[error("timed out waiting for ONVIF status response")]
    Timeout,
    /// The ONVIF status endpoint rejected the configured Digest credentials.
    #[error("ONVIF status endpoint rejected configured credentials")]
    Unauthorized,
    /// The ONVIF status endpoint returned an unexpected HTTP status code.
    #[error("ONVIF status endpoint returned HTTP {0}")]
    UnexpectedStatus(u16),
    /// The ONVIF status endpoint returned a malformed, truncated, oversized, or unsafe response.
    #[error("ONVIF status endpoint returned a malformed or unsafe response")]
    InvalidResponse,
    /// The system random source failed while minting a Digest client nonce.
    #[error("system random source unavailable for Digest authentication")]
    Entropy,
    /// An I/O error occurred while talking to the ONVIF status listener.
    #[error("I/O error while reading ONVIF status response")]
    Io,
    /// A slot in a multi-camera configuration failed its status query.
    #[error("slot `{id}`: {cause}")]
    Slot {
        /// Configured logical slot identifier.
        id: String,
        /// Underlying status query failure for this slot.
        #[source]
        cause: Box<StatusError>,
    },
}

struct Timeouts {
    connect: Duration,
    io: Duration,
}

const DEFAULT_TIMEOUTS: Timeouts = Timeouts {
    connect: CONNECT_TIMEOUT,
    io: IO_TIMEOUT,
};

struct HttpResponse {
    status: u16,
    www_authenticate: Option<String>,
    body: Vec<u8>,
}

trait StreamIo: Read + Write {
    fn set_read_deadline(&mut self, timeout: Duration) -> io::Result<()>;
    fn set_write_deadline(&mut self, timeout: Duration) -> io::Result<()>;
}

impl StreamIo for TcpStream {
    fn set_read_deadline(&mut self, timeout: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(timeout))
    }

    fn set_write_deadline(&mut self, timeout: Duration) -> io::Result<()> {
        self.set_write_timeout(Some(timeout))
    }
}

fn connect_addr(addr: IpAddr, port: u16) -> SocketAddr {
    let ip = match addr.to_canonical() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    SocketAddr::new(ip, port)
}

fn host_header(addr: SocketAddr) -> String {
    match addr.ip().to_canonical() {
        IpAddr::V4(v4) => format!("{v4}:{}", addr.port()),
        IpAddr::V6(v6) => format!("[{v6}]:{}", addr.port()),
    }
}

fn map_connect_error(err: &io::Error) -> StatusError {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => StatusError::Timeout,
        _ => StatusError::Connect,
    }
}

fn map_io_error(err: &io::Error) -> StatusError {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => StatusError::Timeout,
        _ => StatusError::Io,
    }
}

fn deadline_after(timeout: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(timeout).unwrap_or(now)
}

fn remaining_until(deadline: Instant) -> Result<Duration, StatusError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(StatusError::Timeout);
    }
    Ok(remaining)
}

fn build_request(addr: SocketAddr, authorization: Option<&str>) -> Zeroizing<Vec<u8>> {
    let host = host_header(addr);
    let auth_len = authorization.map_or(0, |a| "Authorization: ".len() + a.len() + 2);
    let exact_len = "GET ".len()
        + STATUS_PATH.len()
        + " HTTP/1.1\r\nHost: ".len()
        + host.len()
        + "\r\nConnection: close\r\n".len()
        + auth_len
        + 2;
    let mut req = Zeroizing::new(Vec::with_capacity(exact_len));
    req.extend_from_slice(b"GET ");
    req.extend_from_slice(STATUS_PATH.as_bytes());
    req.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(b"\r\nConnection: close\r\n");
    if let Some(auth) = authorization {
        req.extend_from_slice(b"Authorization: ");
        req.extend_from_slice(auth.as_bytes());
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"\r\n");
    req
}

fn write_all_deadline(
    stream: &mut dyn StreamIo, mut data: &[u8], deadline: Instant,
) -> Result<(), StatusError> {
    while !data.is_empty() {
        let remaining = remaining_until(deadline)?;
        stream
            .set_write_deadline(remaining)
            .map_err(|err| map_io_error(&err))?;
        match stream.write(data) {
            Ok(0) => return Err(StatusError::Io),
            Ok(n) => {
                let (_, rest) = data.split_at_checked(n).ok_or(StatusError::Io)?;
                data = rest;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(map_io_error(&err)),
        }
    }
    Ok(())
}

fn read_bounded_deadline(
    stream: &mut dyn StreamIo, max_bytes: usize, deadline: Instant,
) -> Result<Vec<u8>, StatusError> {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        let remaining = remaining_until(deadline)?;
        stream
            .set_read_deadline(remaining)
            .map_err(|err| map_io_error(&err))?;
        match stream.read(&mut buf) {
            Ok(0) => return Ok(raw),
            Ok(n) => {
                let chunk = buf.get(..n).ok_or(StatusError::Io)?;
                if raw.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(StatusError::InvalidResponse);
                }
                raw.extend_from_slice(chunk);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(map_io_error(&err)),
        }
    }
}

fn split_at_delimiter(raw: &[u8], head_end: usize) -> Option<(&[u8], &[u8])> {
    let (head, rest) = raw.split_at_checked(head_end)?;
    let body = rest.strip_prefix(HEAD_DELIMITER)?;
    Some((head, body))
}

fn split_head_body(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let head_end = raw
        .windows(HEAD_DELIMITER.len())
        .position(|w| w == HEAD_DELIMITER)?;
    if head_end > MAX_HEAD_BYTES {
        return None;
    }
    split_at_delimiter(raw, head_end)
}

fn parse_status_code(line: &str) -> Option<u16> {
    let rest = line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| line.strip_prefix("HTTP/1.0 "))?;
    let code_str = rest.split_once(' ').map_or(rest, |(code, _)| code);
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    code_str.parse::<u16>().ok()
}

fn parse_content_length(value: &str) -> Option<usize> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<usize>().ok()
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, StatusError> {
    let (head_bytes, body_bytes) = split_head_body(raw).ok_or(StatusError::InvalidResponse)?;
    let head = std::str::from_utf8(head_bytes).map_err(|_| StatusError::InvalidResponse)?;
    let (status_line, header_lines) = match head.split_once("\r\n") {
        Some((first, rest)) => (first, Some(rest)),
        None => (head, None),
    };
    if !crate::secret::is_clean_header_value(status_line) {
        return Err(StatusError::InvalidResponse);
    }
    let status = parse_status_code(status_line).ok_or(StatusError::InvalidResponse)?;

    let mut www_authenticate: Option<String> = None;
    let mut content_length: Option<usize> = None;
    if let Some(headers) = header_lines {
        for line in headers.split("\r\n") {
            if !crate::secret::is_clean_header_value(line) {
                return Err(StatusError::InvalidResponse);
            }
            let (name, value) = line.split_once(':').ok_or(StatusError::InvalidResponse)?;
            if !crate::secret::is_valid_token(name) {
                return Err(StatusError::InvalidResponse);
            }
            let value = value.trim_matches([' ', '\t']);
            if name.eq_ignore_ascii_case("www-authenticate") {
                if www_authenticate.is_some() {
                    return Err(StatusError::InvalidResponse);
                }
                www_authenticate = Some(value.to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                if content_length.is_some() {
                    return Err(StatusError::InvalidResponse);
                }
                let parsed = parse_content_length(value).ok_or(StatusError::InvalidResponse)?;
                content_length = Some(parsed);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(StatusError::InvalidResponse);
            }
        }
    }

    if body_bytes.len() > MAX_BODY_BYTES {
        return Err(StatusError::InvalidResponse);
    }
    if let Some(expected) = content_length
        && body_bytes.len() != expected
    {
        return Err(StatusError::InvalidResponse);
    }

    Ok(HttpResponse {
        status,
        www_authenticate,
        body: body_bytes.to_vec(),
    })
}

struct JsonValidator<'a> {
    rest: &'a [u8],
}

impl<'a> JsonValidator<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            rest: input.as_bytes(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some((&b, tail)) = self.rest.split_first() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.rest = tail;
            } else {
                break;
            }
        }
    }

    fn next_byte(&mut self) -> Option<u8> {
        let (&b, tail) = self.rest.split_first()?;
        self.rest = tail;
        Some(b)
    }

    fn consume(&mut self, expected: u8) -> bool {
        if let Some((&b, tail)) = self.rest.split_first()
            && b == expected
        {
            self.rest = tail;
            true
        } else {
            false
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<(), StatusError> {
        if depth >= MAX_JSON_DEPTH || !self.consume(b'{') {
            return Err(StatusError::InvalidResponse);
        }
        self.skip_ws();
        if self.consume(b'}') {
            return Ok(());
        }
        loop {
            self.parse_string()?;
            self.skip_ws();
            if !self.consume(b':') {
                return Err(StatusError::InvalidResponse);
            }
            self.skip_ws();
            self.parse_value(depth + 1)?;
            self.skip_ws();
            if self.consume(b',') {
                self.skip_ws();
                continue;
            }
            if self.consume(b'}') {
                return Ok(());
            }
            return Err(StatusError::InvalidResponse);
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<(), StatusError> {
        if depth >= MAX_JSON_DEPTH {
            return Err(StatusError::InvalidResponse);
        }
        let _ = self.next_byte();
        self.skip_ws();
        if self.consume(b']') {
            return Ok(());
        }
        loop {
            self.parse_value(depth + 1)?;
            self.skip_ws();
            if self.consume(b',') {
                self.skip_ws();
                continue;
            }
            if self.consume(b']') {
                return Ok(());
            }
            return Err(StatusError::InvalidResponse);
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<(), StatusError> {
        match self.rest.first().copied() {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => self.parse_string(),
            Some(b't') => self.consume_literal(b"true"),
            Some(b'f') => self.consume_literal(b"false"),
            Some(b'n') => self.consume_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(StatusError::InvalidResponse),
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Result<(), StatusError> {
        let tail = self
            .rest
            .strip_prefix(lit)
            .ok_or(StatusError::InvalidResponse)?;
        self.rest = tail;
        Ok(())
    }

    fn parse_string(&mut self) -> Result<(), StatusError> {
        if !self.consume(b'"') {
            return Err(StatusError::InvalidResponse);
        }
        while let Some(b) = self.next_byte() {
            match b {
                b'"' => return Ok(()),
                b'\\' => self.parse_escape()?,
                0x00..=0x1f => return Err(StatusError::InvalidResponse),
                _ => {}
            }
        }
        Err(StatusError::InvalidResponse)
    }

    fn parse_escape(&mut self) -> Result<(), StatusError> {
        match self.next_byte() {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => Ok(()),
            Some(b'u') => {
                for _ in 0..4 {
                    let hex = self.next_byte().ok_or(StatusError::InvalidResponse)?;
                    if !hex.is_ascii_hexdigit() {
                        return Err(StatusError::InvalidResponse);
                    }
                }
                Ok(())
            }
            _ => Err(StatusError::InvalidResponse),
        }
    }

    fn parse_number(&mut self) -> Result<(), StatusError> {
        let _ = self.consume(b'-');
        match self.next_byte() {
            Some(b'0') => {}
            Some(b'1'..=b'9') => self.consume_digits(),
            _ => return Err(StatusError::InvalidResponse),
        }
        if self.consume(b'.') {
            if !self.next_byte().is_some_and(|b| b.is_ascii_digit()) {
                return Err(StatusError::InvalidResponse);
            }
            self.consume_digits();
        }
        if self.consume(b'e') || self.consume(b'E') {
            let _ = self.consume(b'+') || self.consume(b'-');
            if !self.next_byte().is_some_and(|b| b.is_ascii_digit()) {
                return Err(StatusError::InvalidResponse);
            }
            self.consume_digits();
        }
        Ok(())
    }

    fn consume_digits(&mut self) {
        while let Some((&b, tail)) = self.rest.split_first() {
            if b.is_ascii_digit() {
                self.rest = tail;
            } else {
                break;
            }
        }
    }
}

fn validate_json_object(input: &str) -> Result<(), StatusError> {
    let mut validator = JsonValidator::new(input);
    validator.skip_ws();
    validator.parse_object(0)?;
    validator.skip_ws();
    if !validator.rest.is_empty() {
        return Err(StatusError::InvalidResponse);
    }
    Ok(())
}

fn exchange_http(
    stream: &mut dyn StreamIo, addr: SocketAddr, authorization: Option<&str>, io_timeout: Duration,
) -> Result<HttpResponse, StatusError> {
    let deadline = deadline_after(io_timeout);
    let request = build_request(addr, authorization);
    write_all_deadline(stream, &request, deadline)?;
    let raw = read_bounded_deadline(
        stream,
        MAX_HEAD_BYTES + HEAD_DELIMITER.len() + MAX_BODY_BYTES,
        deadline,
    )?;
    parse_http_response(&raw)
}

fn http_get(
    addr: SocketAddr, authorization: Option<&str>, timeouts: &Timeouts,
) -> Result<HttpResponse, StatusError> {
    let mut stream = TcpStream::connect_timeout(&addr, timeouts.connect)
        .map_err(|err| map_connect_error(&err))?;
    exchange_http(&mut stream, addr, authorization, timeouts.io)
}

fn mint_cnonce(
    fill_entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<Zeroizing<String>, StatusError> {
    let mut bytes = Zeroizing::new([0_u8; 16]);
    fill_entropy(bytes.as_mut_slice()).map_err(|_| StatusError::Entropy)?;
    let mut out = Zeroizing::new(String::with_capacity(32));
    for byte in bytes.as_slice() {
        // Writing into an in-memory `String` cannot fail.
        let _ = write!(&mut *out, "{byte:02x}");
    }
    Ok(out)
}

fn validate_status_body(body: &[u8]) -> Result<String, StatusError> {
    let text = std::str::from_utf8(body).map_err(|_| StatusError::InvalidResponse)?;
    let trimmed = text.trim_matches([' ', '\t', '\r', '\n']);
    if trimmed.chars().any(crate::secret::is_unprintable) {
        return Err(StatusError::InvalidResponse);
    }
    validate_json_object(trimmed)?;
    Ok(trimmed.to_owned())
}

fn authorized_get(
    target: SocketAddr, credentials: &Credentials, challenge: &str, timeouts: &Timeouts,
    fill_entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<HttpResponse, StatusError> {
    let cnonce = mint_cnonce(fill_entropy)?;
    let authorization = Zeroizing::new(
        DigestAuth::client_response(
            credentials.username.expose(),
            credentials.password.expose(),
            "GET",
            STATUS_PATH,
            challenge,
            1,
            &cnonce,
        )
        .ok_or(StatusError::InvalidResponse)?,
    );
    http_get(target, Some(authorization.as_str()), timeouts)
}

fn finish_authorized_response(resp: &HttpResponse) -> Result<String, StatusError> {
    match resp.status {
        200 => validate_status_body(&resp.body),
        401 => Err(StatusError::Unauthorized),
        other => Err(StatusError::UnexpectedStatus(other)),
    }
}

fn query_endpoint_with(
    addr: IpAddr, port: u16, credentials: &Credentials, timeouts: &Timeouts,
    fill_entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<String, StatusError> {
    let target = connect_addr(addr, port);
    let first = http_get(target, None, timeouts)?;
    if first.status != 401 {
        return Err(StatusError::UnexpectedStatus(first.status));
    }
    let challenge = first
        .www_authenticate
        .as_deref()
        .ok_or(StatusError::InvalidResponse)?;
    let second = authorized_get(target, credentials, challenge, timeouts, fill_entropy)?;
    if second.status == 401
        && let Some(stale_challenge) = second.www_authenticate.as_deref()
        && DigestAuth::is_stale_challenge(stale_challenge)
    {
        let third = authorized_get(target, credentials, stale_challenge, timeouts, fill_entropy)?;
        return finish_authorized_response(&third);
    }
    finish_authorized_response(&second)
}

/// Query the running service's authenticated `/tethercam/status` endpoint(s) and write the
/// validated JSON payload to `out`.
pub(super) fn query_process(
    process_cfg: &ValidatedProcessConfig, out: &mut dyn Write,
) -> Result<(), Error> {
    if let Some(single) = process_cfg.single_slot() {
        let cfg = single.to_runtime_config(process_cfg.log_level());
        let body = query_endpoint_with(
            cfg.onvif_address,
            cfg.onvif_port,
            &cfg.credentials,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        )?;
        writeln!(out, "{body}")?;
        return Ok(());
    }
    let mut combined = String::from("{\"slots\":{");
    for (index, slot) in process_cfg.slots().iter().enumerate() {
        if index > 0 {
            combined.push(',');
        }
        let cfg = slot.to_runtime_config(process_cfg.log_level());
        let id = slot.id().as_str();
        let body = query_endpoint_with(
            cfg.onvif_address,
            cfg.onvif_port,
            &cfg.credentials,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        )
        .map_err(|err| StatusError::Slot {
            id: id.to_owned(),
            cause: Box::new(err),
        })?;
        // Writing into an in-memory `String` cannot fail; `SlotId` is validated ASCII.
        let _ = write!(combined, "\"{id}\":{body}");
    }
    combined.push_str("}}");
    writeln!(out, "{combined}")?;
    Ok(())
}

#[cfg(test)]
pub(super) use tests::start_status_server;

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::error::Error as _;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use proptest::prelude::*;

    use super::*;
    use crate::config::{Config, Secret};
    use crate::onvif::auth::Credentials as OnvifCredentials;
    use crate::onvif::http::{HttpLimits, HttpServer};
    use crate::onvif::service::{OnvifService, StatusSource};
    use crate::onvif::time::SystemClock;

    #[derive(Debug)]
    struct StaticStatus(String);

    impl StatusSource for StaticStatus {
        fn status_json(&self) -> String {
            self.0.clone()
        }
    }

    pub(in crate::cli) fn start_status_server(
        username: &str, password: &str, json: &str,
    ) -> HttpServer {
        let onvif_creds = OnvifCredentials::new(username, password).unwrap();
        let source = Arc::new(StaticStatus(json.to_owned()));
        assert!(format!("{source:?}").contains("StaticStatus"));
        let (service, _publisher) =
            OnvifService::pending(onvif_creds, Arc::new(SystemClock)).unwrap();
        let service = service.with_status_source(source);
        HttpServer::start(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Arc::new(service),
            HttpLimits::default(),
        )
        .unwrap()
    }

    fn spawn_scripted_server(responses: Vec<Vec<u8>>) -> (SocketAddr, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::with_capacity(responses.len());
            for payload in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0_u8; 2048];
                let n = stream.read(&mut req_buf).unwrap();
                seen.push(String::from_utf8_lossy(&req_buf[..n]).into_owned());
                let _ = stream.write_all(&payload);
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
            seen
        });
        (addr, handle)
    }

    fn scripted_query_recording(
        responses: &[&[u8]], creds: &Credentials,
    ) -> (Result<String, StatusError>, Vec<String>) {
        let owned: Vec<Vec<u8>> = responses.iter().map(|r| (*r).to_vec()).collect();
        let (addr, handle) = spawn_scripted_server(owned);
        let res = query_endpoint_with(
            addr.ip(),
            addr.port(),
            creds,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        );
        let requests = handle.join().unwrap();
        (res, requests)
    }

    fn scripted_query(responses: &[&[u8]], creds: &Credentials) -> Result<String, StatusError> {
        scripted_query_recording(responses, creds).0
    }

    fn synthetic_creds() -> Credentials {
        Credentials {
            username: Secret::new("synthetic-user".into()),
            password: Secret::new("synthetic-pass-never-leak".into()),
        }
    }

    fn write_protected_toml(path: &std::path::Path, content: &str) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    fn connect_addr_host_header_and_exact_request_capacity() {
        let v4_any: IpAddr = "0.0.0.0".parse().unwrap();
        let v6_any: IpAddr = "::".parse().unwrap();
        let v4_explicit: IpAddr = "192.0.2.10".parse().unwrap();
        let v6_explicit: IpAddr = "2001:db8::1".parse().unwrap();
        let v4_mapped: IpAddr = "::ffff:192.0.2.10".parse().unwrap();

        assert_eq!(
            connect_addr(v4_any, 8080),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)
        );
        assert_eq!(
            connect_addr(v6_any, 8080),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080)
        );
        assert_eq!(
            connect_addr(v4_explicit, 8080),
            SocketAddr::new(v4_explicit, 8080)
        );
        assert_eq!(
            connect_addr(v6_explicit, 8080),
            SocketAddr::new(v6_explicit, 8080)
        );
        assert_eq!(
            connect_addr(v4_mapped, 8080),
            SocketAddr::new(v4_explicit, 8080)
        );

        assert_eq!(
            host_header(SocketAddr::new(v4_explicit, 8080)),
            "192.0.2.10:8080"
        );
        assert_eq!(
            host_header(SocketAddr::new(v6_explicit, 8080)),
            "[2001:db8::1]:8080"
        );
        assert_eq!(
            host_header(SocketAddr::new(v4_mapped, 8080)),
            "192.0.2.10:8080"
        );

        // `build_request` pre-sizes its `Zeroizing<Vec<u8>>` to the exact request byte length.
        let addr = SocketAddr::new(v4_explicit, 8080);
        let long_auth = format!("Digest {}", "a".repeat(293));
        assert_eq!(long_auth.len(), 300);
        let auth_req = build_request(addr, Some(&long_auth));
        assert_eq!(auth_req.capacity(), auth_req.len());
        let bare_req = build_request(addr, None);
        assert_eq!(bare_req.capacity(), bare_req.len());
    }

    #[test]
    fn loopback_single_slot_returns_validated_json_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let server = start_status_server(
            "user-alpha",
            "pass-alpha-secret",
            r#"{"state":"ready","battery_percent":91}"#,
        );

        let single_path = dir.path().join("single.toml");
        let mut cfg = Config::generate().unwrap();
        cfg.onvif_address = IpAddr::V4(Ipv4Addr::LOCALHOST);
        cfg.onvif_port = server.local_addr().port();
        cfg.credentials = Credentials {
            username: Secret::new("user-alpha".into()),
            password: Secret::new("pass-alpha-secret".into()),
        };
        cfg.create(&single_path).unwrap();
        let single_cfg = ValidatedProcessConfig::load(&single_path).unwrap();

        let mut single_out = Vec::new();
        query_process(&single_cfg, &mut single_out).unwrap();
        let single_text = String::from_utf8(single_out).unwrap();
        assert_eq!(
            single_text,
            "{\"state\":\"ready\",\"battery_percent\":91}\n"
        );
        assert!(!single_text.contains("pass-alpha-secret"));
        let _: serde_json::Value = serde_json::from_str(&single_text).unwrap();

        // Output write failure on single-slot path propagates `Error::Io`.
        let mut empty_sink: &mut [u8] = &mut [];
        assert!(matches!(
            query_process(&single_cfg, &mut empty_sink),
            Err(Error::Io(_))
        ));
        drop(server);
    }

    #[test]
    fn loopback_multi_camera_combines_slots_and_wraps_slot_failures() {
        let dir = tempfile::tempdir().unwrap();
        let server1 = start_status_server(
            "user-alpha",
            "pass-alpha-secret",
            r#"{"state":"ready","battery_percent":91}"#,
        );
        let server2 = start_status_server(
            "user-beta",
            "pass-beta-secret",
            r#"{"state":"disconnected","battery_percent":null}"#,
        );

        let multi_path = dir.path().join("multi.toml");
        let rtsp1 = crate::test_ports::unique_port();
        let rtsp2 = crate::test_ports::unique_port();
        let multi_toml = format!(
            "[[cameras]]\n\
             id = \"cam-a\"\n\
             rtsp_address = \"127.0.0.1\"\n\
             rtsp_port = {rtsp1}\n\
             onvif_address = \"127.0.0.1\"\n\
             onvif_port = {}\n\
             device_name = \"cam-a\"\n\
             endpoint_uuid = \"22334455-6677-4801-8899-aabbccddeeff\"\n\
             [cameras.credentials]\n\
             username = \"user-alpha\"\n\
             password = \"pass-alpha-secret\"\n\
             [cameras.camera]\n\
             usb_port = \"1-1\"\n\
             [[cameras]]\n\
             id = \"cam-b\"\n\
             rtsp_address = \"127.0.0.1\"\n\
             rtsp_port = {rtsp2}\n\
             onvif_address = \"127.0.0.1\"\n\
             onvif_port = {}\n\
             device_name = \"cam-b\"\n\
             endpoint_uuid = \"22334455-6677-4802-8899-aabbccddeeff\"\n\
             [cameras.credentials]\n\
             username = \"user-beta\"\n\
             password = \"pass-beta-secret\"\n\
             [cameras.camera]\n\
             usb_port = \"1-2\"\n",
            server1.local_addr().port(),
            server2.local_addr().port(),
        );
        write_protected_toml(&multi_path, &multi_toml);
        let multi_cfg = ValidatedProcessConfig::load(&multi_path).unwrap();

        let mut multi_out = Vec::new();
        query_process(&multi_cfg, &mut multi_out).unwrap();
        let multi_text = String::from_utf8(multi_out).unwrap();
        assert_eq!(
            multi_text,
            "{\"slots\":{\"cam-a\":{\"state\":\"ready\",\"battery_percent\":91},\"cam-b\":{\"state\":\"disconnected\",\"battery_percent\":null}}}\n"
        );
        assert!(!multi_text.contains("pass-alpha-secret"));
        assert!(!multi_text.contains("pass-beta-secret"));
        let parsed: serde_json::Value = serde_json::from_str(&multi_text).unwrap();
        assert_eq!(parsed["slots"]["cam-a"]["battery_percent"], 91);
        assert_eq!(parsed["slots"]["cam-b"]["state"], "disconnected");

        // Output write failure on multi-slot path propagates `Error::Io`.
        let mut empty_sink: &mut [u8] = &mut [];
        assert!(matches!(
            query_process(&multi_cfg, &mut empty_sink),
            Err(Error::Io(_))
        ));

        // Stopping slot 2 wraps its failure in `StatusError::Slot`.
        drop(server2);
        let err = query_process(&multi_cfg, &mut Vec::new()).unwrap_err();
        let expected_slot = StatusError::Slot {
            id: "cam-b".into(),
            cause: Box::new(StatusError::Connect),
        };
        assert_eq!(
            err.to_string(),
            format!("status query failed: {expected_slot}")
        );
        assert!(expected_slot.source().is_some());
        assert!(matches!(err, Error::Status(actual) if actual == expected_slot));
        drop(server1);
    }

    #[test]
    fn loopback_auth_connect_timeout_trickle_and_entropy_failures() {
        let server = start_status_server("real-user", "real-pass", r#"{"state":"ready"}"#);
        let wrong_creds = synthetic_creds();
        let err = query_endpoint_with(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            server.local_addr().port(),
            &wrong_creds,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        )
        .unwrap_err();
        assert_eq!(err, StatusError::Unauthorized);
        assert!(!format!("{err:?}").contains("synthetic-pass"));

        // Failing RNG surfaces `StatusError::Entropy`.
        let entropy_err = query_endpoint_with(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            server.local_addr().port(),
            &wrong_creds,
            &DEFAULT_TIMEOUTS,
            |_| Err(getrandom::Error::UNSUPPORTED),
        )
        .unwrap_err();
        assert_eq!(entropy_err, StatusError::Entropy);
        drop(server);

        // Unreachable port surfaces `StatusError::Connect`.
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        let connect_err = query_endpoint_with(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            dead_port,
            &wrong_creds,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        )
        .unwrap_err();
        assert_eq!(connect_err, StatusError::Connect);

        // Single-slot `query_process` propagates `Error::Status(StatusError::Connect)`.
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("dead.toml");
        let mut cfg = Config::generate().unwrap();
        cfg.onvif_address = IpAddr::V4(Ipv4Addr::LOCALHOST);
        cfg.onvif_port = dead_port;
        cfg.create(&cfg_path).unwrap();
        let process_cfg = ValidatedProcessConfig::load(&cfg_path).unwrap();
        assert!(matches!(
            query_process(&process_cfg, &mut Vec::new()),
            Err(Error::Status(StatusError::Connect))
        ));

        // Stalled server hits short I/O timeout cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stall_addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = release_rx.recv();
        });
        let timeout_err = query_endpoint_with(
            stall_addr.ip(),
            stall_addr.port(),
            &wrong_creds,
            &Timeouts {
                connect: Duration::from_secs(1),
                io: Duration::from_millis(50),
            },
            getrandom::fill,
        )
        .unwrap_err();
        assert_eq!(timeout_err, StatusError::Timeout);
        let _ = release_tx.send(());
        handle.join().unwrap();
    }

    #[test]
    fn loopback_slow_trickle_hits_single_exchange_deadline() {
        // Slow-trickle server (1 byte every 20ms) hits the single 50ms exchange deadline.
        let trickle_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let trickle_addr = trickle_listener.local_addr().unwrap();
        let trickle_handle = std::thread::spawn(move || {
            let (mut stream, _) = trickle_listener.accept().unwrap();
            let mut req_buf = [0_u8; 2048];
            let _ = stream.read(&mut req_buf);
            for byte in b"HTTP/1" {
                let _ = stream.write_all(&[*byte]);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let trickle_err = http_get(
            trickle_addr,
            None,
            &Timeouts {
                connect: Duration::from_secs(1),
                io: Duration::from_millis(50),
            },
        )
        .err()
        .unwrap();
        assert_eq!(trickle_err, StatusError::Timeout);
        trickle_handle.join().unwrap();
    }

    #[test]
    fn scripted_servers_cover_unexpected_status_bad_challenge_and_unsafe_bodies() {
        let creds = synthetic_creds();
        let good_challenge: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", algorithm=MD5, nonce=\"0123456789abcdef\"\r\n\
            Content-Length: 0\r\n\r\n";

        // Step 1 non-401 -> `UnexpectedStatus`.
        assert_eq!(
            scripted_query(&[b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"], &creds),
            Err(StatusError::UnexpectedStatus(200))
        );

        // Step 1 401 without `WWW-Authenticate` -> `InvalidResponse`.
        assert_eq!(
            scripted_query(&[b"HTTP/1.1 401 Unauthorized\r\n\r\n"], &creds),
            Err(StatusError::InvalidResponse)
        );

        // Step 1 401 with `Basic` scheme carrying realm/nonce -> rejected by `DigestAuth`.
        let basic_resp: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Basic realm=\"evil\", qop=\"auth\", nonce=\"0123\"\r\n\r\n";
        assert_eq!(
            scripted_query(&[basic_resp], &creds),
            Err(StatusError::InvalidResponse)
        );

        // Step 1 401 with injected LF or CR in `WWW-Authenticate` -> rejected.
        let lf_resp: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", nonce=\"0123\nX-Injected: 1\"\r\n\r\n";
        assert_eq!(
            scripted_query(&[lf_resp], &creds),
            Err(StatusError::InvalidResponse)
        );
        let cr_resp: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", nonce=\"0123\rX-Injected: 1\"\r\n\r\n";
        assert_eq!(
            scripted_query(&[cr_resp], &creds),
            Err(StatusError::InvalidResponse)
        );

        // Step 1 401 missing mandatory `qop` -> rejected by `DigestAuth::client_response`.
        let no_qop_resp: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", nonce=\"0123\"\r\n\r\n";
        assert_eq!(
            scripted_query(&[no_qop_resp], &creds),
            Err(StatusError::InvalidResponse)
        );

        // Step 2 returns malformed response -> propagates `InvalidResponse`.
        assert_eq!(
            scripted_query(&[good_challenge, b"garbage"], &creds),
            Err(StatusError::InvalidResponse)
        );

        // Step 2 returns 503 -> `UnexpectedStatus(503)`.
        assert_eq!(
            scripted_query(
                &[
                    good_challenge,
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                ],
                &creds,
            ),
            Err(StatusError::UnexpectedStatus(503))
        );

        // Step 2 returns ANSI escape sequence in body -> `InvalidResponse`.
        assert_eq!(
            scripted_query(
                &[
                    good_challenge,
                    b"HTTP/1.0 200\r\n\r\n{\"state\":\"\x1b[31mred\"}",
                ],
                &creds,
            ),
            Err(StatusError::InvalidResponse)
        );
    }

    #[test]
    fn stale_challenge_retries_once_with_fresh_nonce_and_never_loops() {
        use crate::onvif::auth::digest::parse_authorization;

        let creds = synthetic_creds();
        let extract_auth = |req: &str| {
            let line = req
                .lines()
                .find_map(|l| l.strip_prefix("Authorization: "))
                .unwrap();
            parse_authorization(line).unwrap()
        };

        let first_challenge: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", algorithm=MD5, nonce=\"nonce-old\"\r\n\
            Content-Length: 0\r\n\r\n";
        let stale_challenge: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", algorithm=MD5, nonce=\"nonce-fresh\", stale=true\r\n\
            Content-Length: 0\r\n\r\n";
        let stale_again: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", algorithm=MD5, nonce=\"nonce-third\", stale=true\r\n\
            Content-Length: 0\r\n\r\n";
        let non_stale_401: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest realm=\"tethercam\", qop=\"auth\", algorithm=MD5, nonce=\"nonce-other\"\r\n\
            Content-Length: 0\r\n\r\n";
        let ok_body: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n{\"state\":\"ready\"}";

        // (a) Step 2 401 with `stale=true` + fresh nonce succeeds (200) on single retry.
        let (outcome, recorded) =
            scripted_query_recording(&[first_challenge, stale_challenge, ok_body], &creds);
        assert_eq!(outcome, Ok("{\"state\":\"ready\"}".into()));
        assert_eq!(recorded.len(), 3);
        let auth_first = extract_auth(&recorded[1]);
        let auth_retry = extract_auth(&recorded[2]);
        assert_eq!(auth_first.nonce, "nonce-old");
        assert_eq!(auth_retry.nonce, "nonce-fresh");
        assert_ne!(auth_retry.cnonce, auth_first.cnonce);
        assert_eq!(auth_retry.nc, "00000001");

        // (b) Step 2 `stale=true` followed by another 401 (even with `stale=true`) stops after
        // exactly 3 requests with `Unauthorized` (never loops).
        let (outcome, recorded) =
            scripted_query_recording(&[first_challenge, stale_challenge, stale_again], &creds);
        assert_eq!(outcome, Err(StatusError::Unauthorized));
        assert_eq!(recorded.len(), 3);

        // (c) Step 2 401 without `stale=true` (or without `WWW-Authenticate`) stops after 2.
        let (outcome, recorded) =
            scripted_query_recording(&[first_challenge, non_stale_401], &creds);
        assert_eq!(outcome, Err(StatusError::Unauthorized));
        assert_eq!(recorded.len(), 2);
        let (outcome, recorded) = scripted_query_recording(
            &[first_challenge, b"HTTP/1.1 401 Unauthorized\r\n\r\n"],
            &creds,
        );
        assert_eq!(outcome, Err(StatusError::Unauthorized));
        assert_eq!(recorded.len(), 2);

        // (d) Step 2 `stale=true` followed by non-200/401 returns `UnexpectedStatus`.
        let (outcome, recorded) = scripted_query_recording(
            &[
                first_challenge,
                stale_challenge,
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
            ],
            &creds,
        );
        assert_eq!(outcome, Err(StatusError::UnexpectedStatus(500)));
        assert_eq!(recorded.len(), 3);

        // (e) Step 2 `stale=true` missing required challenge fields fails closed before retry.
        let incomplete_stale: &[u8] = b"HTTP/1.1 401 Unauthorized\r\n\
            WWW-Authenticate: Digest stale=true\r\n\
            Content-Length: 0\r\n\r\n";
        let (outcome, recorded) =
            scripted_query_recording(&[first_challenge, incomplete_stale], &creds);
        assert_eq!(outcome, Err(StatusError::InvalidResponse));
        assert_eq!(recorded.len(), 2);
    }

    #[test]
    fn http_header_parser_rejects_malformed_inputs() {
        assert!(split_at_delimiter(b"ab", 5).is_none());
        assert!(split_at_delimiter(b"abXXXX", 2).is_none());

        // Valid HTTP/1.0 without reason phrase/headers, and HTTP/1.1 with HTAB in header value.
        let ok = parse_http_response(b"HTTP/1.0 200\r\n\r\n{\"ok\":true}").unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.www_authenticate, None);
        assert_eq!(validate_status_body(&ok.body).unwrap(), "{\"ok\":true}");

        let ok11 = parse_http_response(
            b"HTTP/1.1 401 Unauthorized\r\nX-Tab: a\tb\r\nContent-Length: 0\r\nwww-authenticate: Digest realm=\"r\", nonce=\"n\"\r\n\r\n",
        )
        .unwrap();
        assert_eq!(ok11.status, 401);
        assert_eq!(
            ok11.www_authenticate.as_deref(),
            Some("Digest realm=\"r\", nonce=\"n\"")
        );

        let oversized_head = format!(
            "HTTP/1.1 200 OK\r\nX-Pad: {}\r\n\r\n{{}}",
            "a".repeat(MAX_HEAD_BYTES)
        );
        let mut oversized_body = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        oversized_body.resize(oversized_body.len() + MAX_BODY_BYTES + 1, b'a');

        for bad in [
            b"".as_slice(),
            b"HTTP/1.1 200 OK\r\n",
            b"HTTP/1.1 200 O\rK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-Bad: \xff\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-CR: a\rb\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-LF: a\nb\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX-Del: a\x7fb\r\n\r\n",
            "HTTP/1.1 200 OK\r\nX-C1: a\u{0085}b\r\n\r\n".as_bytes(),
            "HTTP/1.1 200 O\u{0085}K\r\n\r\n".as_bytes(),
            b"HTTP/1.1 200 OK\r\nBad Name: 1\r\n\r\n",
            b"HTTP/1.1 200 OK\r\n: 1\r\n\r\n",
            b"HTTP/2 200 OK\r\n\r\n",
            b"HTTP/1.1 20 OK\r\n\r\n",
            b"HTTP/1.1 20a OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nMalformedHeader\r\n\r\n",
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: a\r\nWWW-Authenticate: b\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\n{}",
            b"HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n{}",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{}",
            oversized_head.as_bytes(),
            oversized_body.as_slice(),
        ] {
            assert_eq!(
                parse_http_response(bad).err(),
                Some(StatusError::InvalidResponse)
            );
        }
    }

    #[test]
    fn max_size_response_succeeds_and_plus_one_fails() {
        let mut head = Vec::with_capacity(MAX_HEAD_BYTES);
        head.extend_from_slice(b"HTTP/1.1 200 OK\r\nX-Pad: ");
        head.resize(MAX_HEAD_BYTES, b'a');
        let body = vec![b'b'; MAX_BODY_BYTES];

        let mut exact = Vec::with_capacity(MAX_HEAD_BYTES + HEAD_DELIMITER.len() + MAX_BODY_BYTES);
        exact.extend_from_slice(&head);
        exact.extend_from_slice(HEAD_DELIMITER);
        exact.extend_from_slice(&body);
        assert_eq!(
            exact.len(),
            MAX_HEAD_BYTES + HEAD_DELIMITER.len() + MAX_BODY_BYTES
        );

        let mut plus_one = exact.clone();
        plus_one.push(b'b');

        let (addr, handle) = spawn_scripted_server(vec![exact, plus_one]);
        let ok = http_get(addr, None, &DEFAULT_TIMEOUTS).unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.body.len(), MAX_BODY_BYTES);

        let err = http_get(addr, None, &DEFAULT_TIMEOUTS).err().unwrap();
        assert_eq!(err, StatusError::InvalidResponse);
        handle.join().unwrap();
    }

    #[test]
    fn json_object_validator_enforces_rfc8259_and_depth_bounds() {
        // Valid RFC 8259 JSON objects with nested objects, arrays, escapes, numbers, literals, ws.
        for valid in [
            "{}",
            "{\n\t\"empty_arr\": [],\r\n \"nested\": {\"ok\": true, \"no\": false, \"n\": null}}",
            r#"{"esc":"\"\\\/\b\f\n\r\t\u0041","nums":[0,-0.5,42,1e+2,1E-2,1e3]}"#,
        ] {
            assert_eq!(validate_json_object(valid), Ok(()), "{valid}");
        }

        // Bounded nesting depth: 17 nested objects or 16 nested arrays inside `{}` fail closed.
        let deep_obj = format!(
            "{}{{}}{}",
            "{\"a\":".repeat(MAX_JSON_DEPTH),
            "}".repeat(MAX_JSON_DEPTH)
        );
        let deep_arr = format!(
            "{{\"a\":{}{}}}",
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        for invalid in [
            "",
            "[]",
            r#"{"state":"ready","event_still":{"in_flight":false}"#,
            r#"{"a":1},"injected":true,"b":{}"#,
            r#"{"a":"unclosed"#,
            "{\"a\":\"\x01\"}",
            r#"{"a":"\x"}"#,
            r#"{"a":"\"#,
            r#"{"a":"\u12"#,
            r#"{"a":"\u123"}"#,
            r#"{"a":"\u123g"}"#,
            r#"{"a":1,}"#,
            r#"{"a":[1,]}"#,
            r#"{"a":[1, 2"#,
            r#"{"a" 1}"#,
            "{1:2}",
            r#"{"a":tru}"#,
            r#"{"a":fal}"#,
            r#"{"a":nul}"#,
            r#"{"a":truee}"#,
            r#"{"a":-}"#,
            r#"{"a":1.}"#,
            r#"{"a":1.a}"#,
            r#"{"a":1e}"#,
            r#"{"a":1e+}"#,
            r#"{"a":1ea}"#,
            r#"{"a":01}"#,
            r#"{"a":}"#,
            &deep_obj,
            &deep_arr,
        ] {
            assert_eq!(
                validate_json_object(invalid),
                Err(StatusError::InvalidResponse),
                "{invalid}"
            );
        }

        // `validate_status_body` also rejects non-UTF-8, unprintable chars, and non-JSON ws.
        for bad_body in [
            b"\xff\xfe".as_slice(),
            b"[]",
            b"{\"k\":\"\x1b[31m\"}",
            b"\x0b{}",
            "\u{00a0}{}".as_bytes(),
            "\u{0085}{}".as_bytes(),
            "\u{2028}{}".as_bytes(),
        ] {
            assert_eq!(
                validate_status_body(bad_body),
                Err(StatusError::InvalidResponse),
                "{bad_body:?}"
            );
        }
        assert_eq!(validate_status_body(b" \t\r\n{}\r\n\t "), Ok("{}".into()));
    }

    struct FakeIo {
        write_deadline: io::Result<()>,
        read_deadline: io::Result<()>,
        writes: VecDeque<io::Result<usize>>,
        reads: VecDeque<io::Result<usize>>,
    }

    impl FakeIo {
        fn new(writes: Vec<io::Result<usize>>, reads: Vec<io::Result<usize>>) -> Self {
            Self {
                write_deadline: Ok(()),
                read_deadline: Ok(()),
                writes: writes.into(),
                reads: reads.into(),
            }
        }
    }

    impl Read for FakeIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let res = self.reads.pop_front().unwrap();
            if let Ok(n) = res
                && let Some(dst) = buf.get_mut(..n)
            {
                dst.fill(b'x');
            }
            res
        }
    }

    impl Write for FakeIo {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            self.writes.pop_front().unwrap()
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl StreamIo for FakeIo {
        fn set_read_deadline(&mut self, _timeout: Duration) -> io::Result<()> {
            std::mem::replace(&mut self.read_deadline, Ok(()))
        }

        fn set_write_deadline(&mut self, _timeout: Duration) -> io::Result<()> {
            std::mem::replace(&mut self.write_deadline, Ok(()))
        }
    }

    #[test]
    fn deadline_io_covers_expiry_interrupts_and_error_paths() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 8080));
        let live = deadline_after(Duration::from_secs(5));
        let expired = Instant::now();

        // Expired deadline before write / read.
        let mut idle = FakeIo::new(vec![], vec![]);
        idle.flush().unwrap();
        assert_eq!(
            write_all_deadline(&mut idle, b"abc", expired),
            Err(StatusError::Timeout)
        );
        assert_eq!(
            read_bounded_deadline(&mut idle, 16, expired),
            Err(StatusError::Timeout)
        );

        // `set_write_deadline` and `set_read_deadline` failures map to `StatusError::Io`.
        let mut bad_wd = FakeIo::new(vec![], vec![]);
        bad_wd.write_deadline = Err(io::Error::from(io::ErrorKind::InvalidInput));
        assert_eq!(
            write_all_deadline(&mut bad_wd, b"abc", live),
            Err(StatusError::Io)
        );
        let mut bad_read_io = FakeIo::new(vec![], vec![]);
        bad_read_io.read_deadline = Err(io::Error::from(io::ErrorKind::InvalidInput));
        assert_eq!(
            read_bounded_deadline(&mut bad_read_io, 16, live),
            Err(StatusError::Io)
        );

        // `write_all_deadline`: Interrupted retry, Ok(0), out-of-bounds Ok(n), BrokenPipe.
        let mut retry_write = FakeIo::new(
            vec![Err(io::Error::from(io::ErrorKind::Interrupted)), Ok(3)],
            vec![],
        );
        assert_eq!(write_all_deadline(&mut retry_write, b"abc", live), Ok(()));
        let mut zero_write = FakeIo::new(vec![Ok(0)], vec![]);
        assert_eq!(
            write_all_deadline(&mut zero_write, b"abc", live),
            Err(StatusError::Io)
        );
        let mut bad_len_write = FakeIo::new(vec![Ok(99)], vec![]);
        assert_eq!(
            write_all_deadline(&mut bad_len_write, b"abc", live),
            Err(StatusError::Io)
        );
        let mut fail_write = FakeIo::new(
            vec![Err(io::Error::from(io::ErrorKind::BrokenPipe))],
            vec![],
        );
        assert_eq!(
            exchange_http(&mut fail_write, addr, None, Duration::from_secs(1)).err(),
            Some(StatusError::Io)
        );

        // `read_bounded_deadline`: Interrupted retry + EOF, oversized read, bad len, WouldBlock.
        let mut retry_read = FakeIo::new(
            vec![],
            vec![
                Err(io::Error::from(io::ErrorKind::Interrupted)),
                Ok(4),
                Ok(0),
            ],
        );
        assert_eq!(
            read_bounded_deadline(&mut retry_read, 16, live),
            Ok(b"xxxx".to_vec())
        );
        let mut too_large = FakeIo::new(vec![], vec![Ok(9)]);
        assert_eq!(
            read_bounded_deadline(&mut too_large, 8, live),
            Err(StatusError::InvalidResponse)
        );
        let mut bad_len_read = FakeIo::new(vec![], vec![Ok(4097)]);
        assert_eq!(
            read_bounded_deadline(&mut bad_len_read, 8192, live),
            Err(StatusError::Io)
        );
        let req_len = build_request(addr, Some("Digest x")).len();
        let mut read_timeout = FakeIo::new(
            vec![Ok(req_len)],
            vec![Err(io::Error::from(io::ErrorKind::WouldBlock))],
        );
        assert_eq!(
            exchange_http(
                &mut read_timeout,
                addr,
                Some("Digest x"),
                Duration::from_secs(1)
            )
            .err(),
            Some(StatusError::Timeout)
        );
    }

    #[test]
    fn read_bounded_deadline_multi_chunk_matches_max_response_boundary() {
        let max_bytes = MAX_HEAD_BYTES + HEAD_DELIMITER.len() + MAX_BODY_BYTES;
        let full_chunks = max_bytes / 4096;
        let remainder = max_bytes % 4096;
        assert!(full_chunks >= 2);
        assert_eq!(remainder, HEAD_DELIMITER.len());

        let live = deadline_after(Duration::from_secs(5));
        let exact_reads = std::iter::repeat_with(|| io::Result::Ok(4096))
            .take(full_chunks)
            .chain([Ok(remainder), Ok(0)])
            .collect();
        let mut exact_io = FakeIo::new(vec![], exact_reads);
        let raw = read_bounded_deadline(&mut exact_io, max_bytes, live).unwrap();
        assert_eq!(raw.len(), max_bytes);

        let over_reads = std::iter::repeat_with(|| io::Result::Ok(4096))
            .take(full_chunks)
            .chain([Ok(remainder), Ok(1)])
            .collect();
        let mut over_io = FakeIo::new(vec![], over_reads);
        assert_eq!(
            read_bounded_deadline(&mut over_io, max_bytes, live),
            Err(StatusError::InvalidResponse)
        );
    }

    #[test]
    fn error_mapping_and_status_error_traits_are_covered() {
        assert_eq!(
            map_connect_error(&io::Error::from(io::ErrorKind::TimedOut)),
            StatusError::Timeout
        );
        assert_eq!(
            map_connect_error(&io::Error::from(io::ErrorKind::WouldBlock)),
            StatusError::Timeout
        );
        assert_eq!(
            map_connect_error(&io::Error::from(io::ErrorKind::ConnectionRefused)),
            StatusError::Connect
        );
        assert_eq!(
            map_io_error(&io::Error::from(io::ErrorKind::TimedOut)),
            StatusError::Timeout
        );
        assert_eq!(
            map_io_error(&io::Error::from(io::ErrorKind::BrokenPipe)),
            StatusError::Io
        );

        let variants = [
            StatusError::Connect,
            StatusError::Timeout,
            StatusError::Unauthorized,
            StatusError::UnexpectedStatus(502),
            StatusError::InvalidResponse,
            StatusError::Entropy,
            StatusError::Io,
            StatusError::Slot {
                id: "cam-1".into(),
                cause: Box::new(StatusError::Timeout),
            },
        ];
        for err in &variants {
            let cloned = err.clone();
            assert_eq!(&cloned, err);
            assert_ne!(err.to_string(), "");
            assert_ne!(format!("{err:?}"), "");
        }
        assert!(StatusError::Connect.source().is_none());
        assert_ne!(StatusError::Connect, StatusError::Timeout);
    }

    proptest! {
        #[test]
        fn parsers_never_panic_on_arbitrary_bytes(
            bytes in proptest::collection::vec(any::<u8>(), 0..512),
            text in ".*",
        ) {
            let _ = parse_http_response(&bytes);
            let _ = validate_status_body(&bytes);
            let _ = validate_json_object(&text);
        }
    }
}
