//! A small, bounded HTTP/1.1 server for the ONVIF endpoints.
//!
//! Deliberately minimal, like the `rtsp` server: blocking `std::net`, one thread per
//! connection with a hard connection cap, per-read timeouts, bounded request line, header
//! block and body, no chunked request bodies, no `Expect`, keep-alive with a request cap.
//!
//! The request parser, [`read_request`], is total over arbitrary bytes.
//!
//! References:
//! - [HTTP/1.1, RFC 9112](https://www.rfc-editor.org/rfc/rfc9112)

use std::cell::Cell;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags};

use crate::MAX_CONFIGURED_DURATION;

use super::service::{OnvifService, ServiceRequest, ServiceResponse};

/// Bounds applied to every connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    /// Maximum bytes of request line plus headers.
    pub max_header_bytes: usize,
    /// Maximum header fields.
    pub max_headers: usize,
    /// Maximum request body bytes.
    pub max_body_bytes: usize,
    /// Maximum simultaneous connections; extras get `503`.
    pub max_connections: usize,
    /// Absolute time a keep-alive connection may sit idle waiting for the next request.
    pub idle_timeout: Duration,
    /// Absolute time to receive the complete request line and headers, from the first byte.
    /// Progress does not extend it.
    pub head_timeout: Duration,
    /// Absolute time to receive the complete body once the head is in.
    pub body_timeout: Duration,
    /// Absolute time to write one complete response.
    pub write_timeout: Duration,
    /// Requests served on one connection before it is closed.
    pub max_requests_per_connection: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_header_bytes: 8 * 1024,
            max_headers: 32,
            max_body_bytes: 64 * 1024,
            max_connections: 16,
            idle_timeout: Duration::from_secs(10),
            head_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(10),
            max_requests_per_connection: 64,
        }
    }
}

/// Why a request could not be read.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HttpError {
    /// The peer closed the connection between requests.
    #[error("connection closed")]
    Closed,
    /// Socket failure or timeout.
    #[error("i/o: {0}")]
    Io(#[from] io::Error),
    /// Request line plus headers too large.
    #[error("header block too large")]
    HeaderTooLarge,
    /// Body larger than the limit.
    #[error("body too large")]
    BodyTooLarge,
    /// Not valid HTTP.
    #[error("malformed request: {0}")]
    Malformed(&'static str),
    /// `Transfer-Encoding` on a request.
    #[error("transfer encoding unsupported")]
    UnsupportedTransferEncoding,
    /// `POST` without `Content-Length`.
    #[error("content length required")]
    LengthRequired,
}

/// Why the server could not start.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ServerError {
    /// Binding or inspecting the listener failed.
    #[error("bind failed: {0}")]
    Bind(#[source] io::Error),
    /// The accept thread could not be spawned.
    #[error("thread spawn failed: {0}")]
    Spawn(#[source] io::Error),
}

impl HttpError {
    fn status(&self) -> u16 {
        match self {
            Self::BodyTooLarge => 413,
            Self::HeaderTooLarge => 431,
            Self::UnsupportedTransferEncoding => 501,
            Self::LengthRequired => 411,
            Self::Closed | Self::Io(_) | Self::Malformed(_) => 400,
        }
    }
}

/// A parsed request.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Method, as sent.
    pub method: String,
    /// Request-target, as sent.
    pub target: String,
    /// Headers with lowercased names, in order.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// Whether the connection may be reused after this request.
    pub keep_alive: bool,
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("contents", &"<redacted>")
            .finish()
    }
}

impl HttpRequest {
    /// Value of the first header with this (lowercase) name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Read one line (without its terminator) charging it against `budget`.
/// `Ok(None)` means clean EOF before any byte.
fn read_line<R: BufRead>(r: &mut R, budget: &mut usize) -> Result<Option<Vec<u8>>, HttpError> {
    let mut line = Vec::new();
    loop {
        let chunk = match r.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if chunk.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(HttpError::Malformed("truncated header"))
            };
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if take > *budget {
            return Err(HttpError::HeaderTooLarge);
        }
        *budget -= take;
        line.extend(chunk.iter().take(take));
        r.consume(take);
        if done {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

/// Read and validate one request. Total: any byte stream yields a request or an error.
///
/// # Errors
///
/// Returns [`HttpError`]; [`HttpError::Closed`] is the clean end of a keep-alive connection.
pub fn read_request<R: BufRead>(r: &mut R, limits: &HttpLimits) -> Result<HttpRequest, HttpError> {
    read_request_phased(r, limits, &mut |_| {})
}

/// Progress points inside [`read_request_phased`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The head is parsed and the body is about to be read.
    Body,
}

/// Like [`read_request`], calling `on_phase` at each transition so a caller can arm a new
/// deadline on the underlying transport.
///
/// # Errors
///
/// As [`read_request`].
pub fn read_request_phased<R: BufRead>(
    r: &mut R, limits: &HttpLimits, on_phase: &mut dyn FnMut(Phase),
) -> Result<HttpRequest, HttpError> {
    let mut budget = limits.max_header_bytes;
    let request_line = read_line(r, &mut budget)?.ok_or(HttpError::Closed)?;
    let request_line =
        String::from_utf8(request_line).map_err(|_| HttpError::Malformed("request line"))?;
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::Malformed("request line"));
    };
    if !crate::secret::is_valid_token(method) {
        return Err(HttpError::Malformed("method"));
    }
    if !target.starts_with('/') || target.chars().any(char::is_control) {
        return Err(HttpError::Malformed("target"));
    }
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(HttpError::Malformed("version")),
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let line = read_line(r, &mut budget)?.ok_or(HttpError::Malformed("truncated header"))?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= limits.max_headers {
            return Err(HttpError::HeaderTooLarge);
        }
        let line = String::from_utf8(line).map_err(|_| HttpError::Malformed("header"))?;
        let (name, value) = line
            .split_once(':')
            .ok_or(HttpError::Malformed("header field"))?;
        if !crate::secret::is_valid_token(name) {
            return Err(HttpError::Malformed("header name"));
        }
        if !crate::secret::is_clean_header_value(value) {
            return Err(HttpError::Malformed("header value"));
        }
        headers.push((
            name.to_ascii_lowercase(),
            value.trim_matches([' ', '\t']).to_owned(),
        ));
    }

    let mut request = HttpRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        body: Vec::new(),
        keep_alive: http11,
    };
    let mut saw_close = false;
    let mut saw_keep_alive = false;
    for (_, value) in request.headers.iter().filter(|(n, _)| n == "connection") {
        for token in value.split(',').map(|tok| tok.trim_matches([' ', '\t'])) {
            if token.eq_ignore_ascii_case("close") {
                saw_close = true;
            } else if token.eq_ignore_ascii_case("keep-alive") {
                saw_keep_alive = true;
            }
        }
    }
    if saw_close {
        request.keep_alive = false;
    } else if saw_keep_alive {
        request.keep_alive = true;
    }
    if request.header("transfer-encoding").is_some() {
        return Err(HttpError::UnsupportedTransferEncoding);
    }

    let mut lengths = request
        .headers
        .iter()
        .filter(|(n, _)| n == "content-length");
    let length = match (lengths.next(), lengths.next()) {
        (None, _) => None,
        (Some((_, v)), None) => Some(
            v.parse::<usize>()
                .ok()
                .filter(|_| v.bytes().all(|b| b.is_ascii_digit()))
                .ok_or(HttpError::Malformed("content-length"))?,
        ),
        (Some(_), Some(_)) => return Err(HttpError::Malformed("duplicate content-length")),
    };
    match length {
        Some(n) if n > limits.max_body_bytes => return Err(HttpError::BodyTooLarge),
        Some(n) => {
            on_phase(Phase::Body);
            let mut body = Vec::new();
            let got = r.take(n as u64).read_to_end(&mut body)?;
            if got != n {
                return Err(HttpError::Malformed("truncated body"));
            }
            request.body = body;
        }
        None if request.method == "POST" => return Err(HttpError::LengthRequired),
        None => {}
    }
    Ok(request)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Service Unavailable",
    }
}

