//! One RTSP control connection: request loop, session state and media delivery.
//!
//! A connection owns at most one session. Closing the connection, for any reason, drops the
//! session, which releases its slot, its UDP sockets and its fan-out subscription.
//!
//! References:
//! - [RFC 2326 sections 10 (methods), 12.37 (`Session`), 12.39 (`Transport`)](https://www.rfc-editor.org/rfc/rfc2326)
//! - [RFC 3550 section 6.4.1 (sender reports)](https://www.rfc-editor.org/rfc/rfc3550)

use std::future::{Future, pending};
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{OwnedSemaphorePermit, watch};
use tokio::time::sleep_until;

use super::digest::AuthOutcome;
use super::message::{Incoming, Method, Request, Response, encode_interleaved, parse_incoming};
use super::rtcp::{RtpHeader, SenderInfo, ntp_timestamp, write_sender_report};
use super::server::{Shared, Streams};
use super::setup::{TransportSpec, format_transport, parse_transport};
use super::source::{Fanout, MediaSource, Packet, Subscription};
use crate::secret::hex_lower;

#[derive(Debug, thiserror::Error)]
#[error("RTSP connection I/O: {0}")]
struct ConnectionError(#[from] io::Error);

type ConnectionResult<T> = Result<T, ConnectionError>;

const PUBLIC_METHODS: &str = "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER";
/// Attempts at finding a free even/odd UDP port pair when the OS chooses.
const EPHEMERAL_PAIR_ATTEMPTS: usize = 32;
/// Consecutive unauthenticated `401` challenges allowed on one connection before closing it.
const MAX_UNAUTHENTICATED_CHALLENGES: u32 = 16;

struct UdpPair {
    rtp: UdpSocket,
    rtcp: UdpSocket,
    server_ports: (u16, u16),
    media_dest: SocketAddr,
    control_dest: SocketAddr,
    rtcp_buf: [u8; 1500],
}

struct SendStats {
    ssrc: u32,
    last_timestamp: u32,
    last_at: Instant,
    packets: u32,
    octets: u32,
}

struct Playing<S: MediaSource> {
    subscription: Subscription<S>,
    /// `None` until the first packet is delivered.
    stats: Option<SendStats>,
    next_report: tokio::time::Instant,
}

struct Session<S: MediaSource> {
    id: String,
    mount: String,
    control: String,
    clock_rate: u32,
    fanout: Arc<Fanout<S>>,
    spec: TransportSpec,
    udp: Option<UdpPair>,
    playing: Option<Playing<S>>,
    _permit: OwnedSemaphorePermit,
}

enum Event {
    Packet(Packet),
    RtcpKeepalive,
    RtcpIgnored,
    Closed,
}

pub(crate) struct Connection<S: MediaSource> {
    /// Binds Digest nonces to this connection.
    id: u64,
    stream: TcpStream,
    peer: SocketAddr,
    local: SocketAddr,
    shared: Arc<Shared<S>>,
    stop: watch::Receiver<bool>,
    format_gen: watch::Receiver<u64>,
    /// Format generation active when this connection first negotiated SDP or a session.
    negotiated_gen: Option<u64>,
    buf: Vec<u8>,
    out: Vec<u8>,
    session: Option<Session<S>>,
    last_activity: tokio::time::Instant,
    auth_failures: u32,
    unauthenticated_challenges: u32,
    /// Shared entropy seam for nonce challenges and session identifiers.
    fill_random: fn(&mut [u8]) -> Result<(), getrandom::Error>,
}

impl<S: MediaSource> Connection<S> {
    pub(crate) fn new(
        stream: TcpStream, peer: SocketAddr, local: SocketAddr, shared: Arc<Shared<S>>,
        stop: watch::Receiver<bool>,
    ) -> Self {
        let format_gen = shared.format_gen.subscribe();
        Self {
            id: shared
                .next_connection
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            stream,
            peer: canonical_socket_addr(peer),
            local: canonical_socket_addr(local),
            shared,
            stop,
            format_gen,
            negotiated_gen: None,
            buf: Vec::new(),
            out: Vec::new(),
            session: None,
            last_activity: tokio::time::Instant::now(),
            auth_failures: 0,
            unauthenticated_challenges: 0,
            fill_random: getrandom::fill,
        }
    }

    fn format_superseded(&self) -> bool {
        self.negotiated_gen
            .is_some_and(|generation| generation != *self.format_gen.borrow())
    }

    fn note_format_gen(&mut self) {
        if self.negotiated_gen.is_none() {
            self.negotiated_gen = Some(*self.format_gen.borrow_and_update());
        }
    }

    /// Serve until the peer leaves, misbehaves, times out or the server stops.
    pub(crate) async fn run(mut self) {
        // An I/O error just means the peer is gone; either way the session is dropped.
        let _ = self.drive().await;
    }

    fn touch(&mut self) {
        self.last_activity = tokio::time::Instant::now();
    }

    fn deadline(&self) -> tokio::time::Instant {
        let config = &self.shared.config;
        let silence = if self.session.is_some() {
            config.session_timeout
        } else {
            config.idle_timeout
        };
        self.last_activity + silence
    }

    fn next_report(&self) -> Option<tokio::time::Instant> {
        self.session
            .as_ref()
            .and_then(|s| s.playing.as_ref())
            .filter(|p| p.stats.is_some())
            .map(|p| p.next_report)
    }

    async fn drive(&mut self) -> ConnectionResult<()> {
        let mut armed_deadline = self.deadline();
        let deadline_sleep = sleep_until(armed_deadline);
        tokio::pin!(deadline_sleep);
        let mut armed_report = self.next_report();
        let report_sleep = sleep_until(armed_report.unwrap_or(armed_deadline));
        tokio::pin!(report_sleep);
        loop {
            loop {
                if *self.stop.borrow() || self.format_superseded() {
                    return Ok(());
                }
                match parse_incoming(&self.buf, &self.shared.config.limits) {
                    Ok(None) => break,
                    Ok(Some((message, used))) => {
                        self.buf.drain(..used);
                        if !self.handle(message).await? {
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        let reply =
                            Response::new(error.status()).with_header("Connection", "close");
                        return self.send(&reply, None).await;
                    }
                }
            }
            let deadline = self.deadline();
            if deadline != armed_deadline {
                deadline_sleep.as_mut().reset(deadline);
                armed_deadline = deadline;
            }
            let next_report = self.next_report();
            if let Some(at) = next_report {
                if armed_report != Some(at) {
                    report_sleep.as_mut().reset(at);
                    armed_report = Some(at);
                }
            } else {
                armed_report = None;
            }
            tokio::select! {
                biased;
                _ = self.stop.changed() => return Ok(()),
                _ = self.format_gen.changed(), if self.negotiated_gen.is_some() => return Ok(()),
                () = &mut deadline_sleep => return Ok(()),
                read = read_more(&mut self.stream, &mut self.buf) => {
                    if read? == 0 {
                        return Ok(());
                    }
                }
                () = &mut report_sleep, if next_report.is_some() => {
                    armed_report = None;
                    self.send_report().await?;
                }
                event = next_event(&mut self.session, self.peer) => match event {
                    Event::Packet(packet) => self.send_rtp(&packet).await?,
                    Event::RtcpKeepalive => self.touch(),
                    Event::RtcpIgnored => {}
                    Event::Closed => return Ok(()),
                },
            }
        }
    }

    /// Returns whether to keep the connection open.
    async fn handle(&mut self, message: Incoming) -> ConnectionResult<bool> {
        match message {
            Incoming::Interleaved { .. } => {
                // Client RTCP over the control connection: only proof of life is needed.
                if self.session.is_some() {
                    self.touch();
                }
                Ok(true)
            }
            Incoming::Request(request) => self.handle_request(&request).await,
        }
    }

    async fn handle_request(&mut self, request: &Request) -> ConnectionResult<bool> {
        let Some(cseq) = request.cseq() else {
            self.send(&Response::new(400), None).await?;
            return Ok(true);
        };
        let now = Instant::now();
        let outcome = self.shared.auth.authorize(
            self.id,
            request.method.as_str(),
            &request.uri,
            request.headers.get("authorization"),
            now,
        );
        if let AuthOutcome::Challenge {
            stale,
            failed_attempt,
        } = outcome
        {
            self.auth_failures += u32::from(failed_attempt);
            self.unauthenticated_challenges = self.unauthenticated_challenges.saturating_add(1);
            let reply =
                match self
                    .shared
                    .auth
                    .challenge_with(self.id, stale, now, &mut self.fill_random)
                {
                    Ok(values) => values.iter().fold(Response::new(401), |r, v| {
                        r.with_header("WWW-Authenticate", v)
                    }),
                    Err(_) => Response::new(500),
                };
            self.send(&reply, Some(cseq)).await?;
            let keep_open = self.auth_failures < self.shared.config.max_auth_failures
                && self.unauthenticated_challenges < MAX_UNAUTHENTICATED_CHALLENGES;
            return Ok(keep_open);
        }
        self.auth_failures = 0;
        self.unauthenticated_challenges = 0;
        self.touch();
        let reply = self.dispatch(request).await;
        self.send(&reply, Some(cseq)).await?;
        Ok(true)
    }

    async fn dispatch(&mut self, request: &Request) -> Response {
        match request.method {
            Method::Options => Response::new(200).with_header("Public", PUBLIC_METHODS),
            Method::Describe => self.describe(request),
            Method::Setup => self.setup(request).await,
            Method::Play => self.play(request),
            Method::Teardown => self.teardown(request),
            Method::GetParameter => self.get_parameter(request),
            Method::Other(_) => Response::new(501),
        }
    }

    fn mount<'a>(
        &'a self, streams: &'a Streams<S>, uri: &str, setup: bool,
    ) -> Option<(&'a str, &'a Arc<Fanout<S>>)> {
        let path = uri_path(uri)?;
        std::iter::once((self.shared.config.mount_path.as_str(), &streams.fanout))
            .chain(streams.mounts.iter().map(|m| (m.path.as_str(), &m.fanout)))
            .find(move |(mount, fanout)| {
                if setup {
                    is_track_path(path, mount, &fanout.source().track().control)
                } else {
                    path == *mount
                }
            })
    }

    /// `503` with a retry hint: the streams do not exist yet, e.g. no camera has appeared.
    fn not_ready() -> Response {
        Response::new(503).with_header("Retry-After", "5")
    }

    fn describe(&mut self, request: &Request) -> Response {
        let Some(streams) = self.shared.streams.get() else {
            return Self::not_ready();
        };
        let Some((_, fanout)) = self.mount(streams, &request.uri, false) else {
            return Response::new(404);
        };
        let fanout = Arc::clone(fanout);
        self.note_format_gen();
        let track = fanout.source().track();
        let Ok(sdp) = track.to_sdp(self.local.ip(), "tethercam") else {
            return Response::new(500);
        };
        let base = request
            .uri
            .split(['?', '#'])
            .next()
            .unwrap_or(&request.uri)
            .trim_end_matches('/');
        Response::new(200)
            .with_header("Content-Base", &format!("{base}/"))
            .with_body("application/sdp", sdp.into_bytes())
    }

    async fn bind_spec_udp(&self, spec: TransportSpec) -> Result<Option<UdpPair>, Response> {
        match spec {
            TransportSpec::Udp {
                rtp_port,
                rtcp_port,
            } => {
                match bind_udp_pair(
                    self.local,
                    self.shared.config.udp_ports.as_ref(),
                    with_port(self.peer, rtp_port),
                    with_port(self.peer, rtcp_port),
                )
                .await
                {
                    Ok(pair) => Ok(Some(pair)),
                    Err(_) => Err(Response::new(500)),
                }
            }
            TransportSpec::Tcp { .. } => Ok(None),
        }
    }

    async fn setup(&mut self, request: &Request) -> Response {
        let Some(streams) = self.shared.streams.get() else {
            return Self::not_ready();
        };
        let Some((mount, fanout)) = self.mount(streams, &request.uri, true) else {
            return Response::new(404);
        };
        let mount = mount.to_owned();
        let fanout = Arc::clone(fanout);
        self.note_format_gen();
        let mut transports = request.headers.get_all("transport").peekable();
        if transports.peek().is_none() {
            return Response::new(400);
        }
        let Some(spec) = transports.find_map(|header| parse_transport(header).ok()) else {
            return Response::new(461);
        };
        match (session_id(request), &self.session) {
            (None, None) => {}
            (None, Some(_)) => return Response::new(455),
            (Some(id), Some(s)) if s.id == id => {
                if s.playing.is_some() || s.mount != mount {
                    return Response::new(455);
                }
            }
            (Some(_), _) => return Response::new(454),
        }

        let existing_or_permit = if let Some(session) = self.session.take() {
            Ok(session)
        } else {
            let Ok(permit) = Arc::clone(&self.shared.sessions).try_acquire_owned() else {
                return Response::new(503);
            };
            Err(permit)
        };
        let udp = match self.bind_spec_udp(spec).await {
            Ok(udp) => udp,
            Err(reply) => {
                self.session = existing_or_permit.ok();
                return reply;
            }
        };
        let server_ports = udp.as_ref().map(|u| u.server_ports);
        let id = match existing_or_permit {
            Ok(mut session) => {
                session.spec = spec;
                session.udp = udp;
                let id = session.id.clone();
                self.session = Some(session);
                id
            }
            Err(permit) => {
                let mut raw = [0_u8; 8];
                if (self.fill_random)(&mut raw).is_err() {
                    return Response::new(500);
                }
                let track = fanout.source().track();
                let id = hex_lower(&raw);
                self.session = Some(Session {
                    id: id.clone(),
                    mount,
                    control: track.control,
                    clock_rate: track.clock_rate,
                    fanout,
                    spec,
                    udp,
                    playing: None,
                    _permit: permit,
                });
                id
            }
        };
        Response::new(200)
            .with_header("Session", &self.session_header(&id))
            .with_header("Transport", &format_transport(spec, server_ports))
    }

    fn session_header(&self, id: &str) -> String {
        format!(
            "{id};timeout={}",
            self.shared.config.session_timeout.as_secs().max(1)
        )
    }

    /// `Err` holds the `454` reply when the request names no session of this connection.
    fn require_session(&self, request: &Request) -> Result<(), Response> {
        match (session_id(request), &self.session) {
            (Some(id), Some(s)) if s.id == id => Ok(()),
            _ => Err(Response::new(454)),
        }
    }

    fn play(&mut self, request: &Request) -> Response {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| session_id(request) == Some(s.id.as_str()))
        else {
            return Response::new(454);
        };
        let path_ok = uri_path(&request.uri).is_some_and(|path| {
            path == session.mount || is_track_path(path, &session.mount, &session.control)
        });
        if !path_ok {
            return Response::new(404);
        }
        let interval = self.shared.config.rtcp_interval;
        let fanout = Arc::clone(&session.fanout);
        if session.playing.is_none() {
            session.playing = Some(Playing {
                subscription: fanout.subscribe(),
                stats: None,
                next_report: tokio::time::Instant::now() + interval,
            });
        }
        let id = session.id.clone();
        Response::new(200)
            .with_header("Session", &self.session_header(&id))
            .with_header("Range", "npt=0.000-")
    }

    fn teardown(&mut self, request: &Request) -> Response {
        if let Err(reply) = self.require_session(request) {
            return reply;
        }
        self.session = None;
        Response::new(200)
    }

    fn get_parameter(&self, request: &Request) -> Response {
        if !request.body.is_empty() {
            return Response::new(451);
        }
        if session_id(request).is_some()
            && let Err(reply) = self.require_session(request)
        {
            return reply;
        }
        Response::new(200)
    }

    async fn send(&mut self, response: &Response, cseq: Option<u32>) -> ConnectionResult<()> {
        self.out.clear();
        response.write_into(cseq, &mut self.out);
        let _ = write_or_stop(
            &mut self.stream,
            &self.out,
            &mut self.stop,
            self.shared.config.write_timeout,
        )
        .await?;
        Ok(())
    }

    async fn send_rtp(&mut self, packet: &Packet) -> ConnectionResult<()> {
        let bytes = packet.as_bytes();
        let timeout = self.shared.config.write_timeout;
        let interval = self.shared.config.rtcp_interval;
        let (Some(session), Ok(header)) = (self.session.as_mut(), RtpHeader::parse(bytes)) else {
            return Ok(());
        };
        let Some(playing) = session.playing.as_mut() else {
            return Ok(());
        };
        let delivered = match (&session.spec, &session.udp) {
            (TransportSpec::Tcp { rtp_channel, .. }, _) => {
                self.out.clear();
                if encode_interleaved(*rtp_channel, bytes, &mut self.out).is_ok() {
                    write_or_stop(&mut self.stream, &self.out, &mut self.stop, timeout).await?
                } else {
                    false
                }
            }
            (TransportSpec::Udp { .. }, Some(udp)) => {
                send_udp(&udp.rtp, bytes, udp.media_dest, timeout).await
            }
            (TransportSpec::Udp { .. }, None) => false,
        };
        if !delivered {
            return Ok(());
        }
        let payload = u32::try_from(header.payload_len).unwrap_or(u32::MAX);
        let first = playing.stats.is_none();
        let now = Instant::now();
        let stats = playing.stats.get_or_insert(SendStats {
            ssrc: header.ssrc,
            last_timestamp: header.timestamp,
            last_at: now,
            packets: 0,
            octets: 0,
        });
        stats.ssrc = header.ssrc;
        stats.last_timestamp = header.timestamp;
        stats.last_at = now;
        stats.packets = stats.packets.wrapping_add(1);
        stats.octets = stats.octets.wrapping_add(payload);
        if first {
            // Give receivers their wallclock mapping as early as possible.
            playing.next_report = tokio::time::Instant::now() + interval;
            return self.send_report().await;
        }
        Ok(())
    }

    async fn send_report(&mut self) -> ConnectionResult<()> {
        let timeout = self.shared.config.write_timeout;
        let interval = self.shared.config.rtcp_interval;
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        let clock_rate = u128::from(session.clock_rate);
        let Some(playing) = session.playing.as_mut() else {
            return Ok(());
        };
        playing.next_report = tokio::time::Instant::now() + interval;
        let Some(stats) = playing.stats.as_ref() else {
            return Ok(());
        };
        let ticks = stats.last_at.elapsed().as_micros() * clock_rate / 1_000_000;
        let advance = u32::try_from(ticks & u128::from(u32::MAX)).unwrap_or(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let info = SenderInfo {
            ssrc: stats.ssrc,
            ntp: ntp_timestamp(now),
            rtp_timestamp: stats.last_timestamp.wrapping_add(advance),
            packet_count: stats.packets,
            octet_count: stats.octets,
        };
        let mut report = Vec::with_capacity(48);
        write_sender_report(&info, &mut report);
        match (&session.spec, &session.udp) {
            (TransportSpec::Tcp { rtcp_channel, .. }, _) => {
                self.out.clear();
                // This fixed-size compound report always fits within the u16 framing limit.
                let _ = encode_interleaved(*rtcp_channel, &report, &mut self.out);
                let _ = write_or_stop(&mut self.stream, &self.out, &mut self.stop, timeout).await?;
            }
            (TransportSpec::Udp { .. }, Some(udp)) => {
                let _ = send_udp(&udp.rtcp, &report, udp.control_dest, timeout).await;
            }
            (TransportSpec::Udp { .. }, None) => {}
        }
        Ok(())
    }
}

async fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>) -> ConnectionResult<usize> {
    buf.reserve(4096);
    Ok(stream.read_buf(buf).await?)
}

