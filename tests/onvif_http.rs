//! End-to-end tests of the ONVIF HTTP server over real loopback sockets. Every server binds
//! `127.0.0.1:0`; no fixed ports.

#[cfg(test)]
mod tests {

    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tethercam::onvif::auth::Credentials;
    use tethercam::onvif::auth::digest::DigestAuth;
    use tethercam::onvif::auth::wsse::UsernameToken;
    use tethercam::onvif::http::{HttpLimits, HttpServer};
    use tethercam::onvif::model::example_model;
    use tethercam::onvif::service::{OnvifService, SnapshotError, SnapshotSource};
    use tethercam::onvif::time::{Clock, SystemClock, format_datetime};

    const USER: &str = "operator";
    const PASS: &str = "synthetic-pass";

    fn start(limits: HttpLimits) -> HttpServer {
        let service = OnvifService::new(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            Arc::new(SystemClock),
        )
        .unwrap();
        HttpServer::start("127.0.0.1:0".parse().unwrap(), Arc::new(service), limits).unwrap()
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    struct Reply {
        status: u16,
        headers: String,
        body: String,
    }

    /// Read exactly one response using its `Content-Length`.
    fn read_reply(s: &mut TcpStream) -> Reply {
        let mut buf = Vec::new();
        let mut byte = [0_u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if s.read(&mut byte).unwrap() == 0 {
                break;
            }
            buf.push(byte[0]);
        }
        let head = String::from_utf8(buf).unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0_u8; len];
        s.read_exact(&mut body).unwrap();
        Reply {
            status,
            headers: head,
            body: String::from_utf8(body).unwrap(),
        }
    }

    fn soap_post(path: &str, body: &str, extra_headers: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: 192.0.2.1\r\nContent-Type: application/soap+xml; charset=utf-8\r\n{extra_headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn envelope(header: &str, op: &str) -> String {
        format!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Header>{header}</s:Header><s:Body>{op}</s:Body></s:Envelope>"#
        )
    }

    const GET_PROFILES: &str =
        r#"<trt:GetProfiles xmlns:trt="http://www.onvif.org/ver10/media/wsdl"/>"#;
    const GET_TIME: &str =
        r#"<tds:GetSystemDateAndTime xmlns:tds="http://www.onvif.org/ver10/device/wsdl"/>"#;

    fn token(nonce: &[u8]) -> String {
        let now = SystemClock.now_unix();
        UsernameToken::digest_for(USER, PASS, nonce, &format_datetime(now)).to_header_xml()
    }

    #[test]
    fn preauth_call_over_loopback_reports_local_time() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        s.write_all(soap_post("/onvif/device_service", &envelope("", GET_TIME), "").as_bytes())
            .unwrap();
        let r = read_reply(&mut s);
        assert_eq!(r.status, 200);
        assert!(r.body.contains("<tt:Year>"));
    }

    #[test]
    fn authenticated_get_profiles_on_a_keepalive_connection() {
        let server = start(HttpLimits::default());
        let port = server.local_addr().port();
        let mut s = connect(server.local_addr());
        for i in 0..3 {
            let body = envelope(
                &token(format!("nonce-loop-{i:04}").as_bytes()),
                GET_PROFILES,
            );
            s.write_all(soap_post("/onvif/media_service", &body, "").as_bytes())
                .unwrap();
            let r = read_reply(&mut s);
            assert_eq!(r.status, 200, "{}", r.body);
            assert!(r.headers.contains("Connection: keep-alive"));
            // Advertised URLs follow the address the client connected to, not a configured one.
            assert!(r.body.contains("video_encoder_main"));
        }
        let body = envelope(
            &token(b"nonce-uri-00001"),
            r#"<trt:GetStreamUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl"><trt:ProfileToken>main</trt:ProfileToken></trt:GetStreamUri>"#,
        );
        s.write_all(soap_post("/onvif/media_service", &body, "").as_bytes())
            .unwrap();
        let r = read_reply(&mut s);
        assert!(
            r.body.contains("rtsp://127.0.0.1:8554/live/main"),
            "{}",
            r.body
        );
        assert_ne!(port, 0);
    }