fn format_response_head(resp: &ServiceResponse, keep_alive: bool) -> String {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n",
        resp.status,
        reason(resp.status),
        resp.content_type,
        resp.body.len(),
        if keep_alive { "keep-alive" } else { "close" },
    );
    if let Some(challenge) = &resp.www_authenticate {
        head.push_str("WWW-Authenticate: ");
        head.extend(
            challenge
                .chars()
                .filter(|&c| crate::secret::is_clean_header_char(c)),
        );
        head.push_str("\r\n");
    }
    if let Some(seconds) = resp.retry_after {
        head.push_str("Retry-After: ");
        head.push_str(&seconds.to_string());
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    head
}

/// Serialize a response.
///
/// # Errors
///
/// Returns [`HttpError::Io`] with the underlying write error.
pub fn write_response<W: Write>(
    w: &mut W, resp: &ServiceResponse, keep_alive: bool,
) -> Result<(), HttpError> {
    let head = format_response_head(resp, keep_alive);
    w.write_all(head.as_bytes())?;
    w.write_all(&resp.body)?;
    w.flush()?;
    Ok(())
}

fn error_response(status: u16) -> ServiceResponse {
    ServiceResponse {
        status,
        content_type: "text/plain; charset=utf-8",
        body: Vec::new(),
        www_authenticate: None,
        retry_after: None,
    }
}

/// Decrements the connection counter on drop.
struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A deadline `d` from now, clamped to [`MAX_CONFIGURED_DURATION`].
fn after(d: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(d.min(MAX_CONFIGURED_DURATION))
        .unwrap_or(now)
}

/// Maximum single socket read/write timeout slice so connections notice shutdown promptly.
const STOP_POLL: Duration = Duration::from_millis(250);

/// A socket wrapper enforcing one ABSOLUTE deadline across reads and writes.
///
/// Before every underlying operation the remaining time to the shared deadline is computed
/// from a monotonic clock and installed as the socket timeout, so a peer trickling one byte
/// per read still hits the deadline. Reads and writes cap each socket timeout slice to
/// [`STOP_POLL`] so shutdown wakes idle or stalled sockets promptly without altering the
/// absolute deadline. The deadline is shared (`Rc<Cell>`) with the connection loop, which
/// re-arms it per phase.
struct DeadlineIo<'a> {
    stream: TcpStream,
    deadline: Rc<Cell<Instant>>,
    stop: &'a AtomicBool,
}

impl DeadlineIo<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let left = self
            .deadline
            .get()
            .saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded"))
        } else {
            Ok(left)
        }
    }

    /// Arm a transport timeout capped to `max_slice`, propagating setup failures.
    fn arm_with(
        &self, max_slice: Duration, set_timeout: &mut dyn FnMut(Option<Duration>) -> io::Result<()>,
    ) -> io::Result<()> {
        set_timeout(Some(self.remaining()?.min(max_slice)))
    }
}

fn is_retryable_io(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

impl Read for DeadlineIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "server stopping",
                ));
            }
            self.arm_with(STOP_POLL, &mut |timeout| {
                self.stream.set_read_timeout(timeout)
            })?;
            match self.stream.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) => {
                    if !is_retryable_io(err.kind()) {
                        return Err(err);
                    }
                }
            }
        }
    }
}

impl Write for DeadlineIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            self.arm_with(STOP_POLL, &mut |timeout| {
                self.stream.set_write_timeout(timeout)
            })?;
            match self.stream.write(buf) {
                Ok(n) => return Ok(n),
                Err(err) => {
                    if !is_retryable_io(err.kind()) {
                        return Err(err);
                    }
                    if self.stop.load(Ordering::SeqCst) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "server stopping",
                        ));
                    }
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn serve_connection(
    stream: TcpStream, service: &OnvifService, limits: &HttpLimits, stop: &AtomicBool,
) {
    let local = stream.local_addr();
    let read_half = stream.try_clone();
    serve_connection_prepared(stream, service, limits, stop, &local, read_half);
}

fn serve_connection_prepared(
    stream: TcpStream, service: &OnvifService, limits: &HttpLimits, stop: &AtomicBool,
    local: &io::Result<SocketAddr>, read_half: io::Result<TcpStream>,
) {
    let Ok(local) = local else {
        return;
    };
    let Ok(read_half) = read_half else {
        return;
    };
    let deadline = Rc::new(Cell::new(Instant::now()));
    let mut reader = BufReader::new(DeadlineIo {
        stream: read_half,
        deadline: deadline.clone(),
        stop,
    });
    let mut writer = DeadlineIo {
        stream,
        deadline: deadline.clone(),
        stop,
    };

    for served in 1..=limits.max_requests_per_connection {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // Idle: wait for the first byte of the next request, bounded absolutely.
        deadline.set(after(limits.idle_timeout));
        match reader.fill_buf() {
            Ok(buffered) if !buffered.is_empty() => {}
            _ => return,
        }
        // Head, then body, each with its own absolute deadline.
        deadline.set(after(limits.head_timeout));
        let body_timeout = limits.body_timeout;
        let req = match read_request_phased(&mut reader, limits, &mut |Phase::Body| {
            deadline.set(after(body_timeout));
        }) {
            Ok(req) => req,
            Err(HttpError::Closed | HttpError::Io(_)) => return,
            Err(e) => {
                // Framing is unreliable after a bad request: answer once and close.
                deadline.set(after(limits.write_timeout));
                let _ = write_response(&mut writer, &error_response(e.status()), false);
                return;
            }
        };
        let resp = service.handle(&ServiceRequest {
            method: &req.method,
            target: &req.target,
            authorization: req.header("authorization"),
            body: &req.body,
            local: *local,
        });
        let keep = req.keep_alive
            && served < limits.max_requests_per_connection
            && !stop.load(Ordering::SeqCst);
        deadline.set(after(limits.write_timeout));
        if write_response(&mut writer, &resp, keep).is_err() || !keep {
            return;
        }
    }
}

/// Owned work passed to the OS thread builder.
type ThreadTask = Box<dyn FnOnce() + Send>;

/// Spawn a named server task; keeping the builder here preserves OS spawn errors.
fn spawn_thread(name: &str, task: ThreadTask) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(task)
}