async fn write_all(stream: &mut TcpStream, data: &[u8], timeout: Duration) -> ConnectionResult<()> {
    write_with_timeout(stream.write_all(data), timeout).await
}

async fn write_or_stop(
    stream: &mut TcpStream, data: &[u8], stop: &mut watch::Receiver<bool>, timeout: Duration,
) -> ConnectionResult<bool> {
    if *stop.borrow() {
        return Ok(false);
    }
    tokio::select! {
        biased;
        _ = stop.changed() => Ok(false),
        res = write_all(stream, data, timeout) => res.map(|()| true),
    }
}

async fn write_with_timeout(
    write: impl Future<Output = io::Result<()>>, timeout: Duration,
) -> ConnectionResult<()> {
    match tokio::time::timeout(timeout, write).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "client write stalled").into()),
    }
}

/// Send one datagram, giving up after `timeout`. UDP media is lossy by contract, so a stalled
/// or failed send just drops the datagram.
async fn send_udp(socket: &UdpSocket, data: &[u8], dest: SocketAddr, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, socket.send_to(data, dest)).await,
        Ok(Ok(_))
    )
}

fn canonical_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => v6
            .ip()
            .to_ipv4_mapped()
            .map_or(addr, |v4| SocketAddr::V4(SocketAddrV4::new(v4, v6.port()))),
        SocketAddr::V4(_) => addr,
    }
}

