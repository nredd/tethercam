//! Real WS-Discovery multicast on the loopback interface only.
//!
//! References:
//! - [WS-Discovery 1.1](https://docs.oasis-open.org/ws-dd/discovery/1.1/os/wsdd-discovery-1.1-spec-os.html)

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use tethercam::onvif::discovery::{
    Config, Datagram, Dispatcher, DispatcherConfig, EndpointReference, Engine, Error, GROUP_V4,
    Interface, Limits, PORT, ServiceAddress, SystemClock, SystemEntropy, Transport, UdpTransport,
};

const ENDPOINT: &str = "urn:uuid:01234567-89ab-4def-8123-456789abcdef";

const PROBE: &str = r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Header><w:MessageID>uuid:11111111-2222-3333-4444-555555555555</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe/></e:Body></e:Envelope>"#;

/// Captured from UniFi Protect `7.3.74` UDP `3702` discovery traffic, with `MessageID` replaced by
/// a synthetic UUID.
const PROBE_UNIFI_PROTECT: &str = r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery" xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><s:Header><a:Action s:mustUnderstand="1">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action><a:MessageID>urn:uuid:01234567-89ab-4def-8123-456789abcdef</a:MessageID><a:ReplyTo><a:Address>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:Address></a:ReplyTo><a:To s:mustUnderstand="1">urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To></s:Header><s:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></s:Body></s:Envelope>"#;

/// Distinct synthetic `MessageID` for `PROBE_HOME_ASSISTANT` so it does not collide with
/// `PROBE_UNIFI_PROTECT` inside the same `Engine` de-duplication window.
const HOME_ASSISTANT_MESSAGE_ID: &str = "urn:uuid:22222222-3333-4444-8555-666666666666";

/// Captured from Home Assistant OS `18.2` (`Core 2026.11.1`, `wsdiscovery`) ONVIF automatic
/// discovery on UDP `3702` (sent identically over IPv4 `239.255.255.250` and IPv6 `ff02::c`), with
/// `MessageID` replaced by [`HOME_ASSISTANT_MESSAGE_ID`].
const PROBE_HOME_ASSISTANT: &str = concat!(
    "<?xml version=\"1.0\" ?>\n",
    "<s:Envelope xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" ",
    "xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" ",
    "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" ",
    "xmlns:dp0=\"http://www.onvif.org/ver10/network/wsdl\">\n",
    "\t<s:Header>\n",
    "\t\t<a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>\n",
    "\t\t<a:MessageID>urn:uuid:22222222-3333-4444-8555-666666666666</a:MessageID>\n",
    "\t\t<a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>\n",
    "\t</s:Header>\n",
    "\t<s:Body>\n",
    "\t\t<d:Probe>\n",
    "\t\t\t<d:Types>dp0:NetworkVideoTransmitter</d:Types>\n",
    "\t\t\t<d:Scopes>onvif://www.onvif.org/Profile/Streaming</d:Scopes>\n",
    "\t\t</d:Probe>\n",
    "\t</s:Body>\n",
    "</s:Envelope>\n",
);

fn recv_from_sender(
    receiver: &mut UdpTransport, sender_addr: SocketAddr, buf: &mut [u8],
) -> Datagram {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let datagram = receiver
            .recv(buf, remaining)
            .unwrap()
            .expect("multicast probe was not received");
        if datagram.source == sender_addr {
            return datagram;
        }
        assert!(
            Instant::now() < deadline,
            "multicast probe was not received"
        );
    }
}

fn assert_no_duplicate_from_sender(receiver: &mut UdpTransport, sender_addr: SocketAddr) {
    let mut drain_buf = [0; 4096];
    let deadline = Instant::now() + Duration::from_millis(25);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let Some(datagram) = receiver.recv(&mut drain_buf, remaining).unwrap() else {
            return;
        };
        assert_ne!(
            datagram.source, sender_addr,
            "deduplicated multicast interface must not deliver a duplicate probe"
        );
    }
}

fn recv_matching_reply(sender: &UdpSocket, expected_message_id: &str) -> String {
    let endpoint_tag = format!("<a:Address>{ENDPOINT}</a:Address>");
    let relates_to_tag = format!("<a:RelatesTo>{expected_message_id}</a:RelatesTo>");
    let mut buf = [0; 4096];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "matching multicast ProbeMatches reply was not received"
        );
        // Clamp above zero microseconds so POSIX SO_RCVTIMEO never interprets it as infinite.
        sender
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
            .unwrap();
        let (len, _) = sender
            .recv_from(&mut buf)
            .expect("matching multicast ProbeMatches reply was not received");
        if let Ok(response) = std::str::from_utf8(&buf[..len])
            && response.contains(&endpoint_tag)
            && response.contains(&relates_to_tag)
        {
            return response.to_owned();
        }
    }
}

