//! Bounded HTTP/1.1 Digest client for `tethercam status`.
//!
//! Queries the running service's authenticated `/tethercam/status` endpoint over
//! `std::net::TcpStream` using [`DigestAuth`](crate::onvif::auth::digest::DigestAuth), with strict
//! connect and I/O timeouts, header and body size caps, `Zeroizing` request/authorization buffers,
//! and terminal-safety validation on the returned JSON body.
//!
//! References:
//! - [HTTP/1.1, RFC 9112](https://www.rfc-editor.org/rfc/rfc9112)
//! - [HTTP Digest Access Authentication, RFC 7616](https://www.rfc-editor.org/rfc/rfc7616)
//! - `docs/architecture.md`, security model

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

use zeroize::Zeroizing;

use super::Error;
use crate::config::{Credentials, ValidatedProcessConfig};
use crate::onvif::auth::digest::DigestAuth;
use crate::onvif::media::STATUS_PATH;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEAD_BYTES: usize = 8 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;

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

trait StreamIo: Read + Write {}

impl StreamIo for TcpStream {}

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

fn build_request(addr: SocketAddr, authorization: Option<&str>) -> Zeroizing<Vec<u8>> {
    let host = host_header(addr);
    let mut req = Zeroizing::new(Vec::with_capacity(128));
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

fn read_bounded(reader: &mut dyn Read, max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    let mut raw = Vec::new();
    let limit = max_bytes.saturating_add(1) as u64;
    reader
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|err| map_io_error(&err))?;
    if raw.len() > max_bytes {
        return Err(StatusError::InvalidResponse);
    }
    Ok(raw)
}