fn with_port(mut addr: SocketAddr, port: u16) -> SocketAddr {
    addr.set_port(port);
    addr
}

fn peer_matches(src: SocketAddr, peer: SocketAddr) -> bool {
    match (canonical_socket_addr(src), peer) {
        (SocketAddr::V4(src_v4), SocketAddr::V4(peer_v4)) => src_v4.ip() == peer_v4.ip(),
        (SocketAddr::V6(src_v6), SocketAddr::V6(peer_v6)) => {
            src_v6.ip() == peer_v6.ip()
                && (!peer_v6.ip().is_unicast_link_local()
                    || src_v6.scope_id() == peer_v6.scope_id())
        }
        _ => false,
    }
}

async fn recv_packet<S: MediaSource>(playing: Option<&mut Playing<S>>) -> Option<Packet> {
    let Some(playing) = playing else {
        return pending().await;
    };
    playing.subscription.recv().await
}

async fn recv_udp_rtcp(udp: Option<&mut UdpPair>, peer: SocketAddr) -> Event {
    let Some(udp) = udp else {
        return pending().await;
    };
    let res = udp.rtcp.recv_from(&mut udp.rtcp_buf).await;
    let [v_p_rc, pt, ..] = udp.rtcp_buf;
    if matches!(res, Ok((len, src)) if len >= 4 && peer_matches(src, peer))
        && (v_p_rc >> 6) == 2
        && (192..=223).contains(&pt)
    {
        Event::RtcpKeepalive
    } else {
        Event::RtcpIgnored
    }
}