    #[test]
    fn unauthenticated_and_wrong_password_are_refused() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        s.write_all(soap_post("/onvif/media_service", &envelope("", GET_PROFILES), "").as_bytes())
            .unwrap();
        let r = read_reply(&mut s);
        assert_eq!(r.status, 401);
        assert!(
            r.headers
                .contains("WWW-Authenticate: Digest realm=\"tethercam\"")
        );
        assert!(!r.body.contains("Profiles"));

        let bad = UsernameToken::digest_for(
            USER,
            "wrong",
            b"nonce-bad-00001",
            &format_datetime(SystemClock.now_unix()),
        )
        .to_header_xml();
        s.write_all(
            soap_post("/onvif/media_service", &envelope(&bad, GET_PROFILES), "").as_bytes(),
        )
        .unwrap();
        assert_eq!(read_reply(&mut s).status, 400);
    }

    #[test]
    fn http_digest_flow_over_the_wire() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        let body = envelope("", GET_PROFILES);
        s.write_all(soap_post("/onvif/media_service", &body, "").as_bytes())
            .unwrap();
        let r = read_reply(&mut s);
        let challenge = r
            .headers
            .lines()
            .find_map(|l| l.strip_prefix("WWW-Authenticate: "))
            .unwrap()
            .to_owned();
        let auth = DigestAuth::client_response(
            USER,
            PASS,
            "POST",
            "/onvif/media_service",
            &challenge,
            1,
            "cnonce1",
        )
        .unwrap();
        s.write_all(
            soap_post(
                "/onvif/media_service",
                &body,
                &format!("Authorization: {auth}\r\n"),
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(read_reply(&mut s).status, 200);
    }

    #[test]
    fn oversized_body_is_rejected_and_connection_closed() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        s.write_all(b"POST /onvif/device_service HTTP/1.1\r\nContent-Length: 10000000\r\n\r\n")
            .unwrap();
        let r = read_reply(&mut s);
        assert_eq!(r.status, 413);
        assert!(r.headers.contains("Connection: close"));
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        assert_eq!(rest.len(), 0);
    }

    #[test]
    fn garbage_and_hostile_xml_get_400() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        s.write_all(b"\x00\x01\x02 not http\r\n\r\n").unwrap();
        assert_eq!(read_reply(&mut s).status, 400);

        let mut s = connect(server.local_addr());
        let bomb = r#"<?xml version="1.0"?><!DOCTYPE l [<!ENTITY a "aaaa">]><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><x>&a;</x></s:Body></s:Envelope>"#;
        s.write_all(soap_post("/onvif/device_service", bomb, "").as_bytes())
            .unwrap();
        assert_eq!(read_reply(&mut s).status, 400);
    }

    #[test]
    fn unknown_path_is_404_and_server_survives() {
        let server = start(HttpLimits::default());
        let mut s = connect(server.local_addr());
        s.write_all(b"GET /admin HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(read_reply(&mut s).status, 404);
        s.write_all(b"GET /admin HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(read_reply(&mut s).status, 404);
    }

    #[test]
    fn connection_cap_answers_503() {
        let limits = HttpLimits {
            max_connections: 1,
            ..HttpLimits::default()
        };
        let server = start(limits);
        // Hold the only slot open with an idle connection, then confirm it is counted.
        let _held = connect(server.local_addr());
        let mut saw_503 = false;
        for _ in 0..50 {
            let mut s = connect(server.local_addr());
            let mut head = [0_u8; 12];
            if s.read_exact(&mut head).is_ok() && head.starts_with(b"HTTP/1.1 503") {
                saw_503 = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_503);
    }

    /// Trickle `payload` one byte every `gap` and return how long until the server hung up
    /// (a failed write or EOF on read), giving up after `give_up`.
    fn trickle_until_closed(
        addr: SocketAddr, prefix: &[u8], payload: &[u8], gap: Duration, give_up: Duration,
    ) -> Option<Duration> {
        let mut s = connect(addr);
        s.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        s.write_all(prefix).unwrap();
        let started = Instant::now();
        for byte in payload.iter().cycle() {
            if started.elapsed() > give_up {
                return None;
            }
            if s.write_all(&[*byte]).is_err() {
                return Some(started.elapsed());
            }
            let mut probe = [0_u8; 64];
            if let Ok(0) = s.read(&mut probe) {
                return Some(started.elapsed());
            }
            std::thread::sleep(gap);
        }
        None
    }

    fn assert_serves_new_client(addr: SocketAddr) {
        // The slot is released asynchronously when the worker thread exits; poll briefly.
        for _ in 0..50 {
            let mut s = connect(addr);
            s.write_all(soap_post("/onvif/device_service", &envelope("", GET_TIME), "").as_bytes())
                .unwrap();
            if read_reply(&mut s).status == 200 {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("server never served a new client");
    }

    fn short_limits() -> HttpLimits {
        HttpLimits {
            max_connections: 1,
            head_timeout: Duration::from_millis(300),
            body_timeout: Duration::from_millis(300),
            idle_timeout: Duration::from_millis(300),
            write_timeout: Duration::from_millis(300),
            ..HttpLimits::default()
        }
    }

    #[test]
    fn trickled_body_is_cut_at_the_absolute_deadline() {
        // One slot, a declared 64 KiB body, one byte every 50 ms: every read is "fast", but
        // the absolute body deadline (300 ms) must still close the connection.
        let server = start(short_limits());
        let prefix = b"POST /onvif/device_service HTTP/1.1\r\nContent-Length: 65536\r\n\r\n";
        let took = trickle_until_closed(
            server.local_addr(),
            prefix,
            b"a",
            Duration::from_millis(50),
            Duration::from_secs(5),
        )
        .expect("connection was never closed");
        assert!(
            took >= Duration::from_millis(250),
            "closed too early: {took:?}"
        );
        assert!(
            took < Duration::from_secs(3),
            "deadline not enforced: {took:?}"
        );
        assert_serves_new_client(server.local_addr());
    }

    #[test]
    fn trickled_head_is_cut_at_the_absolute_deadline() {
        let server = start(short_limits());
        let took = trickle_until_closed(
            server.local_addr(),
            b"POST /onvif/device_service HTTP/1.1\r\nX-Slow: ",
            b"a",
            Duration::from_millis(50),
            Duration::from_secs(5),
        )
        .expect("connection was never closed");
        assert!(
            took < Duration::from_secs(3),
            "deadline not enforced: {took:?}"
        );
        assert_serves_new_client(server.local_addr());
    }

    #[test]
    fn huge_configured_timeouts_do_not_overflow() {
        let limits = HttpLimits {
            idle_timeout: Duration::MAX,
            head_timeout: Duration::MAX,
            body_timeout: Duration::MAX,
            write_timeout: Duration::MAX,
            ..HttpLimits::default()
        };
        let server = start(limits);
        assert_serves_new_client(server.local_addr());
    }

    #[derive(Debug)]
    struct HugeSnapshot;

    impl SnapshotSource for HugeSnapshot {
        fn snapshot(&self, _token: &str) -> Result<Vec<u8>, SnapshotError> {
            Ok(vec![0xAB; 64 * 1024 * 1024])
        }
    }

    #[test]
    fn client_that_never_reads_is_cut_at_the_write_deadline() {
        // The response is far larger than any socket buffer, so the write blocks. The
        // absolute write deadline must free the only slot.
        let service = OnvifService::new(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            Arc::new(SystemClock),
        )
        .unwrap()
        .with_snapshot_source(Arc::new(HugeSnapshot));
        let server = HttpServer::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(service),
            short_limits(),
        )
        .unwrap();
        let mut s = connect(server.local_addr());
        let target = "/onvif/snapshot/main";
        s.write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .unwrap();
        let challenge = read_reply(&mut s)
            .headers
            .lines()
            .find_map(|l| l.strip_prefix("WWW-Authenticate: "))
            .unwrap()
            .to_owned();
        let auth =
            DigestAuth::client_response(USER, PASS, "GET", target, &challenge, 1, "c").unwrap();
        s.write_all(
            format!("GET {target} HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        // Never read. The held connection is the only slot.
        assert_serves_new_client(server.local_addr());
        drop(s);
    }

    #[test]
    fn idle_keepalive_connection_is_closed() {
        let server = start(short_limits());
        let mut s = connect(server.local_addr());
        let mut rest = Vec::new();
        let started = Instant::now();
        let _ = s.read_to_end(&mut rest);
        assert_eq!(rest.len(), 0);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_serves_new_client(server.local_addr());
    }

    #[test]
    fn shutdown_stops_accepting() {
        let mut server = start(HttpLimits::default());
        let addr = server.local_addr();
        server.shutdown();
        server.shutdown();
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
    }

    fn start_ptz_imaging_server() -> HttpServer {
        use tethercam::onvif::imaging::FakeImagingController;
        use tethercam::onvif::ptz::FakePtzController;

        let ptz = Arc::new(
            FakePtzController::default().with_allowed_profiles(vec!["main".into(), "mjpeg".into()]),
        );
        let imaging = Arc::new(FakeImagingController::default());
        let service = OnvifService::new(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            Arc::new(SystemClock),
        )
        .unwrap()
        .with_ptz(ptz)
        .with_imaging(imaging);
        HttpServer::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(service),
            HttpLimits::default(),
        )
        .unwrap()
    }

    #[test]
    fn ptz_and_imaging_services_enforce_opt_in_and_auth_over_http() {
        use tethercam::onvif::imaging::IMAGING_PATH;
        use tethercam::onvif::ptz::PTZ_PATH;

        let bare = start(HttpLimits::default());
        let mut s = connect(bare.local_addr());
        s.write_all(
            soap_post(
                PTZ_PATH,
                &envelope(
                    "",
                    "<tptz:GetNodes xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\"/>",
                ),
                "",
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(read_reply(&mut s).status, 404);
        s.write_all(soap_post(IMAGING_PATH, &envelope("", "<timg:GetStatus xmlns:timg=\"http://www.onvif.org/ver20/imaging/wsdl\"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetStatus>"), "").as_bytes()).unwrap();
        assert_eq!(read_reply(&mut s).status, 404);

        let server = start_ptz_imaging_server();
        let mut s = connect(server.local_addr());
        let caps_body = envelope(
            "",
            r#"<tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><tds:Category>All</tds:Category></tds:GetCapabilities>"#,
        );
        s.write_all(soap_post("/onvif/device_service", &caps_body, "").as_bytes())
            .unwrap();
        let caps = read_reply(&mut s);
        assert_eq!(caps.status, 200);
        assert!(caps.body.contains("/onvif/ptz_service"));
        assert!(caps.body.contains("/onvif/imaging_service"));

        let get_nodes = r#"<tptz:GetNodes xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"/>"#;
        s.write_all(soap_post(PTZ_PATH, &envelope("", get_nodes), "").as_bytes())
            .unwrap();
        let unauth_ptz = read_reply(&mut s);
        assert_eq!(unauth_ptz.status, 401);
        let challenge = unauth_ptz
            .headers
            .lines()
            .find_map(|l| l.strip_prefix("WWW-Authenticate: "))
            .unwrap()
            .to_owned();

        let digest =
            DigestAuth::client_response(USER, PASS, "POST", PTZ_PATH, &challenge, 1, "c1").unwrap();
        s.write_all(
            soap_post(
                PTZ_PATH,
                &envelope("", get_nodes),
                &format!("Authorization: {digest}\r\n"),
            )
            .as_bytes(),
        )
        .unwrap();
        let nodes = read_reply(&mut s);
        assert_eq!(nodes.status, 200);
        assert!(nodes.body.contains("ptz_node_0"));

        s.write_all(
            soap_post(
                "/onvif/media_service",
                &envelope(&token(b"ptz-http-0001"), GET_PROFILES),
                "",
            )
            .as_bytes(),
        )
        .unwrap();
        let profiles = read_reply(&mut s);
        assert_eq!(profiles.status, 200);
        assert!(profiles.body.contains("ptz_config_0"));
    }

    #[test]
    fn ptz_and_imaging_round_trip_over_loopback_http() {
        use tethercam::onvif::imaging::IMAGING_PATH;
        use tethercam::onvif::ptz::PTZ_PATH;

        let server = start_ptz_imaging_server();
        let mut s = connect(server.local_addr());

        for (i, body) in [
            r#"<tptz:GetServiceCapabilities xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"/>"#,
            r#"<tptz:AbsoluteMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.4" y="-0.3"/><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:SetPreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetName>Window</tptz:PresetName><tptz:PresetToken>p_win</tptz:PresetToken></tptz:SetPreset>"#,
            r#"<tptz:RelativeMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:PanTilt x="-0.2" y="0.1"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:ContinuousMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0.1" y="0.0"/></tptz:Velocity></tptz:ContinuousMove>"#,
            r#"<tptz:Stop xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken></tptz:Stop>"#,
            r#"<tptz:GotoPreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p_win</tptz:PresetToken></tptz:GotoPreset>"#,
            r#"<tptz:GetStatus xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetStatus>"#,
        ]
        .into_iter()
        .enumerate()
        {
            let env = envelope(&token(format!("ptz-http-{i:04}").as_bytes()), body);
            s.write_all(soap_post(PTZ_PATH, &env, "").as_bytes()).unwrap();
            let rep = read_reply(&mut s);
            assert_eq!(rep.status, 200, "step {i}: {}", rep.body);
            if i == 7 {
                assert!(rep.body.contains("x=\"0.4\" y=\"-0.3\""));
            }
        }

        let bad_ptz = envelope(
            &token(b"ptz-http-bad-01"),
            r#"<tptz:AbsoluteMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="2.0" y="0.0"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &bad_ptz, "").as_bytes())
            .unwrap();
        let fault_reply = read_reply(&mut s);
        assert_eq!(fault_reply.status, 400);
        assert!(fault_reply.body.contains("ter:InvalidArgs"));

        for (i, body) in [
            r#"<timg:GetServiceCapabilities xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"/>"#,
            r#"<timg:GetOptions xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetOptions>"#,
            r#"<timg:SetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Brightness>75</tt:Brightness><tt:Exposure><tt:Mode>MANUAL</tt:Mode><tt:ExposureTime>4000</tt:ExposureTime></tt:Exposure></timg:ImagingSettings></timg:SetImagingSettings>"#,
            r#"<timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"#,
            r#"<timg:GetStatus xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetStatus>"#,
        ]
        .into_iter()
        .enumerate()
        {
            let env = envelope(&token(format!("img-http-{i:04}").as_bytes()), body);
            s.write_all(soap_post(IMAGING_PATH, &env, "").as_bytes()).unwrap();
            let rep = read_reply(&mut s);
            assert_eq!(rep.status, 200, "img step {i}: {}", rep.body);
            if i == 3 {
                assert!(rep.body.contains("<tt:Brightness>75</tt:Brightness>"));
                assert!(rep.body.contains("<tt:ExposureTime>4000</tt:ExposureTime>"));
            }
        }
    }

    #[test]
    fn ptz_configuration_options_and_remove_preset_over_http() {
        use tethercam::onvif::ptz::PTZ_PATH;

        let server = start_ptz_imaging_server();
        let mut s = connect(server.local_addr());

        // tptz:GetConfigurationOptions happy path + unknown token fault.
        let opts_req = envelope(
            &token(b"ptz-opts-0001"),
            r#"<tptz:GetConfigurationOptions xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ConfigurationToken>ptz_config_0</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &opts_req, "").as_bytes())
            .unwrap();
        let opts = read_reply(&mut s);
        assert_eq!(opts.status, 200, "{}", opts.body);
        assert!(opts.body.contains("GetConfigurationOptionsResponse"));
        assert!(
            opts.body
                .contains("<tptz:PTZConfigurationOptions><tt:Spaces>")
        );
        let expected_timeout =
            "<tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout>";
        assert!(opts.body.contains(expected_timeout));

        let bad_opts = envelope(
            &token(b"ptz-opts-0002"),
            r#"<tptz:GetConfigurationOptions xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ConfigurationToken>unknown_cfg</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &bad_opts, "").as_bytes())
            .unwrap();
        let bad_opts_rep = read_reply(&mut s);
        assert_eq!(bad_opts_rep.status, 400);
        assert!(bad_opts_rep.body.contains("ter:NoConfig"));

        // tptz:SetPreset -> tptz:RemovePreset -> second RemovePreset returns ter:NoToken.
        let set_req = envelope(
            &token(b"ptz-rem-0001"),
            r#"<tptz:SetPreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p_del</tptz:PresetToken></tptz:SetPreset>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &set_req, "").as_bytes())
            .unwrap();
        assert_eq!(read_reply(&mut s).status, 200);

        let remove_request = envelope(
            &token(b"ptz-rem-0002"),
            r#"<tptz:RemovePreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p_del</tptz:PresetToken></tptz:RemovePreset>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &remove_request, "").as_bytes())
            .unwrap();
        let remove_reply = read_reply(&mut s);
        assert_eq!(remove_reply.status, 200, "{}", remove_reply.body);
        assert!(remove_reply.body.contains("RemovePresetResponse"));

        let rem_again = envelope(
            &token(b"ptz-rem-0003"),
            r#"<tptz:RemovePreset xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p_del</tptz:PresetToken></tptz:RemovePreset>"#,
        );
        s.write_all(soap_post(PTZ_PATH, &rem_again, "").as_bytes())
            .unwrap();
        let rem_missing = read_reply(&mut s);
        assert_eq!(rem_missing.status, 400);
        assert!(rem_missing.body.contains("ter:NoToken"));
    }

    #[test]
    fn device_capabilities_and_services_xsi_nil_over_http() {
        let server = start_ptz_imaging_server();
        let mut s = connect(server.local_addr());

        // tds:GetCapabilities xsi:nil Category parity over HTTP.
        let nil_and_media = envelope(
            "",
            r#"<tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tds:Category xsi:nil="true"/><tds:Category>Media</tds:Category></tds:GetCapabilities>"#,
        );
        s.write_all(soap_post("/onvif/device_service", &nil_and_media, "").as_bytes())
            .unwrap();
        let caps_media = read_reply(&mut s);
        assert_eq!(caps_media.status, 200, "{}", caps_media.body);
        assert!(caps_media.body.contains("<tt:Media>"));
        assert!(!caps_media.body.contains("<tt:Device>"));

        let nil_only = envelope(
            "",
            r#"<tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tds:Category xsi:nil="true"/></tds:GetCapabilities>"#,
        );
        s.write_all(soap_post("/onvif/device_service", &nil_only, "").as_bytes())
            .unwrap();
        let caps_all = read_reply(&mut s);
        assert_eq!(caps_all.status, 200, "{}", caps_all.body);
        assert!(caps_all.body.contains("<tt:Device>"));
        assert!(caps_all.body.contains("<tt:Media>"));
        assert!(caps_all.body.contains("<tt:PTZ>"));

        // tds:GetServices IncludeCapability xsi:nil parity over HTTP.
        let svc_nil = envelope(
            &token(b"dev-svc-0001"),
            r#"<tds:GetServices xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tds:IncludeCapability xsi:nil="true">true</tds:IncludeCapability></tds:GetServices>"#,
        );
        s.write_all(soap_post("/onvif/device_service", &svc_nil, "").as_bytes())
            .unwrap();
        let svc_nil_rep = read_reply(&mut s);
        assert_eq!(svc_nil_rep.status, 200, "{}", svc_nil_rep.body);
        assert!(!svc_nil_rep.body.contains("UsernameToken"));

        let svc_non_nil = envelope(
            &token(b"dev-svc-0002"),
            r#"<tds:GetServices xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tds:IncludeCapability xsi:nil="false">1</tds:IncludeCapability></tds:GetServices>"#,
        );
        s.write_all(soap_post("/onvif/device_service", &svc_non_nil, "").as_bytes())
            .unwrap();
        let svc_non_nil_rep = read_reply(&mut s);
        assert_eq!(svc_non_nil_rep.status, 200, "{}", svc_non_nil_rep.body);
        assert!(svc_non_nil_rep.body.contains("UsernameToken"));
    }

    #[test]
    fn cross_service_xsi_nil_rejections_over_http() {
        use tethercam::onvif::imaging::IMAGING_PATH;
        use tethercam::onvif::ptz::PTZ_PATH;

        let server = start_ptz_imaging_server();
        let mut s = connect(server.local_addr());
        let cases = [
            (
                "/onvif/media_service",
                r#"<trt:GetProfile xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><trt:ProfileToken xsi:nil="true">main</trt:ProfileToken></trt:GetProfile>"#,
                "ter:NoProfile",
            ),
            (
                "/onvif/media_service",
                r#"<trt:GetStreamUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><trt:ProfileToken xsi:nil="1">main</trt:ProfileToken></trt:GetStreamUri>"#,
                "ter:NoProfile",
            ),
            (
                "/onvif/media_service",
                r#"<trt:GetSnapshotUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><trt:ProfileToken xsi:nil="true">main</trt:ProfileToken></trt:GetSnapshotUri>"#,
                "ter:NoProfile",
            ),
            (
                "/onvif/media_service",
                r#"<trt:GetVideoSourceConfiguration xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><trt:ConfigurationToken xsi:nil="true">video_source_config_0</trt:ConfigurationToken></trt:GetVideoSourceConfiguration>"#,
                "ter:NoConfig",
            ),
            (
                "/onvif/media_service",
                r#"<trt:GetVideoEncoderConfiguration xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><trt:ConfigurationToken xsi:nil="1">video_encoder_main</trt:ConfigurationToken></trt:GetVideoEncoderConfiguration>"#,
                "ter:NoConfig",
            ),
            (
                IMAGING_PATH,
                r#"<timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><timg:VideoSourceToken xsi:nil="true">video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"#,
                "ter:SettingsInvalid",
            ),
            (
                IMAGING_PATH,
                r#"<timg:SetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><timg:VideoSourceToken xsi:nil="1">video_source_0</timg:VideoSourceToken><timg:ImagingSettings/></timg:SetImagingSettings>"#,
                "ter:SettingsInvalid",
            ),
            (
                IMAGING_PATH,
                r#"<timg:SetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings xsi:nil="true"><tt:Brightness>50</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>"#,
                "ter:SettingsInvalid",
            ),
            (
                PTZ_PATH,
                r#"<tptz:AbsoluteMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position xsi:nil="true"><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
                "ter:InvalidArgs",
            ),
            (
                PTZ_PATH,
                r#"<tptz:RelativeMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation xsi:nil="true"><tt:Zoom x="0.2"/></tptz:Translation></tptz:RelativeMove>"#,
                "ter:InvalidArgs",
            ),
            (
                PTZ_PATH,
                r#"<tptz:ContinuousMove xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity xsi:nil="true"><tt:Zoom x="0.2"/></tptz:Velocity></tptz:ContinuousMove>"#,
                "ter:InvalidArgs",
            ),
        ];

        for (i, (path, body, expected_subcode)) in cases.into_iter().enumerate() {
            let env = envelope(&token(format!("nil-rej-{i:04}").as_bytes()), body);
            s.write_all(soap_post(path, &env, "").as_bytes()).unwrap();
            let rep = read_reply(&mut s);
            assert_eq!(rep.status, 400, "case {i} ({path}): {}", rep.body);
            assert!(
                rep.body.contains(expected_subcode),
                "case {i} ({path}): {}",
                rep.body
            );
        }
    }

    #[test]
    fn ptz_configuration_options_timeout_follows_continuous_capability() {
        use tethercam::onvif::ptz::{FakePtzController, PTZ_PATH, PtzCapabilities};

        let opts_op = r#"<tptz:GetConfigurationOptions xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ConfigurationToken>ptz_config_0</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#;
        let expected_timeout =
            "<tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout>";

        let with_cont = start_ptz_imaging_server();
        let mut s = connect(with_cont.local_addr());
        let env = envelope(&token(b"ptz-to-true-01"), opts_op);
        s.write_all(soap_post(PTZ_PATH, &env, "").as_bytes())
            .unwrap();
        let rep = read_reply(&mut s);
        assert_eq!(rep.status, 200, "{}", rep.body);
        assert!(rep.body.contains(expected_timeout), "{}", rep.body);

        let mut no_cont_caps = PtzCapabilities::default();
        no_cont_caps.moves.continuous = false;
        let no_cont_service = OnvifService::new(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            Arc::new(SystemClock),
        )
        .unwrap()
        .with_ptz(Arc::new(FakePtzController::new(no_cont_caps)));
        let no_cont = HttpServer::start(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(no_cont_service),
            HttpLimits::default(),
        )
        .unwrap();
        let mut s2 = connect(no_cont.local_addr());
        let env2 = envelope(&token(b"ptz-to-false-1"), opts_op);
        s2.write_all(soap_post(PTZ_PATH, &env2, "").as_bytes())
            .unwrap();
        let rep2 = read_reply(&mut s2);
        assert_eq!(rep2.status, 200, "{}", rep2.body);
        assert!(!rep2.body.contains("PTZTimeout"), "{}", rep2.body);
    }
}
