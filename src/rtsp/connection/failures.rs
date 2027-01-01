//! Deterministic connection failure tests over real sockets and narrowly injected OS failures.
//!
//! References:
//! - [RFC 2326, RTSP 1.0](https://www.rfc-editor.org/rfc/rfc2326)
//! - [RFC 3550 section 6.4.1 (sender reports)](https://www.rfc-editor.org/rfc/rfc3550#section-6.4.1)
//! - `docs/architecture.md`, "RTSP server contract"

use std::collections::VecDeque;
use std::future::poll_fn;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV6};
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::task::Poll;

use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::*;
use crate::rtsp::digest::{Algorithm, Authenticator, ClientDigest, Credentials};
use crate::rtsp::server::{ServerConfig, Streams};
use crate::rtsp::source::testing::{TestSource, close_queue};
use crate::rtsp::source::{Fanout, ScriptedSource};

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn mounts_select_distinct_sources_without_rebinding_a_session() {
    let source = TestSource::new();
    let (mut connection, _peer, _stop) = connection(Arc::clone(&source)).await;
    Arc::get_mut(&mut connection.shared)
        .unwrap()
        .streams
        .get_mut()
        .unwrap()
        .mounts
        .push(crate::rtsp::server::Mount {
            path: "/jpeg".into(),
            fanout: Fanout::new(Arc::clone(&source), 8),
        });
    let streams = connection.shared.streams.get().unwrap();
    assert!(
        connection
            .mount(streams, "http://192.0.2.1/stream", false)
            .is_none()
    );
    assert!(connection.mount(streams, "/jpeg", false).is_some());
    assert!(connection.mount(streams, "/jpeg/trackID=0", true).is_some());
    let describe = request(b"DESCRIBE /jpeg RTSP/1.0\r\nCSeq: 1\r\n\r\n");
    assert_eq!(connection.describe(&describe).status, 200);
    let setup = request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n");
    assert_eq!(connection.setup(&setup).await.status, 200);
    let id = connection.session.as_ref().unwrap().id.clone();
    let other = request(format!("SETUP /jpeg/trackID=0 RTSP/1.0\r\nCSeq: 3\r\nSession: {id}\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n").as_bytes());
    assert_eq!(connection.setup(&other).await.status, 455);
}

#[tokio::test]
async fn unpublished_streams_answer_503_with_a_retry_hint() {
    let (mut connection, _peer, _stop) = connection(Arc::clone(&TestSource::new())).await;
    Arc::get_mut(&mut connection.shared).unwrap().streams = OnceLock::new();
    let describe = connection.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"));
    assert_eq!(describe.status, 503);
    assert_eq!(describe.headers.get("retry-after"), Some("5"));
    let setup = request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n");
    assert_eq!(connection.setup(&setup).await.status, 503);
}

async fn connection(
    source: Arc<ScriptedSource>,
) -> (Connection<ScriptedSource>, TcpStream, watch::Sender<bool>) {
    connection_with_addrs(source, |addr| addr).await
}

async fn connection_with_addrs(
    source: Arc<ScriptedSource>, map_addr: fn(SocketAddr) -> SocketAddr,
) -> (Connection<ScriptedSource>, TcpStream, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    let local = stream.local_addr().unwrap();
    let config = ServerConfig::default();
    let (format_gen, _) = watch::channel(0);
    let shared = Arc::new(Shared {
        streams: OnceLock::from(Streams {
            mounts: Vec::new(),
            fanout: Fanout::new(source, config.client_queue),
        }),
        format_gen,
        auth: Authenticator::new(
            Credentials::new("camera", "synthetic-password", "test").unwrap(),
            config.nonce_lifetime,
        ),
        sessions: Arc::new(Semaphore::new(config.max_sessions)),
        next_connection: AtomicU64::new(1),
        config,
    });
    let (stop, rx) = watch::channel(false);
    (
        Connection::new(stream, map_addr(addr), map_addr(local), shared, rx),
        peer,
        stop,
    )
}

fn request(bytes: &[u8]) -> Request {
    let Some((Incoming::Request(request), _)) =
        parse_incoming(bytes, &crate::rtsp::message::Limits::default()).unwrap()
    else {
        panic!("expected request");
    };
    request
}

#[test]
#[should_panic(expected = "expected request")]
fn request_fixture_rejects_interleaved_messages() {
    let _ = request(b"$\0\0\0");
}

fn authorized(connection: &Connection<ScriptedSource>) -> Request {
    let now = Instant::now();
    connection
        .shared
        .auth
        .challenge_with(connection.id, false, now, &mut |bytes| {
            bytes.fill(0);
            Ok(())
        })
        .unwrap();
    let auth = ClientDigest {
        algorithm: Algorithm::Sha256,
        username: "camera",
        password: "synthetic-password",
        realm: "test",
        nonce: "00000000000000000000000000000000",
        method: "OPTIONS",
        uri: "/stream",
        nc: 1,
        cnonce: "synthetic-client",
    }
    .header_value();
    request(
        format!("OPTIONS /stream RTSP/1.0\r\nCSeq: 1\r\nAuthorization: {auth}\r\n\r\n").as_bytes(),
    )
}