/// Static `503 Service Unavailable` response written best-effort on over-capacity rejection.
const OVER_CAPACITY_RESPONSE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\n\
    Content-Type: text/plain; charset=utf-8\r\n\
    Content-Length: 0\r\n\
    Connection: close\r\n\r\n";

/// Best-effort non-blocking `503` write for a rejected connection so the accept loop never stalls.
fn reject_over_capacity(mut stream: TcpStream) {
    let _ = stream
        .set_nonblocking(true)
        .and_then(|()| stream.write(OVER_CAPACITY_RESPONSE));
}

/// Backoff after a failed `accept()` so a persistent error (e.g. `EMFILE`) cannot busy-spin a core.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Accept connections with bounded admission; failed accepts back off before retrying and failed
/// connection spawns drop their task, releasing both the socket and admission guard.
fn accept_connections(
    incoming: &mut dyn Iterator<Item = io::Result<TcpStream>>, service: &Arc<OnvifService>,
    limits: HttpLimits, stop: &Arc<AtomicBool>, active: &Arc<AtomicUsize>,
    sleep: &mut dyn FnMut(Duration),
    spawn: &mut dyn FnMut(ThreadTask) -> io::Result<JoinHandle<()>>,
) {
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    for stream in incoming {
        tasks.retain(|task| !task.is_finished());
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else {
            sleep(ACCEPT_ERROR_BACKOFF);
            if stop.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        if active.fetch_add(1, Ordering::SeqCst) >= limits.max_connections {
            active.fetch_sub(1, Ordering::SeqCst);
            reject_over_capacity(stream);
            continue;
        }
        let guard = ConnectionGuard(active.clone());
        let (service, stop) = (service.clone(), stop.clone());
        if let Ok(task) = spawn(Box::new(move || {
            let _guard = guard;
            serve_connection(stream, &service, &limits, &stop);
        })) {
            tasks.push(task);
        }
    }
    // No detached connection threads survive shutdown. Their existing absolute I/O deadlines
    // and actor snapshot budgets still apply; shutdown never cancels a PTP operation.
    for task in tasks {
        let _ = task.join();
    }
}

#[cfg(unix)]
fn poll_listener_readable(listener: &TcpListener) -> Result<usize, rustix::io::Errno> {
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    let timeout = crate::onvif::duration_to_timespec(STOP_POLL);
    rustix::event::poll(&mut fds, Some(&timeout))
}

#[cfg(unix)]
fn accept_stream(listener: &TcpListener) -> io::Result<TcpStream> {
    listener.accept().map(|(stream, _)| stream)
}

#[cfg(unix)]
fn set_stream_blocking(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)
}

#[cfg(unix)]
fn is_transient_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[cfg(unix)]
fn poll_accept_next(
    listener: &TcpListener, stop: &AtomicBool,
    poll_once: &mut dyn FnMut(&TcpListener) -> Result<usize, rustix::io::Errno>,
    accept_once: &mut dyn FnMut(&TcpListener) -> io::Result<TcpStream>,
    set_blocking: &mut dyn FnMut(&TcpStream) -> io::Result<()>,
) -> Option<io::Result<TcpStream>> {
    loop {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        match poll_once(listener) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(errno) => return Some(Err(io::Error::from(errno))),
        }
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        match accept_once(listener) {
            Ok(stream) => return Some(set_blocking(&stream).map(|()| stream)),
            Err(err) if is_transient_accept_error(&err) => {}
            Err(err) => return Some(Err(err)),
        }
    }
}

/// Build the self-connect address used to wake the accept loop on shutdown, translating wildcard
/// bindings to loopback while preserving IPv6 `flowinfo` and `scope_id`.
fn wake_addr(local: SocketAddr) -> SocketAddr {
    match local {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            SocketAddr::from((Ipv4Addr::LOCALHOST, v4.port()))
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            SocketAddr::from((Ipv6Addr::LOCALHOST, v6.port()))
        }
        addr => addr,
    }
}

/// A running server. Dropping it stops accepting and joins in-flight connections.
#[derive(Debug)]
pub struct HttpServer {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl HttpServer {
    /// Bind `addr` and start serving. Pass port 0 to let the OS choose; read it back with
    /// [`HttpServer::local_addr`].
    ///
    /// # Errors
    ///
    /// Returns [`ServerError`] when binding or starting the accept thread fails.
    pub fn start(
        addr: SocketAddr, service: Arc<OnvifService>, limits: HttpLimits,
    ) -> Result<Self, ServerError> {
        let listener = TcpListener::bind(addr).map_err(ServerError::Bind)?;
        Self::start_listener(listener, service, limits)
    }

    /// Start serving on an already-bound listener.
    ///
    /// Configures non-blocking mode on Unix (so the accept loop polls with a bounded timeout)
    /// and blocking mode elsewhere, preventing callers handing over a pre-configured socket from
    /// triggering a non-blocking accept spin.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError`] when configuring socket blocking mode, inspecting the listener
    /// address, or starting the accept thread fails.
    pub fn start_listener(
        listener: TcpListener, service: Arc<OnvifService>, limits: HttpLimits,
    ) -> Result<Self, ServerError> {
        Self::start_listener_with(listener, service, limits, TcpListener::set_nonblocking)
    }

    fn start_listener_with(
        listener: TcpListener, service: Arc<OnvifService>, limits: HttpLimits,
        set_nonblocking: fn(&TcpListener, bool) -> io::Result<()>,
    ) -> Result<Self, ServerError> {
        set_nonblocking(&listener, cfg!(unix)).map_err(ServerError::Bind)?;
        let local_addr = listener.local_addr();
        let stop = Arc::new(AtomicBool::new(false));
        let accept_stop = stop.clone();
        Self::start_prepared(
            local_addr,
            stop,
            Box::new(move || {
                let mut sleep = thread::sleep;
                #[cfg(unix)]
                let mut incoming = std::iter::from_fn(|| {
                    poll_accept_next(
                        &listener,
                        &accept_stop,
                        &mut poll_listener_readable,
                        &mut accept_stream,
                        &mut set_stream_blocking,
                    )
                });
                #[cfg(not(unix))]
                let mut incoming = listener.incoming();
                accept_connections(
                    &mut incoming,
                    &service,
                    limits,
                    &accept_stop,
                    &Arc::new(AtomicUsize::new(0)),
                    &mut sleep,
                    &mut |task| spawn_thread("onvif-conn", task),
                );
            }),
            &mut |task| spawn_thread("onvif-accept", task),
        )
    }

    /// Finish listener setup through the same error paths for real and injected OS results.
    fn start_prepared(
        local_addr: io::Result<SocketAddr>, stop: Arc<AtomicBool>, task: ThreadTask,
        spawn: &mut dyn FnMut(ThreadTask) -> io::Result<JoinHandle<()>>,
    ) -> Result<Self, ServerError> {
        let local_addr = local_addr.map_err(ServerError::Bind)?;
        let accept = spawn(task).map_err(ServerError::Spawn)?;
        Ok(Self {
            local_addr,
            stop,
            accept: Some(accept),
        })
    }

