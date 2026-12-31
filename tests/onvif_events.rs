//! End-to-end tests for the opt-in authenticated ONVIF Events / `PullPoint` service, covering
//! `OnvifService` routing, pre-auth/auth policy, pending camera `503` behavior, bounded limits,
//! and real loopback `HttpServer` long-poll wakeups and shutdown.

#[path = "support/onvif_fixture.rs"]
mod onvif_fixture;

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use tethercam::onvif::auth::Credentials;
    use tethercam::onvif::auth::digest::DigestAuth;
    use tethercam::onvif::auth::wsse::UsernameToken;
    use tethercam::onvif::device::DEVICE_PATH;
    use tethercam::onvif::events::{
        EVENTS_PATH, EventBroker, MAX_CONCURRENT_PULLS, MAX_EVENTS_PER_SUBSCRIPTION,
        MAX_SUBSCRIPTIONS, MOTION_TOPIC, SUBSCRIPTION_PREFIX,
    };
    use tethercam::onvif::http::{HttpLimits, HttpServer};
    use tethercam::onvif::media::SNAPSHOT_PREFIX;
    use tethercam::onvif::model::DeviceModel;
    use tethercam::onvif::service::{
        OnvifService, ServiceRequest, ServiceResponse, SnapshotError, SnapshotSource,
    };
    use tethercam::onvif::soap::{Envelope, NS_DEVICE, NS_EVENTS, NS_WSNT, SoapLimits};
    use tethercam::onvif::time::{Clock, ManualClock, SystemClock, format_datetime};

    const NOW: i64 = 1_750_000_000;
    const USER: &str = "operator";
    const PASS: &str = "synthetic-pass";
    const LOCAL: &str = "192.0.2.10:8080";

    fn example_model() -> DeviceModel {
        super::onvif_fixture::example_model().unwrap()
    }

    #[derive(Debug)]
    struct FakeSnapshots;

    impl SnapshotSource for FakeSnapshots {
        fn snapshot(&self, _token: &str) -> Result<Vec<u8>, SnapshotError> {
            Ok(vec![0xFF, 0xD8, 0xFF, 0xD9])
        }
    }

    fn wsse_header(password: &str, nonce: &[u8], now: i64) -> String {
        UsernameToken::digest_for(USER, password, nonce, &format_datetime(now)).to_header_xml()
    }

    fn soap_envelope(header: &str, body: &str) -> String {
        format!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Header>{header}</s:Header><s:Body>{body}</s:Body></s:Envelope>"#
        )
    }

    fn post(
        service: &OnvifService, path: &str, body: &str, authorization: Option<&str>,
    ) -> ServiceResponse {
        service.handle(&ServiceRequest {
            method: "POST",
            target: path,
            authorization,
            body: body.as_bytes(),
            local: LOCAL.parse::<SocketAddr>().unwrap(),
        })
    }

    fn body_text(resp: &ServiceResponse) -> String {
        String::from_utf8(resp.body.clone()).unwrap()
    }

    fn extract_subscription_path(xml: &str) -> String {
        let env = Envelope::parse(xml.as_bytes(), &SoapLimits::default()).unwrap();
        let addr = env
            .operation
            .child("SubscriptionReference")
            .unwrap()
            .child_text("Address")
            .unwrap();
        let idx = addr.find(SUBSCRIPTION_PREFIX).unwrap();
        addr[idx..].to_owned()
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    fn http_post(path: &str, body: &str) -> String {
        format!(
            "POST {path} HTTP/1.1\r\nHost: 192.0.2.10\r\nContent-Type: application/soap+xml; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    struct HttpReply {
        status: u16,
        headers: String,
        body: Vec<u8>,
    }

    impl HttpReply {
        fn text(&self) -> String {
            String::from_utf8(self.body.clone()).unwrap()
        }
    }

    fn read_reply(stream: &mut TcpStream) -> HttpReply {
        let mut head_bytes = Vec::new();
        let mut byte = [0_u8; 1];
        while !head_bytes.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            head_bytes.push(byte[0]);
        }
        let headers = String::from_utf8(head_bytes).unwrap();
        let status = headers.split(' ').nth(1).unwrap().parse().unwrap();
        let len: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0_u8; len];
        stream.read_exact(&mut body).unwrap();
        HttpReply {
            status,
            headers,
            body,
        }
    }

    #[test]
    fn disabled_default_hides_events_and_returns_404() {
        let clock = Arc::new(ManualClock::new(NOW));
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            clock,
            [7; 32],
        );

        let caps_all = soap_envelope(
            "",
            &format!(
                r#"<tds:GetCapabilities xmlns:tds="{NS_DEVICE}"><tds:Category>All</tds:Category></tds:GetCapabilities>"#
            ),
        );
        let resp = post(&service, DEVICE_PATH, &caps_all, None);
        assert_eq!(resp.status, 200);
        assert!(!body_text(&resp).contains("events_service"));

        let caps_events = soap_envelope(
            "",
            &format!(
                r#"<tds:GetCapabilities xmlns:tds="{NS_DEVICE}"><tds:Category>Events</tds:Category></tds:GetCapabilities>"#
            ),
        );
        let resp = post(&service, DEVICE_PATH, &caps_events, None);
        assert_eq!(resp.status, 400);
        assert!(body_text(&resp).contains("ter:NoSuchService"));

        let services_req = soap_envelope(
            "",
            &format!(r#"<tds:GetServices xmlns:tds="{NS_DEVICE}"/>"#),
        );
        let resp = post(&service, DEVICE_PATH, &services_req, None);
        assert_eq!(resp.status, 200);
        assert!(!body_text(&resp).contains(NS_EVENTS));

        let create_req = soap_envelope(
            &wsse_header(PASS, b"nonce-disabled-01", NOW),
            &format!(r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"/>"#),
        );
        assert_eq!(post(&service, EVENTS_PATH, &create_req, None).status, 404);
        assert_eq!(
            post(
                &service,
                &format!("{SUBSCRIPTION_PREFIX}0123456789abcdef0123456789abcdef"),
                &create_req,
                None,
            )
            .status,
            404
        );
    }

    #[test]
    fn pending_camera_returns_503_before_auth_then_requires_auth_when_ready() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let (service, publisher) =
            OnvifService::pending(Credentials::new(USER, PASS).unwrap(), clock).unwrap();
        let service = service.with_events(broker);

        let props_req = soap_envelope(
            "",
            &format!(r#"<tev:GetEventProperties xmlns:tev="{NS_EVENTS}"/>"#),
        );
        let sub_path = format!("{SUBSCRIPTION_PREFIX}0123456789abcdef0123456789abcdef");

        for path in [EVENTS_PATH, sub_path.as_str()] {
            let waiting = post(&service, path, &props_req, None);
            assert_eq!(waiting.status, 503, "{path}");
            assert_eq!(waiting.body, b"camera not ready");
            assert!(waiting.www_authenticate.is_none());
        }

        publisher.publish(example_model());

        for path in [EVENTS_PATH, sub_path.as_str()] {
            let unauth = post(&service, path, &props_req, None);
            assert_eq!(unauth.status, 401, "{path}");
            assert!(
                unauth
                    .www_authenticate
                    .as_deref()
                    .unwrap()
                    .starts_with("Digest realm=\"tethercam\"")
            );
            assert!(body_text(&unauth).contains("ter:NotAuthorized"));
        }
    }

    #[test]
    fn events_service_capabilities_and_authentication_matrix() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            clock,
            [11; 32],
        )
        .with_events(broker);

        let caps_all = post(
            &service,
            DEVICE_PATH,
            &soap_envelope(
                "",
                &format!(
                    r#"<tds:GetCapabilities xmlns:tds="{NS_DEVICE}"><tds:Category>All</tds:Category></tds:GetCapabilities>"#
                ),
            ),
            None,
        );
        assert_eq!(caps_all.status, 200);
        let caps_text = body_text(&caps_all);
        assert!(caps_text.contains(
            "<tt:Events><tt:XAddr>http://192.0.2.10:8080/onvif/events_service</tt:XAddr>"
        ));
        assert!(caps_text.contains("<tt:WSPullPointSupport>true</tt:WSPullPointSupport>"));
        Envelope::parse(caps_text.as_bytes(), &SoapLimits::default()).unwrap();

        let services_preauth = post(
            &service,
            DEVICE_PATH,
            &soap_envelope(
                "",
                &format!(
                    r#"<tds:GetServices xmlns:tds="{NS_DEVICE}"><tds:IncludeCapability>true</tds:IncludeCapability></tds:GetServices>"#
                ),
            ),
            None,
        );
        let preauth_text = body_text(&services_preauth);
        assert!(preauth_text.contains(NS_EVENTS));
        assert!(!preauth_text.contains("MaxPullPoints"));

        let services_authed = post(
            &service,
            DEVICE_PATH,
            &soap_envelope(
                &wsse_header(PASS, b"nonce-ev-svc-0001", NOW),
                &format!(
                    r#"<tds:GetServices xmlns:tds="{NS_DEVICE}"><tds:IncludeCapability>true</tds:IncludeCapability></tds:GetServices>"#
                ),
            ),
            None,
        );
        let authed_text = body_text(&services_authed);
        assert!(authed_text.contains("MaxPullPoints=\"8\""));
        Envelope::parse(authed_text.as_bytes(), &SoapLimits::default()).unwrap();

        let bad_auth = post(
            &service,
            EVENTS_PATH,
            &soap_envelope(
                &wsse_header("wrong", b"nonce-ev-bad-0001", NOW),
                &format!(r#"<tev:GetEventProperties xmlns:tev="{NS_EVENTS}"/>"#),
            ),
            None,
        );
        assert_eq!(bad_auth.status, 400);
        assert!(body_text(&bad_auth).contains("ter:NotAuthorized"));

        let props_body = soap_envelope(
            "",
            &format!(r#"<tev:GetEventProperties xmlns:tev="{NS_EVENTS}"/>"#),
        );
        let challenge = post(&service, EVENTS_PATH, &props_body, None)
            .www_authenticate
            .unwrap();
        let digest =
            DigestAuth::client_response(USER, PASS, "POST", EVENTS_PATH, &challenge, 1, "cn1")
                .unwrap();
        let props = post(&service, EVENTS_PATH, &props_body, Some(&digest));
        assert_eq!(props.status, 200);
        assert!(body_text(&props).contains("Name=\"IsMotion\""));
        Envelope::parse(&props.body, &SoapLimits::default()).unwrap();
    }

    #[test]
    fn authenticated_pullpoint_lifecycle_over_service() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            clock.clone(),
            [12; 32],
        )
        .with_events(broker.clone());
        let send = |path: &str, nonce: &[u8], now: i64, body: &str| {
            post(
                &service,
                path,
                &soap_envelope(&wsse_header(PASS, nonce, now), body),
                None,
            )
        };
        let pull_xml = format!(
            r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT0S</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
        );

        let created = send(
            EVENTS_PATH,
            b"nonce-ev-sub-0001",
            NOW,
            &format!(
                r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"><tev:InitialTerminationTime>PT60S</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#
            ),
        );
        assert_eq!(created.status, 200);
        let sub_path = extract_subscription_path(&body_text(&created));
        let token = sub_path.strip_prefix(SUBSCRIPTION_PREFIX).unwrap();
        assert!(!format!("{service:?}").contains(token));
        assert!(!format!("{service:?}").contains(PASS));

        let pull_initial = send(&sub_path, b"nonce-ev-pul-0001", NOW, &pull_xml);
        assert_eq!(pull_initial.status, 200);
        let init_text = body_text(&pull_initial);
        assert!(init_text.contains(MOTION_TOPIC));
        assert!(init_text.contains("PropertyOperation=\"Initialized\""));
        assert!(init_text.contains("Name=\"IsMotion\" Value=\"false\""));

        broker.publish_motion(true, NOW + 5);
        let pull_motion = send(&sub_path, b"nonce-ev-pul-0002", NOW, &pull_xml);
        assert_eq!(pull_motion.status, 200);
        let motion_text = body_text(&pull_motion);
        assert!(motion_text.contains("PropertyOperation=\"Changed\""));
        assert!(motion_text.contains("Name=\"IsMotion\" Value=\"true\""));

        clock.advance(10);
        let renew = send(
            &sub_path,
            b"nonce-ev-ren-0001",
            NOW + 10,
            &format!(
                r#"<wsnt:Renew xmlns:wsnt="{NS_WSNT}"><wsnt:TerminationTime>PT120S</wsnt:TerminationTime></wsnt:Renew>"#
            ),
        );
        assert_eq!(renew.status, 200);
        assert!(body_text(&renew).contains(&format_datetime(NOW + 130)));

        let sync = send(
            &sub_path,
            b"nonce-ev-syn-0001",
            NOW + 10,
            &format!(r#"<tev:SetSynchronizationPoint xmlns:tev="{NS_EVENTS}"/>"#),
        );
        assert_eq!(sync.status, 200);

        broker.publish_motion(false, NOW + 12);
        let pull_two = send(&sub_path, b"nonce-ev-pul-0003", NOW + 10, &pull_xml);
        assert_eq!(pull_two.status, 200);
        let two_text = body_text(&pull_two);
        assert_eq!(two_text.matches("<wsnt:NotificationMessage>").count(), 2);
        assert!(two_text.contains("PropertyOperation=\"Initialized\""));
        assert!(two_text.contains("Name=\"IsMotion\" Value=\"false\""));

        let unsub = send(
            &sub_path,
            b"nonce-ev-uns-0001",
            NOW + 10,
            &format!(r#"<wsnt:Unsubscribe xmlns:wsnt="{NS_WSNT}"/>"#),
        );
        assert_eq!(unsub.status, 200);

        let after_unsub = send(&sub_path, b"nonce-ev-pul-0004", NOW + 10, &pull_xml);
        assert_eq!(after_unsub.status, 400);
        assert!(body_text(&after_unsub).contains("ter:NoSubscription"));
    }

    #[test]
    fn bounded_subscriptions_and_queue_overflow_over_service() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new(USER, PASS).unwrap(),
            clock.clone(),
            [13; 32],
        )
        .with_events(broker.clone());

        let mut paths = Vec::new();
        for i in 0..MAX_SUBSCRIPTIONS {
            let nonce = format!("nonce-cap-{i:04}");
            let resp = post(
                &service,
                EVENTS_PATH,
                &soap_envelope(
                    &wsse_header(PASS, nonce.as_bytes(), NOW),
                    &format!(
                        r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"><tev:InitialTerminationTime>PT10S</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#
                    ),
                ),
                None,
            );
            assert_eq!(resp.status, 200);
            paths.push(extract_subscription_path(&body_text(&resp)));
        }

        // 9th live subscription gets MaxPullPoints fault.
        let ninth = post(
            &service,
            EVENTS_PATH,
            &soap_envelope(
                &wsse_header(PASS, b"nonce-cap-0009", NOW),
                &format!(r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"/>"#),
            ),
            None,
        );
        assert_eq!(ninth.status, 500);
        assert!(body_text(&ninth).contains("ter:MaxPullPoints"));

        // Publish > MAX_EVENTS_PER_SUBSCRIPTION events -> oldest dropped, counter incremented.
        for i in 0..(MAX_EVENTS_PER_SUBSCRIPTION + 10) {
            broker.publish_motion(i % 2 == 1, NOW + i64::try_from(i).unwrap());
        }
        assert!(broker.dropped_events() >= 10);
        let drained = post(
            &service,
            &paths[0],
            &soap_envelope(
                &wsse_header(PASS, b"nonce-cap-drain", NOW),
                &format!(r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"/>"#),
            ),
            None,
        );
        assert_eq!(drained.status, 200);
        assert_eq!(
            body_text(&drained)
                .matches("<wsnt:NotificationMessage>")
                .count(),
            MAX_EVENTS_PER_SUBSCRIPTION
        );

        // Expire all 8 subscriptions -> 9th succeeds via eviction.
        clock.advance(15);
        let admitted = post(
            &service,
            EVENTS_PATH,
            &soap_envelope(
                &wsse_header(PASS, b"nonce-cap-after", NOW + 15),
                &format!(r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"/>"#),
            ),
            None,
        );
        assert_eq!(admitted.status, 200);
    }

    fn create_and_drain_http_subscription(addr: SocketAddr, tag: &str) -> String {
        let mut stream = connect(addr);
        let now = SystemClock.now_unix();
        let req = soap_envelope(
            &wsse_header(PASS, format!("nonce-sub-{tag}").as_bytes(), now),
            &format!(r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"/>"#),
        );
        stream
            .write_all(http_post(EVENTS_PATH, &req).as_bytes())
            .unwrap();
        let reply = read_reply(&mut stream);
        let reply_text = reply.text();
        assert_eq!(reply.status, 200, "{reply_text}");
        let path = extract_subscription_path(&reply_text);
        let drain_req = soap_envelope(
            &wsse_header(PASS, format!("nonce-drn-{tag}").as_bytes(), now),
            &format!(
                r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT0S</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
            ),
        );
        stream
            .write_all(http_post(&path, &drain_req).as_bytes())
            .unwrap();
        assert_eq!(read_reply(&mut stream).status, 200);
        path
    }

    fn http_pull(addr: SocketAddr, path: &str, nonce: &str, timeout: &str) -> HttpReply {
        let mut stream = connect(addr);
        let now = SystemClock.now_unix();
        let req = soap_envelope(
            &wsse_header(PASS, nonce.as_bytes(), now),
            &format!(
                r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>{timeout}</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
            ),
        );
        stream.write_all(http_post(path, &req).as_bytes()).unwrap();
        read_reply(&mut stream)
    }

    fn start_http_events_server() -> (EventBroker, HttpServer) {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let broker = EventBroker::new(clock.clone());
        let service = Arc::new(
            OnvifService::new(
                example_model(),
                Credentials::new(USER, PASS).unwrap(),
                clock,
            )
            .unwrap()
            .with_snapshot_source(Arc::new(FakeSnapshots))
            .with_events(broker.clone()),
        );
        let server = HttpServer::start(
            "127.0.0.1:0".parse().unwrap(),
            service,
            HttpLimits::default(),
        )
        .unwrap();
        (broker, server)
    }

    #[test]
    fn http_server_long_poll_wakes_immediately_on_motion() {
        let (broker, mut server) = start_http_events_server();
        let addr = server.local_addr();
        let path = create_and_drain_http_subscription(addr, "wake");
        let handle = thread::spawn(move || http_pull(addr, &path, "nonce-wake-01", "PT10S"));
        while broker.active_pulls() == 0 {
            thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        broker.publish_motion(true, SystemClock.now_unix());
        let reply = handle.join().unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.text().contains("Name=\"IsMotion\" Value=\"true\""));
        assert!(started.elapsed() < Duration::from_secs(2));
        broker.shutdown();
        server.shutdown();
    }

    #[test]
    fn http_server_caps_concurrent_pulls_preserves_snapshots_and_shuts_down_fast() {
        let (broker, mut server) = start_http_events_server();
        let addr = server.local_addr();
        let sub_paths: Vec<String> = (0..=MAX_CONCURRENT_PULLS)
            .map(|i| create_and_drain_http_subscription(addr, &format!("cap-{i}")))
            .collect();

        let mut pull_threads = Vec::new();
        for (i, path) in sub_paths
            .iter()
            .take(MAX_CONCURRENT_PULLS)
            .cloned()
            .enumerate()
        {
            pull_threads.push(thread::spawn(move || {
                http_pull(addr, &path, &format!("nonce-blk-{i}"), "PT10S")
            }));
        }
        while broker.active_pulls() < MAX_CONCURRENT_PULLS {
            thread::sleep(Duration::from_millis(5));
        }

        // 5th PullMessages returns immediate empty 200 without blocking, and active_pulls
        // never exceeds MAX_CONCURRENT_PULLS.
        let fifth_started = Instant::now();
        let fifth_reply = http_pull(
            addr,
            &sub_paths[MAX_CONCURRENT_PULLS],
            "nonce-fifth-01",
            "PT10S",
        );
        assert_eq!(fifth_reply.status, 200);
        assert!(!fifth_reply.text().contains("<wsnt:NotificationMessage>"));
        assert!(fifth_started.elapsed() < Duration::from_secs(2));
        assert_eq!(broker.active_pulls(), MAX_CONCURRENT_PULLS);

        // Authenticated snapshot still succeeds while all 4 PullMessages are blocking.
        let snap_target = format!("{SNAPSHOT_PREFIX}mjpeg");
        let mut snap_stream = connect(addr);
        snap_stream
            .write_all(format!("GET {snap_target} HTTP/1.1\r\nHost: 192.0.2.10\r\n\r\n").as_bytes())
            .unwrap();
        let challenge_reply = read_reply(&mut snap_stream);
        assert_eq!(challenge_reply.status, 401);
        let challenge = challenge_reply
            .headers
            .lines()
            .find_map(|line| line.strip_prefix("WWW-Authenticate: "))
            .unwrap()
            .to_owned();
        let auth =
            DigestAuth::client_response(USER, PASS, "GET", &snap_target, &challenge, 1, "c1")
                .unwrap();
        snap_stream
            .write_all(
                format!(
                    "GET {snap_target} HTTP/1.1\r\nHost: 192.0.2.10\r\nAuthorization: {auth}\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let snap_reply = read_reply(&mut snap_stream);
        assert_eq!(snap_reply.status, 200);
        assert_eq!(snap_reply.body, [0xFF, 0xD8, 0xFF, 0xD9]);
        drop(snap_stream);

        // Shutting down the EventBroker immediately unblocks all 4 PullMessages threads.
        let shutdown_started = Instant::now();
        broker.shutdown();
        for handle in pull_threads {
            assert_eq!(handle.join().unwrap().status, 200);
        }
        server.shutdown();
        assert!(
            shutdown_started.elapsed() < Duration::from_secs(2),
            "shutdown stalled: {:?}",
            shutdown_started.elapsed()
        );
    }

    fn make_manual_events_service() -> (Arc<ManualClock>, EventBroker, Arc<OnvifService>) {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let service = Arc::new(
            OnvifService::with_digest_secret(
                example_model(),
                Credentials::new(USER, PASS).unwrap(),
                clock.clone(),
                [17; 32],
            )
            .with_events(broker.clone()),
        );
        (clock, broker, service)
    }

    fn post_wsse(
        svc: &OnvifService, path: &str, nonce: &[u8], now: i64, body: &str,
    ) -> ServiceResponse {
        post(
            svc,
            path,
            &soap_envelope(&wsse_header(PASS, nonce, now), body),
            None,
        )
    }

    fn create_and_drain_service_sub(svc: &OnvifService, tag: &str, ttl: &str) -> String {
        let created = post_wsse(
            svc,
            EVENTS_PATH,
            format!("nonce-wk-sub-{tag}").as_bytes(),
            NOW,
            &format!(
                r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"><tev:InitialTerminationTime>{ttl}</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#
            ),
        );
        assert_eq!(created.status, 200);
        let path = extract_subscription_path(&body_text(&created));
        let drained = post_wsse(
            svc,
            &path,
            format!("nonce-wk-drn-{tag}").as_bytes(),
            NOW,
            &format!(
                r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT0S</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
            ),
        );
        assert_eq!(drained.status, 200);
        path
    }

    #[test]
    fn blocking_pull_rewaits_on_unrelated_notify_and_wakes_on_unsubscribe() {
        let (_clock, broker, service) = make_manual_events_service();
        let sub_a = create_and_drain_service_sub(&service, "a", "PT10S");
        let sub_b = create_and_drain_service_sub(&service, "b", "PT10S");

        // 1. Unrelated sync point and renew wake the condvar; pull continues waiting until motion.
        let svc_c = service.clone();
        let path_c = sub_a.clone();
        let handle = thread::spawn(move || {
            post_wsse(
                &svc_c,
                &path_c,
                b"nonce-wk-pul-01",
                NOW,
                &format!(
                    r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT5S</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
                ),
            )
        });
        while broker.active_pulls() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            post_wsse(
                &service,
                &sub_b,
                b"nonce-wk-syn-b",
                NOW,
                &format!(r#"<tev:SetSynchronizationPoint xmlns:tev="{NS_EVENTS}"/>"#),
            )
            .status,
            200
        );
        assert_eq!(
            post_wsse(
                &service,
                &sub_a,
                b"nonce-wk-ren-a",
                NOW,
                &format!(
                    r#"<wsnt:Renew xmlns:wsnt="{NS_WSNT}"><wsnt:TerminationTime>PT20S</wsnt:TerminationTime></wsnt:Renew>"#
                ),
            )
            .status,
            200
        );
        thread::sleep(Duration::from_millis(25));
        assert_eq!(broker.active_pulls(), 1);
        broker.publish_motion(true, NOW + 1);
        let resp = handle.join().unwrap();
        assert_eq!(resp.status, 200);
        assert!(body_text(&resp).contains("Name=\"IsMotion\" Value=\"true\""));

        // 2. Unsubscribe wakes a blocked PullMessages immediately with NoSubscription.
        let svc_c = service.clone();
        let path_c = sub_a.clone();
        let handle = thread::spawn(move || {
            post_wsse(
                &svc_c,
                &path_c,
                b"nonce-wk-pul-02",
                NOW,
                &format!(
                    r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT10S</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"#
                ),
            )
        });
        while broker.active_pulls() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let unsub_started = Instant::now();
        assert_eq!(
            post_wsse(
                &service,
                &sub_a,
                b"nonce-wk-uns-a",
                NOW,
                &format!(r#"<wsnt:Unsubscribe xmlns:wsnt="{NS_WSNT}"/>"#),
            )
            .status,
            200
        );
        let unsub_pull = handle.join().unwrap();
        assert_eq!(unsub_pull.status, 400);
        assert!(body_text(&unsub_pull).contains("ter:NoSubscription"));
        assert!(unsub_started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn blocking_pull_wakes_immediately_when_expired_subscription_is_evicted() {
        let (clock, broker, service) = make_manual_events_service();
        let sub_b = create_and_drain_service_sub(&service, "exp", "PT10S");
        let svc_c = service.clone();
        let path_c = sub_b.clone();
        let handle = thread::spawn(move || {
            post_wsse(
                &svc_c,
                &path_c,
                b"nonce-wk-pul-03",
                NOW,
                &format!(
                    r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT10S</tev:Timeout></tev:PullMessages>"#
                ),
            )
        });
        while broker.active_pulls() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let exp_started = Instant::now();
        clock.advance(15);
        assert_eq!(
            post_wsse(
                &service,
                &sub_b,
                b"nonce-wk-uns-b",
                NOW + 15,
                &format!(r#"<wsnt:Unsubscribe xmlns:wsnt="{NS_WSNT}"/>"#),
            )
            .status,
            400
        );
        let exp_pull = handle.join().unwrap();
        assert_eq!(exp_pull.status, 400);
        assert!(body_text(&exp_pull).contains("ter:NoSubscription"));
        assert!(exp_started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn blocking_pull_wait_is_bounded_by_remaining_subscription_ttl() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let service = Arc::new(
            OnvifService::with_digest_secret(
                example_model(),
                Credentials::new(USER, PASS).unwrap(),
                clock.clone(),
                [19; 32],
            )
            .with_events(broker),
        );
        let created = post(
            &service,
            EVENTS_PATH,
            &soap_envelope(
                &wsse_header(PASS, b"nonce-ttl-sub-01", NOW),
                &format!(
                    r#"<tev:CreatePullPointSubscription xmlns:tev="{NS_EVENTS}"><tev:InitialTerminationTime>PT10S</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#
                ),
            ),
            None,
        );
        let path = extract_subscription_path(&body_text(&created));
        assert_eq!(
            post(
                &service,
                &path,
                &soap_envelope(
                    &wsse_header(PASS, b"nonce-ttl-drn-01", NOW),
                    &format!(
                        r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT0S</tev:Timeout></tev:PullMessages>"#
                    ),
                ),
                None,
            )
            .status,
            200
        );
        // Advance clock to 1 second before expiry, then start a 10 s pull while another thread
        // advances the clock by 1 s right after 200 ms so the 1 s TTL-capped wait observes expiry
        // without waiting 10 s.
        clock.advance(9);
        let clock_c = clock.clone();
        let ticker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            clock_c.advance(1);
        });
        let started = Instant::now();
        let resp = post(
            &service,
            &path,
            &soap_envelope(
                &wsse_header(PASS, b"nonce-ttl-pul-01", NOW + 9),
                &format!(
                    r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>PT10S</tev:Timeout></tev:PullMessages>"#
                ),
            ),
            None,
        );
        ticker.join().unwrap();
        assert_eq!(resp.status, 400);
        assert!(body_text(&resp).contains("ter:NoSubscription"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