/// Resolves with the next media or UDP RTCP keepalive event for the active session.
async fn next_event<S: MediaSource>(session: &mut Option<Session<S>>, peer: SocketAddr) -> Event {
    let Some(Session { udp, playing, .. }) = session else {
        return pending().await;
    };
    tokio::select! {
        packet = recv_packet(playing.as_mut()) => match packet {
            Some(packet) => Event::Packet(packet),
            None => Event::Closed,
        },
        event = recv_udp_rtcp(udp.as_mut(), peer) => event,
    }
}

fn is_track_path(path: &str, mount: &str, control: &str) -> bool {
    path.strip_prefix(mount)
        .and_then(|rest| rest.strip_prefix('/'))
        == Some(control)
}

fn session_id(request: &Request) -> Option<&str> {
    let value = request.headers.get("session")?;
    Some(
        value
            .split(';')
            .next()
            .unwrap_or(value)
            .trim_matches([' ', '\t']),
    )
}

/// The path of an RTSP URI (or origin-form target) without query, fragment or trailing slash.
fn uri_path(uri: &str) -> Option<&str> {
    // Strip query and fragment before scanning for `/` so a `/` inside `?` or `#` is never
    // mistaken for the path of an authority-only URI.
    let without_query = uri.split(['?', '#']).next().unwrap_or_default();
    let path = if without_query.starts_with('/') {
        without_query
    } else {
        let (scheme, after) = without_query.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("rtsp") {
            return None;
        }
        after.find('/').and_then(|i| after.get(i..)).unwrap_or("/")
    };
    Some(if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    })
}