    /// The bound address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stop accepting and join the accept thread. Idempotent.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            // Best-effort self-connect to wake the accept loop immediately; on Unix the
            // non-blocking poll timeout also guarantees prompt exit if this fails.
            let target = wake_addr(self.local_addr);
            let timeout = Duration::from_secs(1);
            let _ = TcpStream::connect_timeout(&target, timeout);
            let _ = handle.join();
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    fn spawn_test_connection(task: ThreadTask) -> io::Result<JoinHandle<()>> {
        spawn_thread("synthetic-http-connection", task)
    }

    #[test]
    fn exhausted_accept_iterator_joins_every_spawned_connection() {
        let listener = super::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = super::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        drop(peer);
        let active = super::Arc::new(super::AtomicUsize::new(0));
        let mut sleep = super::thread::sleep;
        super::accept_connections(
            &mut [Ok(stream)].into_iter(),
            &super::Arc::new(service()),
            super::HttpLimits::default(),
            &super::Arc::new(super::AtomicBool::new(false)),
            &active,
            &mut sleep,
            &mut spawn_test_connection,
        );
        assert_eq!(active.load(super::Ordering::SeqCst), 0);
    }
    use super::*;
    use proptest::prelude::*;

    struct TestReader<'a> {
        bytes: &'a [u8],
        fail_when_empty: bool,
        interrupt_once: bool,
    }