async fn setup(connection: &mut Connection<ScriptedSource>) {
    let reply = connection.setup(&request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n")).await;
    assert_eq!(reply.status, 200);
}

fn play(connection: &mut Connection<ScriptedSource>) {
    let id = &connection.session.as_ref().unwrap().id;
    let request =
        request(format!("PLAY /stream RTSP/1.0\r\nCSeq: 2\r\nSession: {id}\r\n\r\n").as_bytes());
    assert_eq!(connection.play(&request).status, 200);
    // Repeated PLAY is idempotent and must retain the existing subscription.
    assert_eq!(connection.play(&request).status, 200);
    assert_eq!(
        connection
            .shared
            .streams
            .get()
            .unwrap()
            .fanout
            .subscribers(),
        1
    );
}

fn packet(size: usize) -> Packet {
    let mut bytes = vec![0x80, 96, 0, 1, 0, 0, 0, 7, 0xca, 0xfe, 0xba, 0xbe];
    bytes.resize(size, 0xaa);
    Packet::new(bytes)
}

fn entropy_failure(_: &mut [u8]) -> Result<(), getrandom::Error> {
    Err(getrandom::Error::UNSUPPORTED)
}

async fn reset(peer: TcpStream, connection: &Connection<ScriptedSource>) {
    socket2::SockRef::from(&peer)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(peer);
    timeout(WAIT, connection.stream.readable())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn entropy_failure_answers_500_without_creating_session() {
    let source = TestSource::new();
    let (mut conn, mut peer, _stop) = connection(Arc::clone(&source)).await;
    conn.fill_random = entropy_failure;
    assert!(
        conn.handle_request(&request(b"OPTIONS /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"))
            .await
            .unwrap()
    );
    let mut reply = [0; 12];
    timeout(WAIT, peer.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"RTSP/1.0 500");
    let reply = conn.setup(&request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n")).await;
    assert_eq!(reply.status, 500);
    assert!(conn.session.is_none());
    assert_eq!(
        conn.shared.sessions.available_permits(),
        conn.shared.config.max_sessions
    );
}

#[tokio::test]
async fn describe_revalidates_track_from_source() {
    let source = TestSource::new();
    let mut track = source.track();
    track.clock_rate = 0;
    let invalid = Arc::new(ScriptedSource::new(track, vec![], false, None));
    let (mut conn, _peer, _stop) = connection(invalid).await;
    assert_eq!(
        conn.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"))
            .status,
        500
    );
}

#[tokio::test]
async fn request_writes_propagate_peer_errors() {
    let source = TestSource::new();
    let (mut conn, peer, _stop) = connection(Arc::clone(&source)).await;
    let authenticated = authorized(&conn);
    reset(peer, &conn).await;
    // Some platforms already consider a reset socket disconnected at shutdown.
    let _ = conn.stream.shutdown().await;
    for request in [
        request(b"OPTIONS /stream RTSP/1.0\r\n\r\n"),
        request(b"OPTIONS /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
        authenticated,
    ] {
        assert!(conn.handle_request(&request).await.is_err());
    }
    conn.buf = b"OPTIONS /stream RTSP/1.0\r\n\r\n".to_vec();
    assert!(conn.drive().await.is_err());
}

#[tokio::test]
async fn reset_is_a_typed_read_failure_including_drive() {
    let source = TestSource::new();
    let (mut conn, peer, _stop) = connection(Arc::clone(&source)).await;
    reset(peer, &conn).await;
    let error = timeout(WAIT, read_more(&mut conn.stream, &mut conn.buf))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.0.kind(), io::ErrorKind::ConnectionReset);
    let (mut conn, peer, _stop) = connection(Arc::clone(&source)).await;
    reset(peer, &conn).await;
    let error = timeout(WAIT, conn.drive()).await.unwrap().unwrap_err();
    assert_eq!(error.0.kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test]
async fn stalled_tcp_write_has_bounded_typed_deadline() {
    let source = TestSource::new();
    let (mut conn, peer, _stop) = connection(Arc::clone(&source)).await;
    socket2::SockRef::from(&conn.stream)
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(&peer)
        .set_recv_buffer_size(4096)
        .unwrap();
    // The peer never reads, and the write exceeds both finite socket buffers.
    let data = vec![0; 1024 * 1024];
    let error = timeout(
        WAIT,
        write_all(&mut conn.stream, &data, Duration::from_millis(1)),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.0.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn rtp_ignores_invalid_or_undeliverable_packets_without_stats() {
    let source = TestSource::new();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    let valid = packet(13);
    conn.send_rtp(&valid).await.unwrap();
    conn.send_report().await.unwrap();
    setup(&mut conn).await;
    conn.send_rtp(&valid).await.unwrap();
    conn.send_report().await.unwrap();
    play(&mut conn);
    conn.send_report().await.unwrap();
    conn.send_rtp(&Packet::new(vec![0])).await.unwrap();
    conn.send_rtp(&packet(65_536)).await.unwrap();
    let session = conn.session.as_mut().unwrap();
    session.spec = TransportSpec::Udp {
        rtp_port: 0,
        rtcp_port: 0,
    };
    // Defensive missing-transport state must not claim delivery or emit reports.
    conn.send_rtp(&valid).await.unwrap();
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .stats = Some(SendStats {
        ssrc: 1,
        last_timestamp: 7,
        last_at: Instant::now(),
        packets: 1,
        octets: 1,
    });
    conn.send_report().await.unwrap();
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .stats = None;
    // Sending to an IPv6 destination through an IPv4 socket fails on every platform.
    let dest = "[::1]:9".parse().unwrap();
    conn.session.as_mut().unwrap().udp =
        Some(bind_udp_pair(conn.local, None, dest, dest).await.unwrap());
    conn.send_rtp(&valid).await.unwrap();
    assert!(
        conn.session
            .as_ref()
            .unwrap()
            .playing
            .as_ref()
            .unwrap()
            .stats
            .is_none()
    );
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .stats = Some(SendStats {
        ssrc: 1,
        last_timestamp: 7,
        last_at: Instant::now(),
        packets: 1,
        octets: 1,
    });
    conn.send_report().await.unwrap();
}

#[tokio::test]
async fn media_writes_and_drive_events_propagate_write_failures() {
    let source = TestSource::new();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    setup(&mut conn).await;
    play(&mut conn);
    conn.stream.shutdown().await.unwrap();
    assert!(conn.send_rtp(&packet(13)).await.is_err());
    source.push(1);
    let error = timeout(WAIT, conn.drive()).await.unwrap().unwrap_err();
    assert_eq!(error.0.kind(), io::ErrorKind::BrokenPipe);
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .stats = Some(SendStats {
        ssrc: 1,
        last_timestamp: 7,
        last_at: Instant::now(),
        packets: 1,
        octets: 1,
    });
    assert!(conn.send_report().await.is_err());
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .next_report = tokio::time::Instant::now();
    let error = timeout(WAIT, conn.drive()).await.unwrap().unwrap_err();
    assert_eq!(error.0.kind(), io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn report_deadline_runs_without_new_packets_and_closed_queue_closes_cleanly() {
    let source = TestSource::new();
    let (mut conn, mut peer, stop) = connection(Arc::clone(&source)).await;
    setup(&mut conn).await;
    play(&mut conn);
    conn.send_rtp(&packet(13)).await.unwrap();
    conn.send_rtp(&packet(13)).await.unwrap();
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .next_report = tokio::time::Instant::now();
    // Force a report event through the real drive loop, then stop it once bytes arrive.
    let mut bytes = vec![0; 52 + 2 * 17];
    timeout(WAIT, peer.read_exact(&mut bytes))
        .await
        .unwrap()
        .unwrap(); // initial RTP and RTCP
    let read = async {
        let mut header = [0; 4];
        timeout(WAIT, peer.read_exact(&mut header))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(header, [b'$', 1, 0, 48]);
        stop.send(true).unwrap();
    };
    let (result, ()) = tokio::join!(conn.drive(), read);
    result.unwrap();
    // A closed subscription queue must yield Event::Closed and exit drive cleanly instead of
    // hanging until session_timeout.
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    setup(&mut conn).await;
    play(&mut conn);
    close_queue(
        &mut conn
            .session
            .as_mut()
            .unwrap()
            .playing
            .as_mut()
            .unwrap()
            .subscription,
    );
    assert!(matches!(
        timeout(WAIT, next_event(&mut conn.session, conn.peer))
            .await
            .unwrap(),
        Event::Closed
    ));
    timeout(WAIT, conn.drive()).await.unwrap().unwrap();
}

#[tokio::test]
async fn superseded_format_gen_closes_negotiated_connections_and_preserves_unnegotiated() {
    let source = TestSource::new();
    // 1. Negotiated via DESCRIBE: bumping format_gen closes drive() immediately via select!.
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    assert_eq!(
        conn.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"))
            .status,
        200
    );
    assert_eq!(conn.negotiated_gen, Some(0));
    let gen_tx = conn.shared.format_gen.clone();
    let bump = async {
        tokio::task::yield_now().await;
        gen_tx.send_modify(|g| *g += 1);
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(conn.drive(), bump) })
        .await
        .unwrap();
    result.unwrap();

    // 2. Pipelined request after format_gen already advanced closes before dispatching it.
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    assert_eq!(
        conn.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"))
            .status,
        200
    );
    conn.shared.format_gen.send_modify(|g| *g += 1);
    conn.buf = b"OPTIONS /stream RTSP/1.0\r\nCSeq: 2\r\n\r\n".to_vec();
    timeout(WAIT, conn.drive()).await.unwrap().unwrap();
    assert!(
        !conn.buf.is_empty(),
        "superseded request must not be dispatched"
    );

    // 3. Unnegotiated connection (no DESCRIBE/SETUP yet) survives a format_gen bump and
    //    records the new generation on its first DESCRIBE.
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    conn.shared.format_gen.send_modify(|g| *g += 1);
    assert!(!conn.format_superseded());
    assert_eq!(
        conn.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"))
            .status,
        200
    );
    assert_eq!(conn.negotiated_gen, Some(1));
}

#[tokio::test]
async fn udp_allocation_retries_and_preserves_each_os_error() {
    let ip: IpAddr = "127.0.0.1".parse().unwrap();
    let local = SocketAddr::new(ip, 0);
    let dest = SocketAddr::new(ip, 9);
    // Every scripted successful bind is a real port-0 socket. Port observations are
    // controlled independently, so no ephemeral-port parity or availability is assumed.
    let mut sockets = VecDeque::new();
    for _ in 0..5 {
        sockets.push_back(Ok(UdpSocket::bind((ip, 0)).await.unwrap()));
    }
    sockets.insert(
        2,
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "synthetic collision",
        )),
    );
    let mut requested = Vec::new();
    let mut bind = |addr| -> UdpBind {
        requested.push(addr);
        let result = sockets.pop_front().unwrap();
        Box::pin(std::future::ready(result))
    };
    let mut ports = VecDeque::from([Ok(50001), Ok(50002), Ok(50004), Ok(50004), Ok(50005)]);
    let mut port = |_: &UdpSocket| ports.pop_front().unwrap();
    let pair = bind_udp_pair_with(local, None, dest, dest, &mut bind, &mut port)
        .await
        .unwrap();
    assert_eq!(pair.server_ports, (50004, 50005));
    assert_eq!(
        requested.iter().map(SocketAddr::port).collect::<Vec<_>>(),
        [0, 0, 50003, 0, 50005]
    );

    let mut fail_bind = |_: SocketAddr| -> UdpBind {
        Box::pin(std::future::ready(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "synthetic bind failure",
        ))))
    };
    let error = bind_udp_pair_with(local, None, dest, dest, &mut fail_bind, &mut udp_port)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0.kind(), io::ErrorKind::PermissionDenied);
    for observations in [
        vec![Err(io::Error::other("ephemeral address"))],
        vec![Ok(50000), Err(io::Error::other("RTP address"))],
        vec![Ok(50000), Ok(50000), Err(io::Error::other("RTCP address"))],
    ] {
        let mut observations = VecDeque::from(observations);
        let mut port = |_: &UdpSocket| observations.pop_front().unwrap();
        let error = bind_udp_pair_with(
            local,
            None,
            dest,
            dest,
            &mut |_| bind_udp_socket(local),
            &mut port,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.0.kind(), io::ErrorKind::Other);
    }
    let mut odd = |_: &UdpSocket| Ok(50001);
    let error = bind_udp_pair_with(local, None, dest, dest, &mut bind_udp_socket, &mut odd)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0.kind(), io::ErrorKind::AddrNotAvailable);
    for range in [50001..=50001, 65535..=65535] {
        assert!(
            bind_udp_pair_with(
                local,
                Some(&range),
                dest,
                dest,
                &mut fail_bind,
                &mut udp_port
            )
            .await
            .is_err()
        );
    }
    let mut sockets = VecDeque::new();
    for _ in 0..2 {
        sockets.push_back(Ok(UdpSocket::bind((ip, 0)).await.unwrap()));
    }
    let mut bind =
        |_: SocketAddr| -> UdpBind { Box::pin(std::future::ready(sockets.pop_front().unwrap())) };
    let pair = bind_udp_pair_with(
        local,
        Some(&(50000..=50001)),
        dest,
        dest,
        &mut bind,
        &mut udp_port,
    )
    .await
    .unwrap();
    assert_eq!(pair.media_dest, dest);
    assert_eq!(pair.control_dest, dest);
}

#[tokio::test]
async fn request_success_and_connection_exit_paths() {
    let source = TestSource::new();
    let (mut conn, mut peer, _stop) = connection(Arc::clone(&source)).await;
    assert!(
        conn.handle_request(&request(b"OPTIONS /stream RTSP/1.0\r\n\r\n"))
            .await
            .unwrap()
    );
    assert!(String::from_utf8_lossy(&conn.out).contains("400 Bad Request"));
    let authenticated = authorized(&conn);
    assert!(conn.handle_request(&authenticated).await.unwrap());
    assert!(String::from_utf8_lossy(&conn.out).contains("200 OK"));
    let mut no_session: Option<Session<ScriptedSource>> = None;
    let event = next_event(&mut no_session, SocketAddr::from(([127, 0, 0, 1], 0)));
    tokio::pin!(event);
    poll_fn(|cx| {
        assert!(event.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    // A half-closed peer is EOF, not an error.
    peer.shutdown().await.unwrap();
    timeout(WAIT, conn.drive()).await.unwrap().unwrap();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    Arc::get_mut(&mut conn.shared)
        .unwrap()
        .config
        .max_auth_failures = 0;
    conn.buf = b"OPTIONS /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec();
    conn.drive().await.unwrap();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    conn.buf = b"OPTIONS * RTSP/2.0\r\n\r\n".to_vec();
    conn.drive().await.unwrap();
    assert!(String::from_utf8_lossy(&conn.out).contains("505"));
    let (mut conn, mut peer, _stop) = connection(Arc::clone(&source)).await;
    Arc::get_mut(&mut conn.shared).unwrap().config.idle_timeout = Duration::ZERO;
    conn.drive().await.unwrap();
    // Read bytes in drive, consume an interleaved frame, then hit EOF.
    Arc::get_mut(&mut conn.shared).unwrap().config.idle_timeout = WAIT;
    peer.write_all(b"$\0\0\0").await.unwrap();
    peer.shutdown().await.unwrap();
    conn.drive().await.unwrap();
}

#[tokio::test]
async fn play_and_describe_validate_paths_and_session() {
    let source = TestSource::new();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    for (path, status) in [("/stream", 200), ("/other", 404)] {
        let req = request(format!("DESCRIBE {path} RTSP/1.0\r\nCSeq: 1\r\n\r\n").as_bytes());
        assert_eq!(conn.describe(&req).status, status);
    }
    let req = request(b"PLAY /stream RTSP/1.0\r\nCSeq: 1\r\nSession: wrong\r\n\r\n");
    assert_eq!(conn.play(&req).status, 454);
    setup(&mut conn).await;
    assert_eq!(conn.play(&req).status, 454);
    for (path, status) in [
        ("/other", 404),
        ("/stream/trackID=0", 200),
        ("/stream", 200),
    ] {
        let id = &conn.session.as_ref().unwrap().id;
        let req =
            request(format!("PLAY {path} RTSP/1.0\r\nCSeq: 1\r\nSession: {id}\r\n\r\n").as_bytes());
        assert_eq!(conn.play(&req).status, status);
    }
}

#[tokio::test]
async fn setup_validates_and_replaces_transport_without_leaking_permits() {
    let source = TestSource::new();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    for (path, headers, status) in [
        ("/other", "", 404),
        ("/stream/trackID=0", "", 400),
        ("/stream/trackID=0", "Transport: invalid\r\n", 461),
        (
            "/stream/trackID=0",
            "Transport: RTP/AVP/TCP;interleaved=0-1\r\nSession: wrong\r\n",
            454,
        ),
    ] {
        let req = request(format!("SETUP {path} RTSP/1.0\r\nCSeq: 1\r\n{headers}\r\n").as_bytes());
        assert_eq!(conn.setup(&req).await.status, status);
    }
    let udp = request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;client_port=50000-50001\r\n\r\n");
    assert_eq!(conn.setup(&udp).await.status, 200);
    assert_eq!(
        conn.session
            .as_ref()
            .unwrap()
            .udp
            .as_ref()
            .unwrap()
            .media_dest
            .ip(),
        conn.peer.ip()
    );
    assert_eq!(conn.setup(&udp).await.status, 455);
    let id = conn.session.as_ref().unwrap().id.clone();
    let replace = request(format!("SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\nSession: {id}\r\n\r\n").as_bytes());
    assert_eq!(conn.setup(&replace).await.status, 200);
    assert!(conn.session.as_ref().unwrap().udp.is_none());
    play(&mut conn);
    assert_eq!(conn.setup(&replace).await.status, 455);
    conn.session = None;
    let permits = Arc::clone(&conn.shared.sessions)
        .acquire_many_owned(u32::try_from(conn.shared.config.max_sessions).unwrap())
        .await
        .unwrap();
    assert_eq!(conn.setup(&udp).await.status, 503);
    drop(permits);
    // A held pair makes the configured range deterministically unavailable.
    let dest = conn.peer;
    let pair = bind_udp_pair(conn.local, None, dest, dest).await.unwrap();
    Arc::get_mut(&mut conn.shared).unwrap().config.udp_ports =
        Some(pair.server_ports.0..=pair.server_ports.1);
    assert_eq!(conn.setup(&udp).await.status, 500);
}

#[tokio::test]
async fn saturated_udp_setup_returns_503_before_binding_udp_ports() {
    let source = TestSource::new();
    let (mut first, _peer1, _stop1) = connection(Arc::clone(&source)).await;
    {
        let shared = Arc::get_mut(&mut first.shared).unwrap();
        shared.config.max_sessions = 1;
        shared.sessions = Arc::new(Semaphore::new(1));
    }
    let udp = request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;client_port=50000-50001\r\n\r\n");
    assert_eq!(first.setup(&udp).await.status, 200);
    let ports = first
        .session
        .as_ref()
        .unwrap()
        .udp
        .as_ref()
        .unwrap()
        .server_ports;
    Arc::get_mut(&mut first.shared).unwrap().config.udp_ports = Some(ports.0..=ports.1);

    let id = first.session.as_ref().unwrap().id.clone();
    let re_udp = request(format!("SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 2\r\nSession: {id}\r\nTransport: RTP/AVP;client_port=50000-50001\r\n\r\n").as_bytes());
    assert_eq!(first.setup(&re_udp).await.status, 500);
    assert!(first.session.is_some());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _peer2 = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream2, addr2) = listener.accept().await.unwrap();
    let local2 = stream2.local_addr().unwrap();
    let (_stop2, rx2) = watch::channel(false);
    let mut second = Connection::new(stream2, addr2, local2, Arc::clone(&first.shared), rx2);

    assert_eq!(second.setup(&udp).await.status, 503);
    assert!(second.session.is_none());
    assert_eq!(first.shared.sessions.available_permits(), 0);
}

#[tokio::test]
async fn setup_without_describe_tracks_format_gen_and_pre_play_rtcp() {
    let source = TestSource::new();
    // TCP SETUP without DESCRIBE records format_gen and polls next_event with playing == None,
    // udp == None until format_gen advances.
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    setup(&mut conn).await;
    assert_eq!(conn.negotiated_gen, Some(0));
    let gen_tx = conn.shared.format_gen.clone();
    let bump = async {
        tokio::task::yield_now().await;
        gen_tx.send_modify(|g| *g += 1);
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(conn.drive(), bump) })
        .await
        .unwrap();
    result.unwrap();

    // UDP SETUP without DESCRIBE records format_gen before bind and drains RTCP before PLAY.
    let (mut conn, _peer, stop) = connection(Arc::clone(&source)).await;
    let udp = request(b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;client_port=50000-50001\r\n\r\n");
    assert_eq!(conn.setup(&udp).await.status, 200);
    assert_eq!(conn.negotiated_gen, Some(0));
    let rtcp_port = conn
        .session
        .as_ref()
        .unwrap()
        .udp
        .as_ref()
        .unwrap()
        .server_ports
        .1;
    let rtcp_addr = SocketAddr::new(conn.local.ip(), rtcp_port);
    let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    sender
        .send_to(&[0x80, 201, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44], rtcp_addr)
        .await
        .unwrap();
    assert!(matches!(
        timeout(WAIT, next_event(&mut conn.session, conn.peer))
            .await
            .unwrap(),
        Event::RtcpKeepalive
    ));

    let ignored: [(&[u8], SocketAddr); 5] = [
        (b"\x80\xc9", conn.peer),
        (&[0x00, 201, 0, 1], conn.peer),
        (&[0x80, 96, 0, 1], conn.peer),
        (
            &[0x80, 201, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44],
            SocketAddr::from(([192, 0, 2, 99], 40000)),
        ),
        (
            &[0x80, 201, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44],
            SocketAddr::V6(SocketAddrV6::new("fe80::1".parse().unwrap(), 554, 0, 7)),
        ),
    ];
    for (payload, expected_peer) in ignored {
        sender.send_to(payload, rtcp_addr).await.unwrap();
        assert!(matches!(
            timeout(WAIT, next_event(&mut conn.session, expected_peer))
                .await
                .unwrap(),
            Event::RtcpIgnored
        ));
    }

    let before = conn.last_activity;
    let feed = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        sender
            .send_to(&[0x80, 201, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44], rtcp_addr)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        sender.send_to(b"\x80\xc9", rtcp_addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.send(true).unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(conn.drive(), feed) })
        .await
        .unwrap();
    result.unwrap();
    assert!(conn.last_activity > before);
}

#[tokio::test]
async fn unauthenticated_challenges_reset_on_auth_and_close_at_cap() {
    let source = TestSource::new();
    let (mut conn, mut peer, _stop) = connection(Arc::clone(&source)).await;
    let drive_and_close = async move {
        for cseq in 1..MAX_UNAUTHENTICATED_CHALLENGES {
            let raw = format!("OPTIONS /stream RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n");
            assert!(conn.handle_request(&request(raw.as_bytes())).await.unwrap());
        }
        assert_eq!(
            conn.unauthenticated_challenges,
            MAX_UNAUTHENTICATED_CHALLENGES - 1
        );
        let auth = authorized(&conn);
        assert!(conn.handle_request(&auth).await.unwrap());
        assert_eq!(conn.unauthenticated_challenges, 0);

        for cseq in 1..=(MAX_UNAUTHENTICATED_CHALLENGES + 1) {
            conn.buf.extend_from_slice(
                format!("OPTIONS /stream RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n").as_bytes(),
            );
        }
        conn.drive().await.unwrap();
        let challenges = conn.unauthenticated_challenges;
        let has_remaining = !conn.buf.is_empty();
        drop(conn);
        (challenges, has_remaining)
    };
    let read_all = async move {
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await.unwrap();
        received
    };
    let ((challenges, has_remaining), received) =
        timeout(WAIT, async { tokio::join!(drive_and_close, read_all) })
            .await
            .unwrap();
    assert_eq!(challenges, MAX_UNAUTHENTICATED_CHALLENGES);
    assert!(has_remaining);
    let text = String::from_utf8(received).unwrap();
    assert_eq!(
        text.matches("RTSP/1.0 401").count(),
        usize::try_from(2 * MAX_UNAUTHENTICATED_CHALLENGES - 1).unwrap()
    );
    assert_eq!(text.matches("RTSP/1.0 200").count(), 1);
}

#[tokio::test]
async fn stalled_tcp_media_write_exits_promptly_on_shutdown() {
    let source = TestSource::new();

    // 1. Already-signaled stop short-circuits write_or_stop, send_rtp, send_report, and drive.
    let (mut conn, _peer, stop) = connection(Arc::clone(&source)).await;
    setup(&mut conn).await;
    play(&mut conn);
    stop.send(true).unwrap();
    conn.out = b"abcd".to_vec();
    assert!(
        !write_or_stop(
            &mut conn.stream,
            &conn.out,
            &mut conn.stop,
            Duration::from_secs(10),
        )
        .await
        .unwrap()
    );
    conn.send_rtp(&packet(13)).await.unwrap();
    assert!(
        conn.session
            .as_ref()
            .unwrap()
            .playing
            .as_ref()
            .unwrap()
            .stats
            .is_none()
    );
    conn.session
        .as_mut()
        .unwrap()
        .playing
        .as_mut()
        .unwrap()
        .stats = Some(SendStats {
        ssrc: 1,
        last_timestamp: 7,
        last_at: Instant::now(),
        packets: 1,
        octets: 1,
    });
    conn.send_report().await.unwrap();
    timeout(WAIT, conn.drive()).await.unwrap().unwrap();

    // 2. Deterministically park write_or_stop on a full send buffer, then fire stop.changed().
    let (mut conn, peer, stop) = connection(Arc::clone(&source)).await;
    socket2::SockRef::from(&conn.stream)
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(&peer)
        .set_recv_buffer_size(4096)
        .unwrap();
    let fill = vec![0_u8; 64 * 1024];
    while conn.stream.try_write(&fill).is_ok() {}
    conn.out = vec![0_u8; 64 * 1024];
    let started = Instant::now();
    let write = write_or_stop(
        &mut conn.stream,
        &conn.out,
        &mut conn.stop,
        Duration::from_secs(10),
    );
    tokio::pin!(write);
    poll_fn(|cx| {
        assert!(write.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    stop.send(true).unwrap();
    assert!(
        !timeout(Duration::from_secs(2), write)
            .await
            .unwrap()
            .unwrap()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn stalled_tcp_media_drive_exits_promptly_on_shutdown() {
    let source = TestSource::new();
    let (mut conn, peer, stop) = connection(Arc::clone(&source)).await;
    Arc::get_mut(&mut conn.shared).unwrap().config.write_timeout = Duration::from_secs(10);
    socket2::SockRef::from(&conn.stream)
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(&peer)
        .set_recv_buffer_size(4096)
        .unwrap();
    setup(&mut conn).await;
    play(&mut conn);
    let fill = vec![0_u8; 64 * 1024];
    while conn.stream.try_write(&fill).is_ok() {}
    for _ in 0..8 {
        source.tx.send(packet(60_000)).unwrap();
    }
    let started = Instant::now();
    let trigger_stop = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(true).unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(conn.drive(), trigger_stop)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn stalled_tcp_control_write_exits_promptly_on_shutdown() {
    let source = TestSource::new();
    let (mut conn, peer, stop) = connection(Arc::clone(&source)).await;
    Arc::get_mut(&mut conn.shared).unwrap().config.write_timeout = Duration::from_secs(10);
    socket2::SockRef::from(&conn.stream)
        .set_send_buffer_size(4096)
        .unwrap();
    socket2::SockRef::from(&peer)
        .set_recv_buffer_size(4096)
        .unwrap();
    let fill = vec![0_u8; 64 * 1024];
    while conn.stream.try_write(&fill).is_ok() {}
    for cseq in 1..=8 {
        conn.buf.extend_from_slice(
            format!("OPTIONS /stream RTSP/1.0\r\nCSeq: {cseq}\r\n\r\n").as_bytes(),
        );
    }
    let started = Instant::now();
    let trigger_stop = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(true).unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(conn.drive(), trigger_stop)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn ipv4_mapped_ipv6_peer_canonicalizes_for_udp_setup_play_and_rtcp() {
    let source = TestSource::new();
    let (mut conn, _peer, stop) = connection_with_addrs(Arc::clone(&source), |addr| {
        let ip = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        SocketAddr::new(ip, addr.port())
    })
    .await;
    assert_eq!(conn.peer.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(conn.local.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

    let describe = conn.describe(&request(b"DESCRIBE /stream RTSP/1.0\r\nCSeq: 1\r\n\r\n"));
    assert_eq!(describe.status, 200);
    let sdp = String::from_utf8(describe.body).unwrap();
    assert!(sdp.contains("IN IP4 127.0.0.1\r\n"));
    assert!(!sdp.contains("::ffff:"));

    let media_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ctrl_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let media_port = media_sock.local_addr().unwrap().port();
    let ctrl_port = ctrl_sock.local_addr().unwrap().port();
    let raw_setup = format!(
        "SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 2\r\n\
         Transport: RTP/AVP;unicast;client_port={media_port}-{ctrl_port}\r\n\r\n"
    );
    assert_eq!(conn.setup(&request(raw_setup.as_bytes())).await.status, 200);
    let udp = conn.session.as_ref().unwrap().udp.as_ref().unwrap();
    assert_eq!(
        udp.media_dest,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), media_port)
    );
    assert_eq!(
        udp.control_dest,
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), ctrl_port)
    );
    let rtcp_addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), udp.server_ports.1);

    play(&mut conn);
    source.push(42);
    source.push(43);

    let before = conn.last_activity;
    let client = async {
        let mut buf = [0_u8; 64];
        for expected_seq in [42_u16, 43_u16] {
            let (len, _) = timeout(WAIT, media_sock.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let seq = RtpHeader::parse(&buf[..len]).unwrap().sequence;
            assert_eq!(seq, expected_seq);
        }
        let (len, _) = timeout(WAIT, ctrl_sock.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(len, 48);
        tokio::time::sleep(Duration::from_millis(5)).await;
        ctrl_sock
            .send_to(&[0x80, 201, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44], rtcp_addr)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(true).unwrap();
    };
    let (result, ()) = timeout(WAIT, async { tokio::join!(conn.drive(), client) })
        .await
        .unwrap();
    result.unwrap();
    assert!(conn.last_activity > before);
}

#[tokio::test]
async fn session_header_clamps_subsecond_timeout_to_one_second() {
    let (mut conn, _peer, _stop) = connection(Arc::clone(&TestSource::new())).await;
    Arc::get_mut(&mut conn.shared)
        .unwrap()
        .config
        .session_timeout = Duration::from_millis(250);
    assert_eq!(
        conn.session_header("0123456789abcdef"),
        "0123456789abcdef;timeout=1"
    );
    Arc::get_mut(&mut conn.shared)
        .unwrap()
        .config
        .session_timeout = Duration::from_secs(60);
    assert_eq!(
        conn.session_header("0123456789abcdef"),
        "0123456789abcdef;timeout=60"
    );
}

#[tokio::test]
async fn setup_selects_first_supported_transport_header() {
    let source = TestSource::new();
    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    let supported = request(
        b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
          Transport: RTP/AVP/TLS;unicast\r\n\
          Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
    );
    let reply = conn.setup(&supported).await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.headers.get("transport"),
        Some("RTP/AVP/TCP;unicast;interleaved=0-1")
    );

    let (mut conn, _peer, _stop) = connection(Arc::clone(&source)).await;
    let unsupported = request(
        b"SETUP /stream/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
          Transport: RTP/AVP/TLS;unicast\r\n\
          Transport: RTP/AVP;multicast\r\n\r\n",
    );
    assert_eq!(conn.setup(&unsupported).await.status, 461);
}

#[tokio::test]
async fn session_id_trims_only_sp_and_htab() {
    let (mut conn, _peer, _stop) = connection(Arc::clone(&TestSource::new())).await;
    setup(&mut conn).await;
    let id = conn.session.as_ref().unwrap().id.clone();

    let tab_play = request(
        format!("PLAY /stream RTSP/1.0\r\nCSeq: 2\r\nSession: \t{id}\t;timeout=60\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(conn.play(&tab_play).status, 200);

    let nbsp_play = request(
        format!("PLAY /stream RTSP/1.0\r\nCSeq: 3\r\nSession: {id}\u{00a0};timeout=60\r\n\r\n")
            .as_bytes(),
    );
    assert_eq!(conn.play(&nbsp_play).status, 454);
}