fn round_trip_probe(
    receiver: &mut UdpTransport, sender: &UdpSocket, engine: &mut Engine<SystemEntropy>,
    probe: &str, expected_message_id: &str, send_slot: Option<usize>,
) -> String {
    let sender_addr = sender.local_addr().unwrap();
    let mut buf = [0; 4096];
    sender.send_to(probe.as_bytes(), (GROUP_V4, PORT)).unwrap();
    let datagram = recv_from_sender(receiver, sender_addr, &mut buf);
    assert_eq!(&buf[..datagram.len], probe.as_bytes());
    let reply = engine
        .handle(Instant::now(), datagram.source, &buf[..datagram.len])
        .unwrap();
    assert_no_duplicate_from_sender(receiver, sender_addr);
    receiver
        .send(
            send_slot.unwrap_or(reply.interface),
            reply.dest,
            &reply.payload,
        )
        .unwrap();
    recv_matching_reply(sender, expected_message_id)
}

#[test]
fn multicast_probe_round_trip_on_loopback() {
    let interface = Interface {
        addr: Ipv4Addr::LOCALHOST.into(),
        prefix_len: 8,
        index: 0,
    };
    let mut receiver = match UdpTransport::bind(&[interface]) {
        Ok(receiver) => receiver,
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::AddrNotAvailable
            ) =>
        {
            writeln!(io::stderr(), "Skipping loopback multicast: {error}").unwrap();
            return;
        }
        Err(error) => panic!("multicast setup failed: {error}"),
    };
    let sender = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    sender
        .bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))
        .unwrap();
    sender.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
    sender.set_multicast_loop_v4(true).unwrap();
    sender.set_multicast_ttl_v4(1).unwrap();
    let sender: UdpSocket = sender.into();

    let config = Config::new(
        EndpointReference::parse(ENDPOINT).unwrap(),
        vec!["onvif://www.onvif.org/Profile/Streaming".to_owned()],
        vec![interface],
        ServiceAddress {
            port: 8080,
            path: "/onvif/device_service".to_owned(),
        },
    )
    .unwrap();
    let mut engine = Engine::new(config, SystemEntropy::default());

    let response = round_trip_probe(
        &mut receiver,
        &sender,
        &mut engine,
        PROBE,
        "uuid:11111111-2222-3333-4444-555555555555",
        None,
    );
    assert!(response.contains("ProbeMatches"));
    assert!(response.contains("uuid:11111111-2222-3333-4444-555555555555"));
    assert!(response.contains("http://127.0.0.1:8080/onvif/device_service"));

    // Duplicate entries for the same multicast interface share one socket and deliver once;
    // send through usable slot 1 to exercise the shared-socket mapping over real UDP.
    assert_eq!(
        receiver.rebind(&[interface, interface]).unwrap(),
        [true, true]
    );
    let response = round_trip_probe(
        &mut receiver,
        &sender,
        &mut engine,
        PROBE_UNIFI_PROTECT,
        ENDPOINT,
        Some(1),
    );
    assert!(response.contains("ProbeMatches"));
    assert!(response.contains(&format!("<a:RelatesTo>{ENDPOINT}</a:RelatesTo>")));
    assert!(response.contains(&format!("<a:Address>{ENDPOINT}</a:Address>")));
    assert!(response.contains("http://127.0.0.1:8080/onvif/device_service"));
    assert!(response.contains("onvif://www.onvif.org/Profile/Streaming"));

    assert_eq!(PROBE_HOME_ASSISTANT.len(), 666);
    let response = round_trip_probe(
        &mut receiver,
        &sender,
        &mut engine,
        PROBE_HOME_ASSISTANT,
        HOME_ASSISTANT_MESSAGE_ID,
        Some(1),
    );
    assert!(response.contains("http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches"));
    assert!(!response.contains("ws-dd/ns/discovery/2009/01"));
    assert!(response.contains(&format!(
        "<a:RelatesTo>{HOME_ASSISTANT_MESSAGE_ID}</a:RelatesTo>"
    )));
    assert!(response.contains(&format!("<a:Address>{ENDPOINT}</a:Address>")));
    assert!(response.contains("http://127.0.0.1:8080/onvif/device_service"));
    assert!(response.contains("onvif://www.onvif.org/Profile/Streaming"));
}

fn loopback_multicast_sender() -> UdpSocket {
    let sender = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    sender
        .bind(&SockAddr::from(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))
        .unwrap();
    sender.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
    sender.set_multicast_loop_v4(true).unwrap();
    sender.set_multicast_ttl_v4(1).unwrap();
    sender.into()
}