fn split_head_body(mut rest: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut head = Vec::new();
    while let Some((&byte, tail)) = rest.split_first() {
        if let Some(body) = rest.strip_prefix(b"\r\n\r\n") {
            return Some((head, body));
        }
        if head.len() >= MAX_HEAD_BYTES {
            return None;
        }
        head.push(byte);
        rest = tail;
    }
    None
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
    let head = std::str::from_utf8(&head_bytes).map_err(|_| StatusError::InvalidResponse)?;
    let (status_line, header_lines) = match head.split_once("\r\n") {
        Some((first, rest)) => (first, Some(rest)),
        None => (head, None),
    };
    let status = parse_status_code(status_line).ok_or(StatusError::InvalidResponse)?;

    let mut www_authenticate: Option<String> = None;
    let mut content_length: Option<usize> = None;
    if let Some(headers) = header_lines {
        for line in headers.split("\r\n") {
            let (name, value) = line.split_once(':').ok_or(StatusError::InvalidResponse)?;
            let name = name.trim();
            let value = value.trim();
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

fn configure_timeouts(stream: &TcpStream, timeout: Duration) -> Result<(), StatusError> {
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|err| map_io_error(&err))
}

fn exchange_http(
    stream: &mut dyn StreamIo, addr: SocketAddr, authorization: Option<&str>,
) -> Result<HttpResponse, StatusError> {
    let request = build_request(addr, authorization);
    stream
        .write_all(&request)
        .map_err(|err| map_io_error(&err))?;
    let raw = read_bounded(stream, MAX_HEAD_BYTES + MAX_BODY_BYTES)?;
    parse_http_response(&raw)
}

fn http_get(
    addr: SocketAddr, authorization: Option<&str>, timeouts: &Timeouts,
) -> Result<HttpResponse, StatusError> {
    let mut stream = TcpStream::connect_timeout(&addr, timeouts.connect)
        .map_err(|err| map_connect_error(&err))?;
    configure_timeouts(&stream, timeouts.io)?;
    exchange_http(&mut stream, addr, authorization)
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
    let trimmed = text.trim();
    if !trimmed.starts_with('{')
        || !trimmed.ends_with('}')
        || trimmed.chars().any(crate::secret::is_unprintable)
    {
        return Err(StatusError::InvalidResponse);
    }
    Ok(trimmed.to_owned())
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
    let second = http_get(target, Some(authorization.as_str()), timeouts)?;
    match second.status {
        200 => validate_status_body(&second.body),
        401 => Err(StatusError::Unauthorized),
        other => Err(StatusError::UnexpectedStatus(other)),
    }
}

/// Query the running service's authenticated `/tethercam/status` endpoint(s) and write the
/// validated JSON payload to `out`.
pub(super) fn query_process(
    process_cfg: &ValidatedProcessConfig, out: &mut dyn Write,
) -> Result<(), Error> {
    query_process_with(process_cfg, out, &DEFAULT_TIMEOUTS, getrandom::fill)
}

fn query_process_with(
    process_cfg: &ValidatedProcessConfig, out: &mut dyn Write, timeouts: &Timeouts,
    fill_entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<(), Error> {
    if let Some(single) = process_cfg.single_slot() {
        let cfg = single.to_runtime_config(process_cfg.log_level());
        let body = query_endpoint_with(
            cfg.onvif_address,
            cfg.onvif_port,
            &cfg.credentials,
            timeouts,
            fill_entropy,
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
            timeouts,
            fill_entropy,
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
mod tests {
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

    fn start_status_server(username: &str, password: &str, json: &str) -> HttpServer {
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

    fn spawn_scripted_server(responses: Vec<Vec<u8>>) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for payload in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0_u8; 2048];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(&payload);
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        (addr, handle)
    }

    fn scripted_query(responses: &[&[u8]], creds: &Credentials) -> Result<String, StatusError> {
        let owned: Vec<Vec<u8>> = responses.iter().map(|r| (*r).to_vec()).collect();
        let (addr, handle) = spawn_scripted_server(owned);
        let res = query_endpoint_with(
            addr.ip(),
            addr.port(),
            creds,
            &DEFAULT_TIMEOUTS,
            getrandom::fill,
        );
        handle.join().unwrap();
        res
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
    fn connect_addr_and_host_header_handle_wildcards_explicit_and_mapped_ipv6() {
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
    fn loopback_auth_connect_timeout_and_entropy_failures_are_sanitized() {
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

        // Zero I/O timeout triggers `configure_timeouts` failure -> `StatusError::Io`.
        let zero_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let zero_addr = zero_listener.local_addr().unwrap();
        let zero_err = http_get(
            zero_addr,
            None,
            &Timeouts {
                connect: Duration::from_secs(1),
                io: Duration::ZERO,
            },
        )
        .err()
        .unwrap();
        assert_eq!(zero_err, StatusError::Io);
        drop(zero_listener);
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

        // Step 1 401 with malformed challenge lacking realm/nonce -> `InvalidResponse`.
        assert_eq!(
            scripted_query(
                &[b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\r\n"],
                &creds,
            ),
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
                    b"HTTP/1.0 200\r\n\r\n{\"state\":\"\x1b[31mred\"}"
                ],
                &creds,
            ),
            Err(StatusError::InvalidResponse)
        );
    }

    #[test]
    fn http_parser_and_body_validator_enforce_bounds_framing_and_safety() {
        // Valid HTTP/1.0 without reason phrase and without headers.
        let ok = parse_http_response(b"HTTP/1.0 200\r\n\r\n{\"ok\":true}").unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.www_authenticate, None);
        assert_eq!(validate_status_body(&ok.body).unwrap(), "{\"ok\":true}");

        // Valid HTTP/1.1 with Content-Length and other ignored headers.
        let ok11 = parse_http_response(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nwww-authenticate: Digest realm=\"r\", nonce=\"n\"\r\n\r\n",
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
            b"HTTP/1.1 200 OK\r\nX-Bad: \xff\r\n\r\n",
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

        // Body validator rejects non-UTF-8, non-JSON, unterminated JSON, and control characters.
        for bad_body in [
            b"\xff\xfe".as_slice(),
            b"[]",
            b"{unclosed",
            b"{\"k\":\"\x1b[31m\"}",
        ] {
            assert_eq!(
                validate_status_body(bad_body),
                Err(StatusError::InvalidResponse)
            );
        }

        // `read_bounded` rejects payloads exceeding `max_bytes`.
        let too_large = vec![b'x'; 16];
        assert_eq!(
            read_bounded(&mut too_large.as_slice(), 8),
            Err(StatusError::InvalidResponse)
        );
    }

    struct FakeIo {
        fail_write: bool,
        read_err: io::ErrorKind,
    }

    impl Read for FakeIo {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(self.read_err))
        }
    }

    impl Write for FakeIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl StreamIo for FakeIo {}

    #[test]
    fn error_mapping_fake_io_and_status_error_traits_are_covered() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 8080));
        let mut write_fail = FakeIo {
            fail_write: true,
            read_err: io::ErrorKind::BrokenPipe,
        };
        write_fail.flush().unwrap();
        assert_eq!(
            exchange_http(&mut write_fail, addr, None).err(),
            Some(StatusError::Io)
        );

        let mut read_timeout = FakeIo {
            fail_write: false,
            read_err: io::ErrorKind::WouldBlock,
        };
        assert_eq!(
            exchange_http(&mut read_timeout, addr, Some("Digest x")).err(),
            Some(StatusError::Timeout)
        );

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
            bytes in proptest::collection::vec(any::<u8>(), 0..512)
        ) {
            let _ = parse_http_response(&bytes);
            let _ = validate_status_body(&bytes);
        }
    }
}