    impl Read for TestReader<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.bytes.is_empty() && self.fail_when_empty {
                return Err(io::Error::other("synthetic read failure"));
            }
            self.bytes.read(out)
        }
    }

    impl BufRead for TestReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.interrupt_once {
                self.interrupt_once = false;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if self.bytes.is_empty() && self.fail_when_empty {
                return Err(io::Error::other("synthetic read failure"));
            }
            Ok(self.bytes)
        }
        fn consume(&mut self, amount: usize) {
            self.bytes.consume(amount);
        }
    }

    fn parse(bytes: &[u8]) -> Result<HttpRequest, HttpError> {
        read_request(
            &mut TestReader {
                bytes,
                fail_when_empty: false,
                interrupt_once: false,
            },
            &HttpLimits::default(),
        )
    }

    #[test]
    fn parser_retries_interrupted_fill_buf_and_propagates_io_errors() {
        let mut interrupted = TestReader {
            bytes: b"GET /onvif/device_service HTTP/1.1\r\nHost: 192.0.2.1\r\n\r\n",
            fail_when_empty: false,
            interrupt_once: true,
        };
        let req = read_request(&mut interrupted, &HttpLimits::default()).unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.target, "/onvif/device_service");
        assert!(!interrupted.interrupt_once);

        for bytes in [
            b"GET / HTTP/1.1\r\n".as_slice(),
            b"POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nx".as_slice(),
        ] {
            let mut reader = TestReader {
                bytes,
                fail_when_empty: true,
                interrupt_once: false,
            };
            assert_eq!(
                read_request(&mut reader, &HttpLimits::default())
                    .unwrap_err()
                    .status(),
                400
            );
        }
    }

    fn service() -> OnvifService {
        use crate::onvif::{auth::Credentials, model::example_model, time::ManualClock};
        OnvifService::with_digest_secret(
            example_model(),
            Credentials::new("operator", "synthetic-pass").unwrap(),
            Arc::new(ManualClock::new(0)),
            [9; 32],
        )
    }

    #[test]
    fn socket_setup_failures_and_stopped_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let error = || io::Error::other("synthetic failure");
        let limits = HttpLimits::default();
        let stopped = AtomicBool::new(true);
        serve_connection_prepared(
            socket.try_clone().unwrap(),
            &service(),
            &limits,
            &stopped,
            &Err(error()),
            Ok(socket.try_clone().unwrap()),
        );
        serve_connection_prepared(
            socket.try_clone().unwrap(),
            &service(),
            &limits,
            &stopped,
            &socket.local_addr(),
            Err(error()),
        );
        serve_connection(socket, &service(), &limits, &stopped);
    }

    #[test]
    fn deadline_timeout_setup_propagates_errors_without_extending_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_socket, _) = listener.accept().unwrap();
        let deadline = after(Duration::from_secs(1));
        let stop = AtomicBool::new(false);
        let io = DeadlineIo {
            stream: peer,
            deadline: Rc::new(Cell::new(deadline)),
            stop: &stop,
        };
        let mut calls = 0;
        let error = io
            .arm_with(STOP_POLL, &mut |timeout| {
                calls += 1;
                let remaining = timeout.unwrap();
                assert!(!remaining.is_zero());
                assert!(remaining <= STOP_POLL);
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic timeout setup failure",
                ))
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
        assert_eq!(io.deadline.get(), deadline);
    }

    #[test]
    fn listener_inspection_and_accept_thread_spawn_failures_propagate() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut spawn_calls = 0;
        let mut spawn = |task: ThreadTask| {
            spawn_calls += 1;
            drop(task);
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "synthetic thread limit",
            ))
        };
        let error = HttpServer::start_prepared(
            Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "synthetic listener inspection failure",
            )),
            stop.clone(),
            Box::new(thread::yield_now),
            &mut spawn,
        )
        .unwrap_err();
        assert!(
            matches!(error, ServerError::Bind(ref e) if e.kind() == io::ErrorKind::NotConnected)
        );
        let error = HttpServer::start_prepared(
            Ok("127.0.0.1:0".parse().unwrap()),
            stop,
            Box::new(thread::yield_now),
            &mut spawn,
        )
        .unwrap_err();
        assert!(
            matches!(error, ServerError::Spawn(ref e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        assert_eq!(spawn_calls, 1);
    }

    #[test]
    fn accept_retries_errors_and_failed_connection_spawn_releases_admission() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let calls = Cell::new(0);
        let mut spawn = |task: ThreadTask| {
            calls.set(calls.get() + 1);
            assert_eq!(active.load(Ordering::SeqCst), 1);
            drop(task);
            Err(io::Error::other("synthetic connection spawn failure"))
        };
        let mut noop_sleep = |_: Duration| {};
        accept_connections(
            &mut [
                Err(io::Error::other("synthetic accept failure")),
                Ok(socket),
            ]
            .into_iter(),
            &Arc::new(service()),
            HttpLimits::default(),
            &Arc::new(AtomicBool::new(false)),
            &active,
            &mut noop_sleep,
            &mut spawn,
        );
        let mut rejected = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        rejected
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (socket, _) = listener.accept().unwrap();
        accept_connections(
            &mut [Ok(socket)].into_iter(),
            &Arc::new(service()),
            HttpLimits {
                max_connections: 0,
                ..HttpLimits::default()
            },
            &Arc::new(AtomicBool::new(false)),
            &active,
            &mut noop_sleep,
            &mut spawn,
        );
        let mut response = String::new();
        rejected.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 503 "));
        assert_eq!(calls.get(), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn accept_error_backs_off_before_retrying_and_honors_stop_during_sleep() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer1 = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock1, _) = listener.accept().unwrap();
        let _peer2 = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock2, _) = listener.accept().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let mut items = vec![
            Err(io::Error::other("synthetic emfile 1")),
            Ok(sock1),
            Err(io::Error::other("synthetic emfile 2")),
            Ok(sock2),
        ]
        .into_iter();
        let polls = Cell::new(0usize);
        let mut incoming = std::iter::from_fn(|| {
            polls.set(polls.get() + 1);
            items.next()
        });
        let mut recorded = Vec::new();
        let spawned = Cell::new(0usize);
        accept_connections(
            &mut incoming,
            &Arc::new(service()),
            HttpLimits::default(),
            &stop,
            &active,
            &mut |d| {
                recorded.push(d);
                if recorded.len() == 2 {
                    stop.store(true, Ordering::SeqCst);
                }
            },
            &mut |task| {
                spawned.set(spawned.get() + 1);
                drop(task);
                Err(io::Error::other("synthetic stop after counting"))
            },
        );
        assert_eq!(recorded, vec![ACCEPT_ERROR_BACKOFF, ACCEPT_ERROR_BACKOFF]);
        assert_eq!(polls.get(), 3);
        assert_eq!(spawned.get(), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn over_capacity_returns_503_without_stalling_shutdown() {
        let limits = HttpLimits {
            max_connections: 1,
            idle_timeout: Duration::from_secs(2),
            head_timeout: Duration::from_secs(2),
            body_timeout: Duration::from_secs(2),
            write_timeout: Duration::from_secs(10),
            ..HttpLimits::default()
        };
        let mut server =
            HttpServer::start("127.0.0.1:0".parse().unwrap(), Arc::new(service()), limits).unwrap();
        let addr = server.local_addr();

        // Hold the sole connection slot open via HTTP/1.1 keep-alive.
        let mut holder = TcpStream::connect(addr).unwrap();
        holder
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        holder
            .write_all(b"GET /missing HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut head = [0_u8; 13];
        holder.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"HTTP/1.1 404 ");

        // Connect an unreading peer before `extra`: reading `extra`'s 503 proves the
        // single-threaded accept loop already rejected `_unreading` without stalling.
        let _unreading = TcpStream::connect(addr).unwrap();
        let mut extra = TcpStream::connect(addr).unwrap();
        extra
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut response = String::new();
        extra.read_to_string(&mut response).unwrap();
        assert_eq!(response, format_response_head(&error_response(503), false));

        drop(holder);
        let started = Instant::now();
        server.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn reject_over_capacity_does_not_block_on_full_send_buffer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server_side, _) = listener.accept().unwrap();
        let buf = vec![0_u8; 64 * 1024];
        server_side.set_nonblocking(true).unwrap();
        while server_side.write(&buf).is_ok() {}
        server_side.set_nonblocking(false).unwrap();
        server_side
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let started = Instant::now();
        reject_over_capacity(server_side);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn deadline_reader_and_writer_failures_are_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        let deadline = Rc::new(Cell::new(after(Duration::from_millis(50))));
        let stop = AtomicBool::new(false);
        let mut reader = BufReader::new(DeadlineIo {
            stream: socket.try_clone().unwrap(),
            deadline: deadline.clone(),
            stop: &stop,
        });
        peer.write_all(b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nx")
            .unwrap();
        assert!(read_request_phased(&mut reader, &HttpLimits::default(), &mut |_| {}).is_err());
        deadline.set(Instant::now());
        let mut writer = DeadlineIo {
            stream: socket,
            deadline,
            stop: &stop,
        };
        assert!(write_response(&mut writer, &error_response(500), false).is_err());
    }

    #[test]
    fn connection_pipeline_body_deadline_and_write_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        for (request, zero_write, responses) in [
            (
                b"GET /unknown HTTP/1.1\r\nContent-Length: 1\r\n\r\nxGET /unknown HTTP/1.1\r\n\r\n"
                    .as_slice(),
                false,
                2,
            ),
            (b"GET /unknown HTTP/1.1\r\n\r\n".as_slice(), true, 0),
            (b"GET /unknown HTTP/1.1\r\n".as_slice(), false, 0),
            (b"".as_slice(), false, 0),
        ] {
            let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let (socket, _) = listener.accept().unwrap();
            peer.write_all(request).unwrap();
            if request.is_empty() {
                peer.shutdown(std::net::Shutdown::Write).unwrap();
            }
            let limits = HttpLimits {
                max_requests_per_connection: 2,
                head_timeout: Duration::from_millis(50),
                write_timeout: if zero_write {
                    Duration::ZERO
                } else {
                    Duration::from_secs(1)
                },
                ..HttpLimits::default()
            };
            serve_connection(socket, &service(), &limits, &AtomicBool::new(false));
            let mut response = String::new();
            peer.read_to_string(&mut response).unwrap();
            assert_eq!(response.matches("HTTP/1.1 404 ").count(), responses);
        }
    }

    #[test]
    fn loopback_server_handles_success_and_framing_errors() {
        let limits = HttpLimits {
            max_header_bytes: 100,
            idle_timeout: Duration::from_millis(100),
            head_timeout: Duration::from_millis(100),
            body_timeout: Duration::from_millis(100),
            ..HttpLimits::default()
        };
        let mut server =
            HttpServer::start("127.0.0.1:0".parse().unwrap(), Arc::new(service()), limits).unwrap();
        for (request, status) in [
            (
                b"GET /unknown HTTP/1.1\r\nConnection: close\r\n\r\n".as_slice(),
                "404",
            ),
            (b"POST / HTTP/1.1\r\n\r\n".as_slice(), "411"),
            (b"GET / HTTP/1.1\r\nInvalid\r\n\r\n".as_slice(), "400"),
            (
                b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(),
                "501",
            ),
        ] {
            let mut peer = TcpStream::connect(server.local_addr()).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            peer.write_all(request).unwrap();
            let mut response = String::new();
            peer.read_to_string(&mut response).unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
        }
        server.shutdown();
    }

    #[test]
    fn shutdown_wakes_wildcard_listeners() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(
            HttpServer::start(
                occupied.local_addr().unwrap(),
                Arc::new(service()),
                HttpLimits::default()
            )
            .is_err()
        );
        let mut ipv4 = HttpServer::start(
            "0.0.0.0:0".parse().unwrap(),
            Arc::new(service()),
            HttpLimits::default(),
        )
        .unwrap();
        ipv4.shutdown();

        shutdown_ipv6(HttpServer::start(
            "[::]:0".parse().unwrap(),
            Arc::new(service()),
            HttpLimits::default(),
        ));
    }

    /// Only explicit address-family unavailability may skip the IPv6 environment check.
    fn ipv6_unavailable(error: &io::Error) -> bool {
        // Rust does not give EAFNOSUPPORT a distinct stable ErrorKind. Only interpret
        // a raw code on the platform that defines it, never another OS's errno table.
        error.kind() == io::ErrorKind::Unsupported
            || error
                .raw_os_error()
                .is_some_and(|code| Some(code) == FAMILY_UNAVAILABLE_CODE)
    }

    const FAMILY_UNAVAILABLE_CODE: Option<i32> = {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            Some(97)
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            Some(47)
        }
        #[cfg(windows)]
        {
            Some(10047)
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
            windows
        )))]
        {
            None
        }
    };

    fn shutdown_ipv6(result: Result<HttpServer, ServerError>) {
        match result {
            Ok(mut ipv6) => ipv6.shutdown(),
            Err(error) => assert!(
                matches!(error, ServerError::Bind(ref e) if ipv6_unavailable(e)),
                "unexpected IPv6 startup failure: {error}"
            ),
        }
    }

    #[test]
    fn ipv6_skip_is_limited_to_unsupported_address_families() {
        shutdown_ipv6(Err(ServerError::Bind(io::Error::new(
            io::ErrorKind::Unsupported,
            "synthetic unsupported family",
        ))));
        assert!(
            FAMILY_UNAVAILABLE_CODE
                .is_none_or(|code| { ipv6_unavailable(&io::Error::from_raw_os_error(code)) })
        );
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::AddrInUse,
            io::ErrorKind::AddrNotAvailable,
            io::ErrorKind::Other,
        ] {
            assert!(!ipv6_unavailable(&io::Error::new(
                kind,
                "synthetic non-family error"
            )));
        }
    }

    #[test]
    fn status_codes_and_reasons_cover_all_responses() {
        assert_eq!(HttpError::HeaderTooLarge.status(), 431);
        for (status, text) in [
            (405, "Method Not Allowed"),
            (411, "Length Required"),
            (431, "Request Header Fields Too Large"),
            (500, "Internal Server Error"),
            (501, "Not Implemented"),
        ] {
            assert_eq!(reason(status), text);
        }
    }

    #[test]
    fn malformed_headers_and_connection_tokens() {
        for bytes in [
            b"GET / HTTP/1.1\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nTruncated".as_slice(),
            b"GET / HTTP/1.1\r\nX: \xff\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nX: a\rb\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nX: a\0b\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nX: a\x07b\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nX: a\x7fb\r\n\r\n".as_slice(),
            "GET / HTTP/1.1\r\nX: a\u{0085}b\r\n\r\n".as_bytes(),
            "GET /\u{0085} HTTP/1.1\r\n\r\n".as_bytes(),
        ] {
            assert!(parse(bytes).is_err(), "{bytes:?}");
        }
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\nX:\ta\tb\t\r\n\r\n")
                .unwrap()
                .header("x"),
            Some("a\tb")
        );
        assert!(parse(b"GET / HTTP/1.1\n\n").unwrap().keep_alive);
        assert!(parse(b"\xff / HTTP/1.1\r\n\r\n").is_err());
        assert!(
            parse(b"GET / HTTP/1.1\r\nConnection: upgrade\r\n\r\n")
                .unwrap()
                .keep_alive
        );
    }

    #[test]
    fn parsed_requests_redact_debug() {
        let request = parse(b"POST / HTTP/1.1\r\nAuthorization: synthetic-secret\r\nContent-Length: 16\r\n\r\nsynthetic-secret").unwrap();
        let service = ServiceRequest {
            method: &request.method,
            target: &request.target,
            authorization: request.header("authorization"),
            body: &request.body,
            local: "192.0.2.1:80".parse().unwrap(),
        };
        let body_debug = format!("{:?}", &request.body[..4]);
        let body_prefix = body_debug.trim_end_matches(']');
        assert_eq!(body_prefix, "[115, 121, 110, 116");
        for shown in [format!("{request:?}"), format!("{service:?}")] {
            assert!(shown.contains("<redacted>"));
            assert!(!shown.contains("synthetic-secret"));
            assert!(!shown.contains(body_prefix));
            assert!(!shown.contains("body: ["));
        }
    }

    #[test]
    fn parses_post_with_body() {
        let r = parse(b"POST /onvif/device_service HTTP/1.1\r\nHost: 192.0.2.1\r\nContent-Length: 3\r\n\r\nabc")
            .unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.target, "/onvif/device_service");
        assert_eq!(r.body, b"abc");
        assert_eq!(r.header("host"), Some("192.0.2.1"));
        assert!(r.keep_alive);
    }

    #[test]
    fn connection_semantics() {
        assert!(!parse(b"GET / HTTP/1.0\r\n\r\n").unwrap().keep_alive);
        assert!(
            parse(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
                .unwrap()
                .keep_alive
        );
        assert!(
            parse(b"GET / HTTP/1.0\r\nConnection: upgrade\r\nConnection: Keep-Alive\r\n\r\n")
                .unwrap()
                .keep_alive
        );
        for close_req in [
            b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nConnection: keep-alive\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nConnection: close\r\nConnection: keep-alive\r\n\r\n",
            b"GET / HTTP/1.0\r\nConnection: keep-alive\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.0\r\nConnection: close\r\nConnection: keep-alive\r\n\r\n",
            b"GET / HTTP/1.1\r\nConnection: keep-alive, close\r\n\r\n",
            b"GET / HTTP/1.0\r\nConnection: Keep-Alive, CLOSE\r\n\r\n",
            b"GET / HTTP/1.1\r\nConnection: KEEP-ALIVE\r\nConnection: Close\r\n\r\n",
        ] {
            assert!(!parse(close_req).unwrap().keep_alive, "{close_req:?}");
        }
        assert!(
            parse("GET / HTTP/1.1\r\nConnection: \u{00a0}close\u{00a0}\r\n\r\n".as_bytes())
                .unwrap()
                .keep_alive
        );
    }

    #[test]
    fn rejects_bad_requests() {
        let cases: &[(&[u8], u16)] = &[
            (b"GET / HTTP/2\r\n\r\n", 400),
            (b"GET /\r\n\r\n", 400),
            (b"GET http://x/ HTTP/1.1\r\n\r\n", 400),
            (b"G@T / HTTP/1.1\r\n\r\n", 400),
            (b"GET / HTTP/1.1\r\nbad header\r\n\r\n", 400),
            (b"GET / HTTP/1.1\r\n x: y\r\n\r\n", 400),
            (b"POST / HTTP/1.1\r\n\r\n", 411),
            (
                b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                501,
            ),
            (
                b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx",
                400,
            ),
            (b"POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n", 400),
            (b"POST / HTTP/1.1\r\nContent-Length: 999999\r\n\r\n", 413),
            (b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab", 400),
        ];
        for (bytes, status) in cases {
            let err = parse(bytes).unwrap_err();
            assert_eq!(err.status(), *status);
        }
    }

    #[test]
    fn bounds_header_block() {
        let mut big = b"GET / HTTP/1.1\r\n".to_vec();
        big.extend(format!("X: {}\r\n\r\n", "a".repeat(9000)).bytes());
        assert_eq!(parse(&big).unwrap_err().status(), 431);
        let mut many = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..40 {
            many.extend(format!("X{i}: v\r\n").bytes());
        }
        many.extend(b"\r\n");
        assert_eq!(parse(&many).unwrap_err().status(), 431);
        // A single endless line without a newline is bounded too.
        assert_eq!(parse(&vec![b'a'; 100_000]).unwrap_err().status(), 431);
    }

    #[test]
    fn deadline_io_times_out_reads_and_writes_once_expired() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let stop = AtomicBool::new(false);
        let mut io = DeadlineIo {
            stream: client,
            deadline: Rc::new(Cell::new(Instant::now())),
            stop: &stop,
        };
        let mut buf = [0_u8; 1];
        assert_eq!(
            io.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(io.write(b"x").unwrap_err().kind(), io::ErrorKind::TimedOut);
        io.deadline.set(Instant::now() + Duration::from_millis(50));
        let started = Instant::now();
        // Nothing is ever sent: the read must give up at the deadline, not block.
        assert_eq!(
            io.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        // Non-timeout socket errors propagate immediately rather than retrying.
        let peer_reset = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_reset, _) = listener.accept().unwrap();
        socket2::SockRef::from(&server_reset)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(server_reset);
        let mut reset_io = DeadlineIo {
            stream: peer_reset,
            deadline: Rc::new(Cell::new(after(Duration::from_secs(2)))),
            stop: &stop,
        };
        assert_eq!(
            reset_io.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
        let write_err = reset_io.write(b"x").unwrap_err();
        assert!(!matches!(
            write_err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));

        // Stalled writes honour the absolute write deadline when stop == false, and abort
        // promptly after STOP_POLL once stop == true while responsive writes still succeed.
        let writer_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (writer_server, _) = listener.accept().unwrap();
        socket2::SockRef::from(&writer_client)
            .set_send_buffer_size(4096)
            .unwrap();
        socket2::SockRef::from(&writer_server)
            .set_recv_buffer_size(4096)
            .unwrap();
        let chunk = vec![0_u8; 64 * 1024];
        writer_client.set_nonblocking(true).unwrap();
        let mut filler = writer_client.try_clone().unwrap();
        while filler.write(&chunk).is_ok() {}
        writer_client.set_nonblocking(false).unwrap();
        let mut stalled_io = DeadlineIo {
            stream: writer_client,
            deadline: Rc::new(Cell::new(after(Duration::from_millis(50)))),
            stop: &stop,
        };
        let started = Instant::now();
        assert_eq!(
            stalled_io.write(&chunk).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        // Once stop is signaled, reads abort immediately, stalled writes abort after STOP_POLL,
        // and responsive peers can still receive a final reply.
        stop.store(true, Ordering::SeqCst);
        io.deadline.set(after(Duration::from_secs(10)));
        assert_eq!(
            io.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        stalled_io.deadline.set(after(Duration::from_secs(10)));
        let started = Instant::now();
        assert_eq!(
            stalled_io.write(&chunk).unwrap_err().kind(),
            io::ErrorKind::ConnectionAborted
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(writer_server);
        assert_eq!(io.write(b"x").unwrap(), 1);
    }

    #[derive(Debug)]
    struct LargeStatus(std::sync::Mutex<std::sync::mpsc::SyncSender<()>>);

    impl crate::onvif::service::StatusSource for LargeStatus {
        fn status_json(&self) -> String {
            let _ = self.0.lock().unwrap().send(());
            "x".repeat(4 * 1024 * 1024)
        }
    }

    #[test]
    fn shutdown_unblocks_stalled_response_writer_promptly() {
        use crate::onvif::auth::digest::DigestAuth;
        use crate::onvif::media::STATUS_PATH;

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let svc = service().with_status_source(Arc::new(LargeStatus(std::sync::Mutex::new(tx))));
        let limits = HttpLimits {
            write_timeout: Duration::from_secs(10),
            ..HttpLimits::default()
        };
        let mut server =
            HttpServer::start("127.0.0.1:0".parse().unwrap(), Arc::new(svc), limits).unwrap();
        let addr = server.local_addr();

        let mut probe = TcpStream::connect(addr).unwrap();
        probe
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let probe_req =
            format!("GET {STATUS_PATH} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        probe.write_all(probe_req.as_bytes()).unwrap();
        let mut response = String::new();
        probe.read_to_string(&mut response).unwrap();
        let challenge = response
            .lines()
            .find_map(|line| line.strip_prefix("WWW-Authenticate: "))
            .unwrap();
        let auth = DigestAuth::client_response(
            "operator",
            "synthetic-pass",
            "GET",
            STATUS_PATH,
            challenge,
            1,
            "synthetic-client",
        )
        .unwrap();

        let mut stalled = TcpStream::connect(addr).unwrap();
        socket2::SockRef::from(&stalled)
            .set_recv_buffer_size(4096)
            .unwrap();
        let request = format!(
            "GET {STATUS_PATH} HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: {auth}\r\nConnection: close\r\n\r\n"
        );
        stalled.write_all(request.as_bytes()).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let started = Instant::now();
        server.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(stalled);
    }

    #[test]
    fn shutdown_closes_idle_keep_alive_promptly_while_idle_timeout_still_expires() {
        let limits = HttpLimits {
            idle_timeout: Duration::from_secs(10),
            ..HttpLimits::default()
        };
        let mut server =
            HttpServer::start("127.0.0.1:0".parse().unwrap(), Arc::new(service()), limits).unwrap();
        let mut client = TcpStream::connect(server.local_addr()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"GET /missing HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let expected_head = format_response_head(&error_response(404), true);
        let mut head = vec![0_u8; expected_head.len()];
        client.read_exact(&mut head).unwrap();
        assert_eq!(head, expected_head.as_bytes());

        // Keep the idle keep-alive socket open across shutdown; it must not wait for the 10s
        // idle timeout.
        let started = Instant::now();
        server.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(client.read(&mut [0_u8; 1]).unwrap(), 0);

        // Genuine idle timeout expiry still closes idle keep-alive clients when stop == false.
        let short_limits = HttpLimits {
            idle_timeout: Duration::from_millis(80),
            ..HttpLimits::default()
        };
        let mut server = HttpServer::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(service()),
            short_limits,
        )
        .unwrap();
        let mut idle_client = TcpStream::connect(server.local_addr()).unwrap();
        idle_client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        idle_client
            .write_all(b"GET /missing HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        idle_client.read_exact(&mut head).unwrap();
        assert_eq!(head, expected_head.as_bytes());
        let idle_started = Instant::now();
        assert_eq!(idle_client.read(&mut [0_u8; 1]).unwrap(), 0);
        assert!(idle_started.elapsed() < Duration::from_secs(2));
        server.shutdown();
    }

    #[test]
    fn clean_eof_is_closed() {
        assert_eq!(
            parse(b"").unwrap_err().to_string(),
            HttpError::Closed.to_string()
        );
    }

    struct ControlledWriter {
        bytes: Vec<u8>,
        fail: usize,
        calls: usize,
    }

    impl Write for ControlledWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls == self.fail {
                return Err(io::Error::other("synthetic write failure"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.calls += 1;
            if self.calls == self.fail {
                return Err(io::Error::other("synthetic flush failure"));
            }
            Ok(())
        }
    }

    #[test]
    fn response_io_errors_and_all_status_reasons() {
        for fail in 0..=3 {
            let mut writer = ControlledWriter {
                bytes: vec![],
                fail,
                calls: 0,
            };
            let response = ServiceResponse {
                status: 200,
                content_type: "text/plain",
                body: vec![1],
                www_authenticate: None,
                retry_after: None,
            };
            assert_eq!(
                write_response(&mut writer, &response, false).is_ok(),
                fail == 0
            );
        }
        for status in [200, 400, 401, 404, 405, 411, 413, 431, 500, 501, 503] {
            for keep in [false, true] {
                let mut writer = ControlledWriter {
                    bytes: vec![],
                    fail: 0,
                    calls: 0,
                };
                let mut response = error_response(status);
                response.www_authenticate = Some("synthetic".into());
                write_response(&mut writer, &response, keep).unwrap();
                assert!(
                    String::from_utf8(writer.bytes)
                        .unwrap()
                        .contains(reason(status))
                );
            }
        }
    }

    #[test]
    fn writes_challenge_and_retry_after() {
        let resp = ServiceResponse {
            status: 401,
            content_type: "text/plain",
            body: b"x".to_vec(),
            www_authenticate: Some("Digest realm=\"r\"".into()),
            retry_after: None,
        };
        let mut out = Vec::new();
        write_response(&mut out, &resp, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(text.contains("WWW-Authenticate: Digest realm=\"r\"\r\n"));
        assert!(!text.contains("Retry-After:"));
        assert!(text.contains("Connection: close"));
        assert!(text.ends_with("\r\n\r\nx"));

        let injected = ServiceResponse {
            status: 401,
            content_type: "text/plain",
            body: Vec::new(),
            www_authenticate: Some("Digest\trealm=\"r\"\r\nX-Injected: 1\0\x7f\u{0085}".into()),
            retry_after: None,
        };
        let head = format_response_head(&injected, false);
        assert!(head.contains("WWW-Authenticate: Digest\trealm=\"r\"X-Injected: 1\r\n"));
        assert!(!head.contains("\r\nX-Injected"));

        let busy = ServiceResponse {
            status: 503,
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
            www_authenticate: None,
            retry_after: Some(3),
        };
        let mut out = Vec::new();
        write_response(&mut out, &busy, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(text.contains("Retry-After: 3\r\n"));
        assert!(text.contains("Connection: keep-alive\r\n"));
    }

    #[test]
    fn start_listener_reuses_prebound_socket_and_propagates_mode_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let expected = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut server =
            HttpServer::start_listener(listener, Arc::new(service()), HttpLimits::default())
                .unwrap();
        assert_eq!(server.local_addr(), expected);
        let mut client = TcpStream::connect(expected).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(b"GET /missing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 404 "), "{resp}");
        server.shutdown();

        let failing = TcpListener::bind("127.0.0.1:0").unwrap();
        let err = HttpServer::start_listener_with(
            failing,
            Arc::new(service()),
            HttpLimits::default(),
            |_, _| Err(io::Error::other("synthetic blocking mode failure")),
        )
        .unwrap_err();
        assert!(matches!(err, ServerError::Bind(_)));
    }

    #[test]
    fn wake_addr_translates_wildcards_and_preserves_ipv6_scope_id() {
        assert_eq!(
            wake_addr("0.0.0.0:8080".parse().unwrap()),
            "127.0.0.1:8080".parse().unwrap()
        );
        assert_eq!(
            wake_addr("192.0.2.10:8080".parse().unwrap()),
            "192.0.2.10:8080".parse().unwrap()
        );
        assert_eq!(
            wake_addr("[::]:8080".parse().unwrap()),
            "[::1]:8080".parse().unwrap()
        );
        let link_local = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            8080,
            0x1234,
            7,
        ));
        assert_eq!(wake_addr(link_local), link_local);
    }

    #[test]
    fn accept_connections_exits_when_stop_is_already_set() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(true));
        let mut sleep = thread::sleep;
        accept_connections(
            &mut [Ok(stream)].into_iter(),
            &Arc::new(service()),
            HttpLimits::default(),
            &stop,
            &active,
            &mut sleep,
            &mut spawn_test_connection,
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn poll_accept_exits_on_stop_via_poll_timeout_without_self_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let bg_stop = stop.clone();
        let polls = Arc::new(AtomicUsize::new(0));
        let bg_polls = polls.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            poll_accept_next(
                &listener,
                &bg_stop,
                &mut |sock| {
                    bg_polls.fetch_add(1, Ordering::SeqCst);
                    let _ = tx.try_send(());
                    poll_listener_readable(sock)
                },
                &mut accept_stream,
                &mut set_stream_blocking,
            )
        });
        rx.recv().unwrap();
        let started = Instant::now();
        stop.store(true, Ordering::SeqCst);
        assert!(handle.join().unwrap().is_none());
        assert!(polls.load(Ordering::SeqCst) >= 1);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn poll_accept_retries_eintr_wouldblock_interrupted_and_propagates_errors() {
        use std::collections::VecDeque;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _peer1 = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock1, _) = listener.accept().unwrap();
        let _peer2 = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock2, _) = listener.accept().unwrap();
        let stop = AtomicBool::new(false);

        // Retry EINTR and idle poll timeouts plus WouldBlock and Interrupted from accept.
        let mut polls = VecDeque::from([Err(rustix::io::Errno::INTR), Ok(0), Ok(1), Ok(1), Ok(1)]);
        let mut accepts = VecDeque::from([
            Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Ok(sock1),
        ]);
        let mut blocking_calls = 0usize;
        let accepted = poll_accept_next(
            &listener,
            &stop,
            &mut |_| polls.pop_front().unwrap(),
            &mut |_| accepts.pop_front().unwrap(),
            &mut |s| {
                blocking_calls += 1;
                set_stream_blocking(s)
            },
        )
        .unwrap();
        assert!(accepted.is_ok());
        assert_eq!(blocking_calls, 1);
        assert!(polls.is_empty());
        assert!(accepts.is_empty());

        // Non-EINTR poll failure propagates as an I/O error.
        let err = poll_accept_next(
            &listener,
            &stop,
            &mut |_| Err(rustix::io::Errno::NOMEM),
            &mut accept_stream,
            &mut set_stream_blocking,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::NOMEM.raw_os_error())
        );

        // Non-transient accept failure propagates as an I/O error.
        let err = poll_accept_next(
            &listener,
            &stop,
            &mut |_| Ok(1),
            &mut |_| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            &mut set_stream_blocking,
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Restoring blocking mode on an accepted stream propagates failures cleanly.
        let mut one_sock = Some(sock2);
        let err = poll_accept_next(
            &listener,
            &stop,
            &mut |_| Ok(1),
            &mut |_| Ok(one_sock.take().unwrap()),
            &mut |_| Err(io::Error::other("synthetic set_nonblocking failure")),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);

        // Stop signalled during poll readiness exits without calling accept.
        let result = poll_accept_next(
            &listener,
            &stop,
            &mut |_| {
                stop.store(true, Ordering::SeqCst);
                Ok(1)
            },
            &mut accept_stream,
            &mut set_stream_blocking,
        );
        assert!(result.is_none());
    }

    proptest! {
        #[test]
        fn read_request_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..1024)) {
            let _ = parse(&bytes);
        }

        #[test]
        fn read_request_never_panics_on_header_shaped_input(
            s in "[A-Za-z/ :.0-9\\r\\n-]{0,300}"
        ) {
            let _ = parse(s.as_bytes());
        }
    }
}