async fn bind_udp_pair(
    local: SocketAddr, range: Option<&RangeInclusive<u16>>, media_dest: SocketAddr,
    control_dest: SocketAddr,
) -> ConnectionResult<UdpPair> {
    bind_udp_pair_with(
        local,
        range,
        media_dest,
        control_dest,
        &mut bind_udp_socket,
        &mut udp_port,
    )
    .await
}

type UdpBind = Pin<Box<dyn Future<Output = io::Result<UdpSocket>> + Send>>;

fn bind_udp_socket(addr: SocketAddr) -> UdpBind {
    Box::pin(UdpSocket::bind(addr))
}

fn udp_port(socket: &UdpSocket) -> io::Result<u16> {
    socket.local_addr().map(|addr| addr.port())
}

/// Keep allocation retries testable without depending on the OS ephemeral-port sequence.
async fn bind_udp_pair_with(
    local: SocketAddr, range: Option<&RangeInclusive<u16>>, media_dest: SocketAddr,
    control_dest: SocketAddr, bind: &mut (dyn FnMut(SocketAddr) -> UdpBind + Send),
    port: &mut (dyn FnMut(&UdpSocket) -> io::Result<u16> + Send),
) -> ConnectionResult<UdpPair> {
    let finish = |rtp: UdpSocket,
                  rtcp: UdpSocket,
                  port: &mut dyn FnMut(&UdpSocket) -> io::Result<u16>|
     -> ConnectionResult<UdpPair> {
        Ok(UdpPair {
            server_ports: (port(&rtp)?, port(&rtcp)?),
            rtp,
            rtcp,
            media_dest,
            control_dest,
            rtcp_buf: [0_u8; 1500],
        })
    };
    if let Some(range) = range {
        let end = *range.end();
        let first = range.start().saturating_add(range.start() % 2);
        for rtp_port in (first..=end).step_by(2) {
            let Some(rtcp_port) = rtp_port.checked_add(1).filter(|p| *p <= end) else {
                break;
            };
            if let (Ok(rtp), Ok(rtcp)) = (
                bind(with_port(local, rtp_port)).await,
                bind(with_port(local, rtcp_port)).await,
            ) {
                return finish(rtp, rtcp, port);
            }
        }
    } else {
        for _ in 0..EPHEMERAL_PAIR_ATTEMPTS {
            let rtp = bind(with_port(local, 0)).await?;
            let chosen = port(&rtp)?;
            // An even u16 is at most 65534, so its successor is representable.
            if chosen % 2 == 0
                && let Ok(rtcp) = bind(with_port(local, chosen + 1)).await
            {
                return finish(rtp, rtcp, port);
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "no free UDP port pair").into())
}

#[cfg(test)]
mod failures;

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6};

    use super::*;

    async fn simulated_write(stall: bool, fail: bool) -> io::Result<()> {
        if stall {
            pending::<()>().await;
        }
        if fail {
            return Err(io::Error::other("synthetic failure"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn write_deadline_returns_typed_timeout() {
        let error = write_with_timeout(simulated_write(true, false), Duration::from_millis(1))
            .await
            .unwrap_err();
        assert_eq!(error.0.kind(), io::ErrorKind::TimedOut);
        let error = write_with_timeout(simulated_write(false, true), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.0.kind(), io::ErrorKind::Other);
        assert!(
            write_with_timeout(simulated_write(false, false), Duration::from_secs(1))
                .await
                .is_ok()
        );
    }

    #[test]
    fn extracts_uri_paths() {
        assert_eq!(uri_path("rtsp://192.0.2.1:554/stream"), Some("/stream"));
        assert_eq!(uri_path("RTSP://192.0.2.1/stream/"), Some("/stream"));
        assert_eq!(
            uri_path("rtsp://192.0.2.1/stream/trackID=0?x=1"),
            Some("/stream/trackID=0")
        );
        assert_eq!(uri_path("rtsp://192.0.2.1/stream?a=1#b"), Some("/stream"));
        assert_eq!(uri_path("rtsp://192.0.2.1"), Some("/"));
        assert_eq!(uri_path("rtsp://192.0.2.1:554?x=/track1"), Some("/"));
        assert_eq!(uri_path("rtsp://192.0.2.1:554#a/b"), Some("/"));
        assert_eq!(uri_path("/stream"), Some("/stream"));
        assert_eq!(uri_path("/stream?foo=/bar#baz/qux"), Some("/stream"));
        assert_eq!(uri_path("http://192.0.2.1/stream"), None);
        assert_eq!(uri_path("http://192.0.2.1?x=rtsp://a/b"), None);
        assert_eq!(uri_path("*"), None);
    }

    proptest::proptest! {
        #[test]
        fn uri_path_never_panics(uri in ".{0,200}") {
            let _ = uri_path(&uri);
        }
    }

    #[tokio::test]
    async fn udp_pairs_are_even_odd_and_honour_ranges() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let local = SocketAddr::new(ip, 0);
        let dest = SocketAddr::new(ip, 9);
        let pair = bind_udp_pair(local, None, dest, dest).await.unwrap();
        assert_eq!(pair.server_ports.0 % 2, 0);
        assert_eq!(pair.server_ports.1, pair.server_ports.0 + 1);
        let (lo, _) = pair.server_ports;
        // A range holding only the occupied pair has no free pair.
        let taken = lo..=lo + 1;
        assert!(
            bind_udp_pair(local, Some(&taken), dest, dest)
                .await
                .is_err()
        );
        let empty = RangeInclusive::new(1, 0);
        assert!(
            bind_udp_pair(local, Some(&empty), dest, dest)
                .await
                .is_err()
        );
    }

    #[test]
    fn canonical_socket_addr_and_with_port_preserve_ipv6_scope_and_flowinfo() {
        let link_local = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 554, 42, 7));
        assert_eq!(canonical_socket_addr(link_local), link_local);
        assert_eq!(
            with_port(link_local, 5004),
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 5004, 42, 7))
        );
        let mapped = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::new(192, 0, 2, 10).to_ipv6_mapped(),
            554,
            9,
            3,
        ));
        assert_eq!(
            canonical_socket_addr(mapped),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 554))
        );
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 554));
        assert_eq!(canonical_socket_addr(v4), v4);
        assert_eq!(
            with_port(v4, 5005),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 10), 5005))
        );
    }

    #[test]
    fn peer_matches_checks_ipv6_link_local_scope_id() {
        let ll7_src = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 5005, 0, 7));
        let ll7_peer = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 554, 0, 7));
        let ll8_src = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 5005, 0, 8));
        assert!(peer_matches(ll7_src, ll7_peer));
        assert!(!peer_matches(ll8_src, ll7_peer));

        let doc_a = SocketAddr::V6(SocketAddrV6::new(
            "2001:db8::2".parse().unwrap(),
            5005,
            0,
            1,
        ));
        let doc_b = SocketAddr::V6(SocketAddrV6::new("2001:db8::2".parse().unwrap(), 554, 0, 2));
        let doc_other = SocketAddr::V6(SocketAddrV6::new(
            "2001:db8::3".parse().unwrap(),
            5005,
            0,
            1,
        ));
        assert!(peer_matches(doc_a, doc_b));
        assert!(!peer_matches(doc_other, doc_b));

        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5005));
        let mapped = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::LOCALHOST.to_ipv6_mapped(),
            5005,
            0,
            0,
        ));
        assert!(peer_matches(mapped, v4));
        assert!(!peer_matches(v4, ll7_peer));
        assert!(!peer_matches(
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 5005, 0, 0)),
            v4
        ));
    }

    #[tokio::test]
    async fn bind_udp_pair_with_preserves_ipv6_scope_id_and_flowinfo() {
        let local = SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 554, 17, 7));
        let media = with_port(
            SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 554, 19, 7)),
            5004,
        );
        let ctrl = with_port(media, 5005);
        for range in [None, Some(50000..=50001)] {
            let mut sockets = VecDeque::from([
                UdpSocket::bind("127.0.0.1:0").await.unwrap(),
                UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            ]);
            let mut seen = Vec::new();
            let mut bind = |addr| -> UdpBind {
                seen.push(addr);
                let socket = sockets.pop_front().unwrap();
                Box::pin(std::future::ready(Ok(socket)))
            };
            let mut ports = VecDeque::from([50000, 50000, 50001]);
            let mut port = |_: &UdpSocket| Ok(ports.pop_front().unwrap());
            let pair = bind_udp_pair_with(local, range.as_ref(), media, ctrl, &mut bind, &mut port)
                .await
                .unwrap();
            assert_eq!(pair.media_dest, media);
            assert_eq!(pair.control_dest, ctrl);
            let expected_ports = if range.is_some() {
                [50000, 50001]
            } else {
                [0, 50001]
            };
            assert_eq!(
                seen,
                [
                    with_port(local, expected_ports[0]),
                    with_port(local, expected_ports[1]),
                ]
            );
        }
    }
}