fn collect_probe_replies(sender: &UdpSocket, msg_id: &str, window: Duration) -> Vec<String> {
    let mut found = Vec::new();
    let mut buf = [0; 4096];
    let deadline = Instant::now() + window;
    let relates = format!("<a:RelatesTo>{msg_id}</a:RelatesTo>");
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return found;
        }
        sender
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
            .unwrap();
        let Ok((len, _)) = sender.recv_from(&mut buf) else {
            return found;
        };
        if let Ok(text) = std::str::from_utf8(&buf[..len])
            && text.contains(&relates)
        {
            found.push(text.to_owned());
        }
    }
}

#[test]
fn shared_dispatcher_round_trips_multiple_endpoints_on_loopback() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const ENDPOINT_A: &str = "urn:uuid:01234567-89ab-4def-8123-456789abcde1";
    const ENDPOINT_B: &str = "urn:uuid:01234567-89ab-4def-8123-456789abcde2";
    const ENDPOINT_C: &str = "urn:uuid:01234567-89ab-4def-8123-456789abcde3";

    let interface = Interface {
        addr: Ipv4Addr::LOCALHOST.into(),
        prefix_len: 8,
        index: 0,
    };
    let receiver = match UdpTransport::bind(&[interface]) {
        Ok(receiver) => receiver,
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::AddrNotAvailable
            ) =>
        {
            writeln!(io::stderr(), "Skipping loopback multicast: {error}").unwrap();
            return;
        }
        Err(error) => panic!("multicast setup failed: {error}"),
    };
    let ep = |uuid: &str, port: u16| {
        Config::new(
            EndpointReference::parse(uuid).unwrap(),
            vec!["onvif://www.onvif.org/Profile/Streaming".to_owned()],
            vec![interface],
            ServiceAddress {
                port,
                path: "/onvif/device_service".to_owned(),
            },
        )
        .unwrap()
    };
    let d_cfg = DispatcherConfig::new(vec![
        ep(ENDPOINT_A, 8081),
        ep(ENDPOINT_B, 8082),
        ep(ENDPOINT_C, 8083),
    ])
    .unwrap()
    // Other discovery tests run concurrently on loopback and share source IP 127.0.0.1.
    .with_limits(Limits {
        global_burst: 64,
        source_burst: 32,
        ..Limits::default()
    });
    let (mut dispatcher, mut handles) =
        Dispatcher::new(d_cfg, SystemEntropy::default(), receiver, SystemClock);
    let handle_c = handles.pop().unwrap();
    let handle_b = handles.pop().unwrap();
    let handle_a = handles.pop().unwrap();
    handle_a.activate();
    handle_b.activate();

    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let thread = std::thread::spawn(move || dispatcher.run(&worker_stop));
    let sender = loopback_multicast_sender();
    let window = Duration::from_millis(900);

    let id1 = "uuid:33333333-4444-4555-8666-777777777771";
    let probe1 = PROBE.replace("uuid:11111111-2222-3333-4444-555555555555", id1);
    sender.send_to(probe1.as_bytes(), (GROUP_V4, PORT)).unwrap();
    let first = collect_probe_replies(&sender, id1, window);
    assert!(
        first
            .iter()
            .any(|r| r.contains(ENDPOINT_A) && r.contains(":8081/")),
        "missing A: {first:?}"
    );
    assert!(
        first
            .iter()
            .any(|r| r.contains(ENDPOINT_B) && r.contains(":8082/")),
        "missing B: {first:?}"
    );
    assert!(
        !first.iter().any(|r| r.contains(ENDPOINT_C)),
        "dormant C must not answer: {first:?}"
    );

    drop(handle_a);
    let second = wait_for_only_b(&sender, window, ENDPOINT_A, ENDPOINT_B);
    assert!(
        second
            .iter()
            .any(|r| r.contains(ENDPOINT_B) && r.contains(":8082/")),
        "missing B after A dropped: {second:?}"
    );
    assert!(
        !second.iter().any(|r| r.contains(ENDPOINT_A)),
        "stopped A must not answer: {second:?}"
    );

    drop(handle_b);
    drop(handle_c);
    stop.store(true, Ordering::SeqCst);
    thread.join().unwrap().unwrap();
}

fn wait_for_only_b(
    sender: &UdpSocket, window: Duration, stopped: &str, active: &str,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut replies = Vec::new();
    for attempt in 0..8_u8 {
        let id = format!("uuid:33333333-4444-4555-8666-77777777778{attempt}");
        let probe = PROBE.replace("uuid:11111111-2222-3333-4444-555555555555", &id);
        sender.send_to(probe.as_bytes(), (GROUP_V4, PORT)).unwrap();
        replies = collect_probe_replies(sender, &id, window);
        let a_gone = !replies.iter().any(|r| r.contains(stopped));
        let b_present = replies
            .iter()
            .any(|r| r.contains(active) && r.contains(":8082/"));
        if a_gone && b_present {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "stopped A kept answering or B disappeared: {replies:?}"
        );
    }
    replies
}
