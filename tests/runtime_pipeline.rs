//! Real network/media/actor integration, entirely over synthetic Sony USB transactions.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[cfg(test)]
use tethercam as camera_api;
#[cfg(test)]
#[path = "support/runtime_client.rs"]
mod client;
#[cfg(test)]
#[path = "support/runtime_client_properties.rs"]
mod client_properties;

#[cfg(test)]
mod suite {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
    use tethercam::config::{Config, Secret};
    use tethercam::media::{Encoder, EncoderConfig, Profile, SoftwareH264Encoder, annexb};
    use tethercam::ptp::session::{Session, SessionConfig, code};
    use tethercam::rtp::{Header, jpeg::JpegInfo};
    use tethercam::supervisor::{CameraFactory, OpenError};
    use tethercam::transport::sim::{
        SimCamera,
        sony::{SonySimConfig, sony_camera},
    };
    use tethercam::transport::{Endpoint, sim::Fault};
    use tokio::io::AsyncWriteExt;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::client::{Client, PASSWORD, USER, annex_b, authorization, nonce};
    const WAIT: Duration = Duration::from_secs(15);

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        seeded_jpeg(width, height, 0x1234_5678)
    }

    fn seeded_jpeg(width: u16, height: u16, mut state: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        let rgb: Vec<_> = (0..usize::from(width) * usize::from(height) * 3)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                u8::try_from(state >> 24).unwrap()
            })
            .collect();
        let mut encoder = JpegEncoder::new(&mut bytes, 85);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder.encode(&rgb, width, height, ColorType::Rgb).unwrap();
        bytes
    }

    struct Factory {
        cameras: VecDeque<SimCamera>,
        released: Arc<Mutex<Vec<SimCamera>>>,
    }
    impl CameraFactory for Factory {
        type Camera = SimCamera;
        type Session = tethercam::ptp::session::Session<Self::Camera>;

        fn session(
            &self, camera: Self::Camera, mut cfg: tethercam::ptp::session::SessionConfig,
            clock: fn() -> std::time::Instant,
        ) -> Self::Session {
            let _ = &mut cfg;
            Self::Session::new(camera, cfg).with_clock(clock)
        }
        fn recover(&self, session: Self::Session) -> Self::Camera {
            session.into_transport()
        }

        fn connect(&mut self) -> impl Future<Output = Result<Option<SimCamera>, OpenError>> + Send {
            std::future::ready(Ok(self.cameras.pop_front()))
        }
        fn release(&mut self, camera: SimCamera) {
            self.released.lock().unwrap().push(camera);
        }
        fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
            tokio::time::sleep(delay)
        }
    }

    // Observe normal explicit ready output, not a replacement pipeline callback.
    struct Ready(Option<oneshot::Sender<()>>);
    impl Write for Ready {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.starts_with(b"Serving")
                && let Some(tx) = self.0.take()
            {
                let _ = tx.send(());
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Cameras the test hands over while the service runs, as a USB hot-plug would.
    struct Hotplug {
        queue: Arc<Mutex<VecDeque<SimCamera>>>,
        released: Arc<Mutex<Vec<SimCamera>>>,
    }
    impl CameraFactory for Hotplug {
        type Camera = SimCamera;
        type Session = tethercam::ptp::session::Session<Self::Camera>;

        fn session(
            &self, camera: Self::Camera, cfg: tethercam::ptp::session::SessionConfig,
            clock: fn() -> std::time::Instant,
        ) -> Self::Session {
            Self::Session::new(camera, cfg).with_clock(clock)
        }
        fn recover(&self, session: Self::Session) -> Self::Camera {
            session.into_transport()
        }
        fn connect(&mut self) -> impl Future<Output = Result<Option<SimCamera>, OpenError>> + Send {
            std::future::ready(Ok(self.queue.lock().unwrap().pop_front()))
        }
        fn release(&mut self, camera: SimCamera) {
            self.released.lock().unwrap().push(camera);
        }
        fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
            tokio::time::sleep(delay.min(Duration::from_millis(200)))
        }
    }

    /// Fires on the "waiting" line, i.e. once the listeners are bound with no camera.
    struct Listening(Option<oneshot::Sender<()>>);
    impl Write for Listening {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.starts_with(b"Listening")
                && let Some(tx) = self.0.take()
            {
                let _ = tx.send(());
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn cfg() -> Config {
        let mut cfg = Config::generate().unwrap();
        cfg.rtsp_address = "127.0.0.1".parse().unwrap();
        cfg.onvif_address = cfg.rtsp_address;
        let rtsp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        cfg.rtsp_port = rtsp.local_addr().unwrap().port();
        cfg.onvif_port = http.local_addr().unwrap().port();
        cfg.credentials.username = Secret::new(USER.into());
        cfg.credentials.password = Secret::new(PASSWORD.into());
        cfg
    }

    async fn soap(cfg: &Config, operation: &str) -> String {
        soap_at(
            cfg,
            "/onvif/media_service",
            "xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"",
            operation,
        )
        .await
    }

    async fn soap_at(cfg: &Config, path: &str, xmlns: &str, operation: &str) -> String {
        let mut http = Client::open(SocketAddr::new(cfg.onvif_address, cfg.onvif_port))
            .await
            .unwrap();
        let body = format!(
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" {xmlns}><s:Body>{operation}</s:Body></s:Envelope>"
        );
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\n",
            body.len()
        );
        http.socket
            .write_all(format!("{head}\r\n{body}").as_bytes())
            .await
            .unwrap();
        let challenge = http.reply().await.unwrap();
        assert_eq!(challenge.status, 401);
        let authorization = authorization(
            "POST",
            path,
            nonce(challenge.header("www-authenticate").unwrap()).unwrap(),
            1,
        );
        http.socket
            .write_all(
                format!("{head}Authorization: {authorization}\r\nConnection: close\r\n\r\n{body}")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let reply = http.reply().await.unwrap();
        assert_eq!(reply.status, 200);
        String::from_utf8(reply.body).unwrap()
    }

    async fn uri(cfg: &Config, operation: &str, token: &str) -> String {
        let body = soap(
            cfg,
            &format!(
                "<trt:{operation}><trt:ProfileToken>{token}</trt:ProfileToken></trt:{operation}>"
            ),
        )
        .await;
        let document = roxmltree::Document::parse(&body).unwrap();
        document
            .descendants()
            .find(|n| n.tag_name().name() == "Uri")
            .unwrap()
            .text()
            .unwrap()
            .into()
    }

    async fn snapshot(cfg: &Config, still: &[u8]) {
        let uri = uri(cfg, "GetSnapshotUri", "main").await;
        let address = SocketAddr::new(cfg.onvif_address, cfg.onvif_port);
        let path = uri.strip_prefix(&format!("http://{address}")).unwrap();
        let mut http = Client::open(address).await.unwrap();
        http.socket
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let challenge = http.reply().await.unwrap();
        assert_eq!(challenge.status, 401);
        let authorization = authorization(
            "GET",
            path,
            nonce(challenge.header("www-authenticate").unwrap()).unwrap(),
            1,
        );
        http.socket.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {authorization}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let reply = http.reply().await.unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, still);
    }

    fn inspect_h264(cfg: &Config, packets: &[Vec<u8>]) {
        let access_unit = annex_b(packets).unwrap();
        let nals: Vec<_> = annexb::nal_units(&access_unit).collect();
        let kinds: Vec<_> = nals
            .iter()
            .filter_map(|n| annexb::nal_unit_type(n))
            .collect();
        assert!(kinds.contains(&7));
        assert!(kinds.contains(&8));
        assert!(kinds.contains(&5));
        let encoder = SoftwareH264Encoder::configure(EncoderConfig {
            width: 64,
            height: 48,
            fps: cfg.streams.frame_rate,
            bitrate_bps: cfg.streams.bitrate,
            keyframe_interval: cfg.streams.frame_rate * 2,
            profile: Profile::Baseline,
        })
        .unwrap();
        assert_eq!(
            nals.iter()
                .find(|n| annexb::nal_unit_type(n) == Some(7))
                .copied()
                .unwrap(),
            encoder.sps()
        );
        assert!(packets.len() > 3); // The noisy scene exercises actual FU-A fragmentation.
    }

    fn inspect_jpeg(original: &[u8], packets: &[Vec<u8>]) {
        let expected = JpegInfo::parse(original).unwrap();
        let mut scan = Vec::new();
        for (index, packet) in packets.iter().enumerate() {
            let header = Header::decode(packet).unwrap();
            assert_eq!(header.payload_type, 26);
            let payload = &packet[12..];
            let offset =
                usize::try_from(u32::from_be_bytes([0, payload[1], payload[2], payload[3]]))
                    .unwrap();
            assert_eq!(offset, scan.len());
            assert_eq!(payload[4], 1);
            assert_eq!((payload[6], payload[7]), (8, 6));
            let skip = if index == 0 {
                assert_eq!(&payload[12..76], expected.tables()[0]);
                assert_eq!(&payload[76..140], expected.tables()[1]);
                140
            } else {
                8
            };
            scan.extend_from_slice(&payload[skip..]);
        }
        assert_eq!(scan, expected.scan);
        assert!(packets.len() > 1);
    }

    async fn consume(cfg: &Config, live: &[u8], still: &[u8], released: &Mutex<Vec<SimCamera>>) {
        let interfaces = soap_at(
            cfg,
            "/onvif/device_service",
            "xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"",
            "<tds:GetNetworkInterfaces/>",
        )
        .await;
        assert!(interfaces.contains("token=\"default\""), "{interfaces}");
        let [first, b1, b2, b3, b4, b5, ..] = *cfg.endpoint_uuid.as_bytes();
        let expected_fallback_mac = format!(
            "{:02x}:{b1:02x}:{b2:02x}:{b3:02x}:{b4:02x}:{b5:02x}",
            (first | 0x02) & 0xfe
        );
        assert!(
            interfaces.contains(&format!(
                "<tt:HwAddress>{expected_fallback_mac}</tt:HwAddress>"
            )),
            "{interfaces}"
        );
        let profiles = soap(cfg, "<trt:GetProfiles/>").await;
        assert!(profiles.contains("token=\"main\""));
        assert!(profiles.contains("token=\"mjpeg\""));
        let main_uri = uri(cfg, "GetStreamUri", "main").await;
        let jpeg_uri = uri(cfg, "GetStreamUri", "mjpeg").await;
        let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
        assert_eq!(main_uri, format!("rtsp://{addr}/live/main"));
        assert_eq!(jpeg_uri, format!("rtsp://{addr}/live/mjpeg"));
        let mut main = Client::open(addr).await.unwrap();
        main.authenticate(&main_uri).await.unwrap();
        let sdp = main.request("DESCRIBE", &main_uri, "").await.unwrap();
        assert_eq!(sdp.status, 200);
        assert!(String::from_utf8(sdp.body).unwrap().contains("H264/90000"));
        let mut mjpeg = Client::open(addr).await.unwrap();
        mjpeg.authenticate(&jpeg_uri).await.unwrap();
        let sdp = mjpeg.request("DESCRIBE", &jpeg_uri, "").await.unwrap();
        assert!(String::from_utf8(sdp.body).unwrap().contains("JPEG/90000"));
        main.play(&main_uri).await.unwrap();
        mjpeg.play(&jpeg_uri).await.unwrap();
        inspect_h264(cfg, &main.frame(96).await.unwrap());
        inspect_jpeg(live, &mjpeg.frame(26).await.unwrap());
        let expected = if cfg.streams.full_resolution_snapshot {
            still
        } else {
            live
        };
        snapshot(cfg, expected).await;
        timeout(WAIT, async {
            while released.lock().unwrap().is_empty() {
                let _ = main.frame(96).await.unwrap();
            }
        })
        .await
        .unwrap();
        let _after_reconnect = main.frame(96).await.unwrap();
    }

    async fn run_with_clients<F, C, T>(
        limit: Duration, server: F, clients: C,
    ) -> Result<T, tethercam::supervisor::RunError>
    where
        F: Future<Output = Result<T, tethercam::supervisor::RunError>> + Unpin,
        C: Future<Output = ()>,
    {
        let mut server = server;
        timeout(limit, async {
            tokio::select! {
                biased;
                result = &mut server => match result {
                    Err(error) => Err(error),
                    Ok(_) => panic!("server stopped before clients completed"),
                },
                () = clients => server.await,
            }
        })
        .await
        .unwrap()
    }

    async fn retry_bind<T, F, Fut>(mut run: F) -> Result<T, tethercam::supervisor::RunError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, tethercam::supervisor::RunError>>,
    {
        for attempt in 0..8 {
            match run().await {
                Err(tethercam::supervisor::RunError::Rtsp(tethercam::rtsp::ServerError::Bind(
                    error,
                ))) if error.kind() == std::io::ErrorKind::AddrInUse && attempt < 7 => {}
                Err(tethercam::supervisor::RunError::Http(
                    tethercam::onvif::http::ServerError::Bind(error),
                )) if error.kind() == std::io::ErrorKind::AddrInUse && attempt < 7 => {}
                result => return result,
            }
        }
        unreachable!()
    }

    #[tokio::test]
    async fn bind_retry_is_bounded_and_only_retries_address_in_use() {
        use std::io::{Error, ErrorKind};
        use tethercam::supervisor::RunError;

        let mut attempts = 0;
        let result = retry_bind(|| {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(RunError::Rtsp(tethercam::rtsp::ServerError::Bind(
                    Error::from(ErrorKind::AddrInUse),
                )))
            } else {
                Ok(())
            })
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(attempts, 2);

        let mut attempts = 0;
        let result: Result<(), _> = retry_bind(|| {
            attempts += 1;
            std::future::ready(Err(RunError::Http(
                tethercam::onvif::http::ServerError::Bind(Error::from(ErrorKind::AddrInUse)),
            )))
        })
        .await;
        assert!(matches!(result, Err(RunError::Http(_))));
        assert_eq!(attempts, 8);

        let mut attempts = 0;
        let result: Result<(), _> = retry_bind(|| {
            attempts += 1;
            std::future::ready(Err(RunError::Rtsp(tethercam::rtsp::ServerError::Bind(
                Error::from(ErrorKind::PermissionDenied),
            ))))
        })
        .await;
        assert!(matches!(result, Err(RunError::Rtsp(_))));
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn both_authenticated_mounts_snapshot_reconnect_and_close() {
        Box::pin(retry_bind(|| scenario(false))).await.unwrap();
    }

    #[tokio::test]
    async fn opt_in_full_resolution_snapshots_serve_the_still() {
        Box::pin(retry_bind(|| scenario(true))).await.unwrap();
    }

    async fn scenario(full_resolution: bool) -> Result<(), tethercam::supervisor::RunError> {
        let mut cfg = cfg();
        cfg.streams.full_resolution_snapshot = full_resolution;
        let live = jpeg(64, 48);
        let still = jpeg(128, 96);
        let sim = SonySimConfig {
            warmup_reads: 0,
            live_view_jpeg: live.clone(),
            still: still.clone(),
            ..SonySimConfig::default()
        };
        let mut first = sony_camera(sim.clone());
        first.inject(Endpoint::BulkOut, 80, Fault::Disconnect);
        let released = Arc::new(Mutex::new(Vec::new()));
        let factory = Factory {
            cameras: VecDeque::from([first, sony_camera(sim)]),
            released: Arc::clone(&released),
        };
        let (stop, stopped) = oneshot::channel();
        let (ready, ready_rx) = oneshot::channel();
        let server = Box::pin(async {
            tethercam::supervisor::serve(
                factory,
                &cfg,
                None,
                async {
                    let _ = stopped.await;
                },
                &mut Ready(Some(ready)),
            )
            .await
        });
        let clients = async {
            ready_rx.await.unwrap();
            consume(&cfg, &live, &still, &released).await;
            stop.send(()).unwrap();
        };
        Box::pin(run_with_clients(Duration::from_secs(30), server, clients)).await?;
        let healthy = {
            let mut cameras = released.lock().unwrap();
            assert_eq!(cameras.len(), 2);
            cameras.pop().unwrap()
        };
        assert_eq!(healthy.reset_count(), 0);
        assert_eq!(
            healthy
                .commands()
                .iter()
                .filter(|c| c.code == code::CLOSE_SESSION)
                .count(),
            1
        );
        let mut session = Session::new(healthy, SessionConfig::default());
        session.open().await.unwrap();
        session.close().await.unwrap();
        assert_eq!(session.transport().reset_count(), 0);
        Ok(())
    }
    /// An authenticated `GET` on the ONVIF port; returns status and body.
    async fn authed_get(cfg: &Config, path: &str) -> (u16, String) {
        let address = SocketAddr::new(cfg.onvif_address, cfg.onvif_port);
        let mut http = Client::open(address).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
        http.socket
            .write_all(format!("{request}\r\n").as_bytes())
            .await
            .unwrap();
        let challenge = http.reply().await.unwrap();
        assert_eq!(challenge.status, 401);
        let authorization = authorization(
            "GET",
            path,
            nonce(challenge.header("www-authenticate").unwrap()).unwrap(),
            1,
        );
        http.socket
            .write_all(
                format!("{request}Authorization: {authorization}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let reply = http.reply().await.unwrap();
        (reply.status, String::from_utf8(reply.body).unwrap())
    }

    /// Poll the status endpoint until the camera state is `state`.
    async fn wait_for_state(cfg: &Config, state: &str) {
        let wanted = format!("\"camera\":\"{state}\"");
        timeout(WAIT, async {
            loop {
                let (status, body) = authed_get(cfg, "/tethercam/status").await;
                assert_eq!(status, 200);
                if body.contains(&wanted) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("status never became {state}"));
    }

    /// `DESCRIBE` on a fresh authenticated connection; returns the reply.
    async fn describe(cfg: &Config, path: &str) -> super::client::Reply {
        let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
        let uri = format!("rtsp://{addr}{path}");
        let mut rtsp = Client::open(addr).await.unwrap();
        rtsp.authenticate(&uri).await.unwrap();
        rtsp.request("DESCRIBE", &uri, "").await.unwrap()
    }

    async fn media_status(cfg: &Config, operation: &str) -> u16 {
        let mut http = Client::open(SocketAddr::new(cfg.onvif_address, cfg.onvif_port))
            .await
            .unwrap();
        let body = format!(
            "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"><s:Body>{operation}</s:Body></s:Envelope>"
        );
        let head = format!(
            "POST /onvif/media_service HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/soap+xml\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        http.socket
            .write_all(format!("{head}{body}").as_bytes())
            .await
            .unwrap();
        http.reply().await.unwrap().status
    }

    #[tokio::test]
    async fn service_waits_without_a_camera_becomes_ready_and_survives_unplug() {
        Box::pin(retry_bind(service_waits_without_a_camera_scenario))
            .await
            .unwrap();
    }

    async fn service_waits_without_a_camera_scenario() -> Result<(), tethercam::supervisor::RunError>
    {
        let cfg = cfg();
        let live = jpeg(64, 48);
        let sim = SonySimConfig {
            warmup_reads: 0,
            live_view_jpeg: live.clone(),
            ..SonySimConfig::default()
        };
        let mut first = sony_camera(sim.clone());
        first.inject(Endpoint::BulkOut, 18, Fault::Disconnect);
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let released = Arc::new(Mutex::new(Vec::new()));
        let factory = Hotplug {
            queue: Arc::clone(&queue),
            released: Arc::clone(&released),
        };
        let (stop, stopped) = oneshot::channel();
        let (listening, listening_rx) = oneshot::channel();
        let server = Box::pin(async {
            tethercam::supervisor::serve(
                factory,
                &cfg,
                None,
                async {
                    let _ = stopped.await;
                },
                &mut Listening(Some(listening)),
            )
            .await
        });
        let clients = async {
            listening_rx.await.unwrap();
            // Waiting: reachable, and every surface says so instead of hanging or guessing.
            let reply = describe(&cfg, "/live/main").await;
            assert_eq!(reply.status, 503);
            assert_eq!(reply.header("retry-after"), Some("5"));
            assert_eq!(media_status(&cfg, "<trt:GetProfiles/>").await, 503);
            wait_for_state(&cfg, "waiting").await;
            let (waiting, body) = authed_get(&cfg, "/tethercam/status").await;
            // Existing members first and unchanged, counts after them.
            assert_eq!(waiting, 200);
            assert!(
                body.starts_with("{\"camera\":\"waiting\",\"uptime_secs\":"),
                "{body}"
            );

            // A camera appears: profiles, SDP and video come from its first frame.
            queue.lock().unwrap().push_back(first);
            wait_for_state(&cfg, "ready").await;
            // Status flips with the camera session; the streams publish a moment later.
            timeout(WAIT, async {
                while describe(&cfg, "/live/main").await.status != 200 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
            let profiles = soap(&cfg, "<trt:GetProfiles/>").await;
            assert!(profiles.contains("token=\"main\""));
            assert!(profiles.contains("Width>64<"));
            assert_eq!(describe(&cfg, "/live/main").await.status, 200);
            let main_uri = uri(&cfg, "GetStreamUri", "main").await;
            let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let mut main = Client::open(addr).await.unwrap();
            main.authenticate(&main_uri).await.unwrap();
            main.play(&main_uri).await.unwrap();
            let _ = main.frame(96).await.unwrap();

            // It goes away: back to waiting, listeners and the published format stay up, and a
            // snapshot is refused rather than served stale.
            wait_for_state(&cfg, "waiting").await;
            assert_eq!(released.lock().unwrap().len(), 1);
            assert_eq!(describe(&cfg, "/live/main").await.status, 200);
            let snapshot_uri = uri(&cfg, "GetSnapshotUri", "main").await;
            let path = snapshot_uri
                .strip_prefix(&format!("http://{}:{}", cfg.onvif_address, cfg.onvif_port))
                .unwrap();
            assert_eq!(authed_get(&cfg, path).await.0, 503);

            // It returns: ready again and the same client's stream resumes.
            queue.lock().unwrap().push_back(sony_camera(sim.clone()));
            wait_for_state(&cfg, "ready").await;
            let _ = timeout(WAIT, main.frame(96)).await.unwrap().unwrap();
            // The run so far, as one authenticated HTTP call: one unplug and one return, a
            // refused snapshot, and frames fetched and served to the stream client.
            let (_, body) = authed_get(&cfg, "/tethercam/status").await;
            let counts: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(counts["reconnects"], 1, "{body}");
            assert_eq!(counts["session_restarts"], 1, "{body}");
            assert_eq!(counts["snapshots_refused"], 1, "{body}");
            assert_eq!(counts["snapshots_served"], 0, "{body}");
            assert!(counts["frames_fetched"].as_u64().unwrap() >= 2, "{body}");
            assert!(counts["frames_served"].as_u64().unwrap() >= 1, "{body}");
            assert!(counts["connect_misses"].as_u64().unwrap() >= 1, "{body}");
            stop.send(()).unwrap();
        };
        Box::pin(run_with_clients(Duration::from_secs(60), server, clients)).await?;
        assert_eq!(released.lock().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_camera_returning_with_another_valid_resolution_reconfigures_seamlessly() {
        Box::pin(retry_bind(valid_resolution_reconfigure_scenario))
            .await
            .unwrap();
    }

    async fn valid_resolution_reconfigure_scenario() -> Result<(), tethercam::supervisor::RunError>
    {
        use tokio::io::AsyncReadExt;

        let cfg = cfg();
        let sim = |width, height| SonySimConfig {
            warmup_reads: 0,
            live_view_jpeg: jpeg(width, height),
            ..SonySimConfig::default()
        };
        let mut first = sony_camera(sim(64, 48));
        first.inject(Endpoint::BulkOut, 18, Fault::Disconnect);
        let queue = Arc::new(Mutex::new(VecDeque::from([first])));
        let released = Arc::new(Mutex::new(Vec::new()));
        let factory = Hotplug {
            queue: Arc::clone(&queue),
            released: Arc::clone(&released),
        };
        let (stop, stopped) = oneshot::channel();
        let (ready, ready_rx) = oneshot::channel();
        let mut out = Ready(Some(ready));
        let server = Box::pin(tethercam::supervisor::serve(
            factory,
            &cfg,
            None,
            async {
                let _ = stopped.await;
            },
            &mut out,
        ));
        let clients = async {
            ready_rx.await.unwrap();
            let main_uri = uri(&cfg, "GetStreamUri", "main").await;
            let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let mut old_client = Client::open(addr).await.unwrap();
            old_client.authenticate(&main_uri).await.unwrap();
            old_client.play(&main_uri).await.unwrap();
            wait_for_state(&cfg, "waiting").await;
            queue.lock().unwrap().push_back(sony_camera(sim(32, 32)));
            wait_for_state(&cfg, "ready").await;

            // The old RTSP client observes clean EOF when the new resolution arrives.
            let mut tail = Vec::new();
            timeout(WAIT, old_client.socket.read_to_end(&mut tail))
                .await
                .unwrap()
                .unwrap();

            // ONVIF profiles and fresh RTSP client reflect 32x32 without restarting the process.
            let profiles = soap(&cfg, "<trt:GetProfiles/>").await;
            assert!(profiles.contains("Width>32<") && profiles.contains("Height>32<"));
            let mut new_client = Client::open(addr).await.unwrap();
            new_client.authenticate(&main_uri).await.unwrap();
            assert_eq!(
                new_client
                    .request("DESCRIBE", &main_uri, "")
                    .await
                    .unwrap()
                    .status,
                200
            );
            new_client.play(&main_uri).await.unwrap();
            let packets = timeout(WAIT, new_client.frame(96)).await.unwrap().unwrap();
            let access_unit = annex_b(&packets).unwrap();
            assert!(annexb::contains_idr(&access_unit));
            drop(new_client);

            let (_, body) = authed_get(&cfg, "/tethercam/status").await;
            let counts: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(counts["resolution_changes"], 1, "{body}");
            assert_eq!(counts["reconnects"], 1, "{body}");
            stop.send(()).unwrap();
        };
        run_with_clients(Duration::from_secs(60), server, clients).await?;
        assert_eq!(released.lock().unwrap().len(), 2);
        Ok(())
    }

    #[cfg(feature = "test-support")]
    mod isolation {
        use std::future::Future;
        use std::net::SocketAddr;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use tethercam::config::{Config, Secret};
        use tethercam::rtp::jpeg::JpegInfo;
        use tethercam::supervisor::OpenError;
        use tokio::sync::oneshot;
        use tokio::time::timeout;

        use super::{
            Client, PASSWORD, Ready, USER, WAIT, authed_get, seeded_jpeg, snapshot, soap_at, uri,
            wait_for_state,
        };

        struct Script {
            connected: AtomicBool,
            frame: Mutex<Arc<[u8]>>,
        }

        struct ScriptedCamera(Arc<Script>);

        impl tethercam::supervisor::CameraSession for ScriptedCamera {
            fn capabilities(&self) -> tethercam::supervisor::SourceCapabilities {
                tethercam::supervisor::SourceCapabilities {
                    live_view: true,
                    ..Default::default()
                }
            }

            fn next_frame(
                &mut self,
            ) -> impl Future<
                Output = Result<tethercam::media::FramePayload, tethercam::supervisor::CameraError>,
            > + Send {
                let result = if self.0.connected.load(Ordering::SeqCst) {
                    Ok(tethercam::media::FramePayload::jpeg(
                        Arc::clone(&self.0.frame.lock().unwrap()),
                        64,
                        48,
                    )
                    .unwrap())
                } else {
                    Err(tethercam::supervisor::CameraError::Disconnected)
                };
                std::future::ready(result)
            }

            fn probe_summary(&self) -> tethercam::supervisor::ProbeSummary {
                tethercam::supervisor::ProbeSummary {
                    protocol_label: "scripted",
                    capabilities: self.capabilities(),
                    battery: None,
                    negotiated_format: None,
                }
            }
        }

        struct ScriptedSource(Arc<Script>);

        impl tethercam::supervisor::CameraSource for ScriptedSource {
            type Camera = Arc<Script>;
            type Session = ScriptedCamera;

            fn connect(
                &mut self,
            ) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
                std::future::ready(Ok(self
                    .0
                    .connected
                    .load(Ordering::SeqCst)
                    .then(|| Arc::clone(&self.0))))
            }

            async fn run_session<
                R: Send,
                B: tethercam::supervisor::SessionBody<Self::Session, R>,
            >(
                &mut self, camera: Self::Camera, _clock: fn() -> std::time::Instant, body: B,
            ) -> (Self::Camera, Result<R, tethercam::supervisor::CameraError>) {
                let result = body.run(&mut ScriptedCamera(Arc::clone(&camera))).await;
                (camera, result)
            }

            fn release(&mut self, _camera: Self::Camera) -> impl Future<Output = ()> + Send {
                std::future::ready(())
            }

            async fn pause(&self, delay: Duration) {
                tokio::time::sleep(delay.min(Duration::from_millis(100))).await;
            }
        }

        // Read through buffered older frames until the new scripted image appears on the wire.
        async fn wait_for_jpeg(client: &mut Client, expected: &[u8]) {
            let expected = JpegInfo::parse(expected).unwrap();
            timeout(WAIT, async {
                loop {
                    let packets = client.frame(26).await.unwrap();
                    let mut scan = Vec::new();
                    for (index, packet) in packets.iter().enumerate() {
                        let skip = if index == 0 { 140 } else { 8 };
                        scan.extend_from_slice(&packet[12 + skip..]);
                    }
                    if scan == expected.scan {
                        break;
                    }
                }
            })
            .await
            .unwrap();
        }

        async fn play_jpeg(cfg: &Config) -> Client {
            let url = uri(cfg, "GetStreamUri", "mjpeg").await;
            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            assert_eq!(url, format!("rtsp://{address}/live/mjpeg"));
            let mut client = Client::open(address).await.unwrap();
            client.authenticate(&url).await.unwrap();
            client.play(&url).await.unwrap();
            client
        }

        async fn assert_device_identity(cfg: &Config) {
            let info = soap_at(
                cfg,
                "/onvif/device_service",
                "xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"",
                "<tds:GetDeviceInformation/>",
            )
            .await;
            let serial = format!("<tds:SerialNumber>{}</tds:SerialNumber>", cfg.endpoint_uuid);
            assert!(info.contains(&serial), "{info}");
        }

        async fn assert_snapshot_refused(cfg: &Config) {
            let snapshot_uri = uri(cfg, "GetSnapshotUri", "main").await;
            let path = snapshot_uri
                .strip_prefix(&format!("http://{}:{}", cfg.onvif_address, cfg.onvif_port))
                .unwrap();
            assert_eq!(authed_get(cfg, path).await.0, 503);
        }

        async fn status_json(cfg: &Config) -> serde_json::Value {
            let (status, body) = authed_get(cfg, "/tethercam/status").await;
            assert_eq!(status, 200);
            serde_json::from_str(&body).unwrap()
        }

        fn ephemeral_cfg() -> Config {
            let mut cfg = Config::generate().unwrap();
            cfg.rtsp_address = "127.0.0.1".parse().unwrap();
            cfg.onvif_address = cfg.rtsp_address;
            cfg.credentials.username = Secret::new(USER.into());
            cfg.credentials.password = Secret::new(PASSWORD.into());
            cfg
        }

        fn script(image: &[u8]) -> Arc<Script> {
            Arc::new(Script {
                connected: AtomicBool::new(true),
                frame: Mutex::new(Arc::from(image)),
            })
        }

        async fn exercise_independent_sources(
            a: &Config, b: &Config, source_a: &Script, source_b: &Script, images: &[Vec<u8>],
            stops: (oneshot::Sender<()>, oneshot::Sender<()>), done_a_rx: oneshot::Receiver<()>,
        ) {
            let (stop_a, stop_b) = stops;
            assert_device_identity(a).await;
            assert_device_identity(b).await;

            let mut client_a = play_jpeg(a).await;
            let mut client_b = play_jpeg(b).await;
            wait_for_jpeg(&mut client_a, &images[0]).await;
            wait_for_jpeg(&mut client_b, &images[1]).await;
            snapshot(a, &images[0]).await;
            snapshot(b, &images[1]).await;

            source_a.connected.store(false, Ordering::SeqCst);
            wait_for_state(a, "waiting").await;
            assert_snapshot_refused(a).await;
            *source_b.frame.lock().unwrap() = Arc::from(images[2].as_slice());
            wait_for_jpeg(&mut client_b, &images[2]).await;
            snapshot(b, &images[2]).await;

            *source_a.frame.lock().unwrap() = Arc::from(images[5].as_slice());
            source_a.connected.store(true, Ordering::SeqCst);
            wait_for_state(a, "ready").await;
            wait_for_jpeg(&mut client_a, &images[5]).await;
            snapshot(a, &images[5]).await;
            *source_b.frame.lock().unwrap() = Arc::from(images[3].as_slice());
            wait_for_jpeg(&mut client_b, &images[3]).await;
            snapshot(b, &images[3]).await;

            let counts_a = status_json(a).await;
            let counts_b = status_json(b).await;
            assert_eq!(counts_a["reconnects"], 1, "{counts_a}");
            assert_eq!(counts_a["session_restarts"], 1, "{counts_a}");
            assert_eq!(counts_b["reconnects"], 0, "{counts_b}");
            assert_eq!(counts_b["session_restarts"], 0, "{counts_b}");

            stop_a.send(()).unwrap();
            timeout(WAIT, done_a_rx).await.unwrap().unwrap();
            assert!(
                tokio::net::TcpStream::connect(SocketAddr::new(a.rtsp_address, a.rtsp_port))
                    .await
                    .is_err()
            );
            assert!(
                tokio::net::TcpStream::connect(SocketAddr::new(a.onvif_address, a.onvif_port))
                    .await
                    .is_err()
            );

            *source_b.frame.lock().unwrap() = Arc::from(images[4].as_slice());
            wait_for_jpeg(&mut client_b, &images[4]).await;
            snapshot(b, &images[4]).await;
            stop_b.send(()).unwrap();
        }

        #[tokio::test]
        async fn independent_sources_survive_peer_loss_recovery_and_shutdown() {
            let a = ephemeral_cfg();
            let b = ephemeral_cfg();
            assert_ne!(a.endpoint_uuid, b.endpoint_uuid);
            let images: Vec<_> = (1..=6).map(|seed| seeded_jpeg(64, 48, seed)).collect();
            let source_a = script(&images[0]);
            let source_b = script(&images[1]);
            let (addr_a_tx, mut addr_a_rx) = oneshot::channel();
            let (addr_b_tx, mut addr_b_rx) = oneshot::channel();
            let (stop_a, stopped_a) = oneshot::channel();
            let (stop_b, stopped_b) = oneshot::channel();
            let (ready_a, mut ready_a_rx) = oneshot::channel();
            let (ready_b, mut ready_b_rx) = oneshot::channel();
            let (done_a, done_a_rx) = oneshot::channel();
            let mut server_a = Box::pin(async {
                let result = tethercam::supervisor::serve_source_ephemeral(
                    ScriptedSource(Arc::clone(&source_a)),
                    &a,
                    async {
                        let _ = stopped_a.await;
                    },
                    &mut Ready(Some(ready_a)),
                    addr_a_tx,
                )
                .await;
                let _ = done_a.send(());
                result
            });
            let mut server_b = Box::pin(async {
                tethercam::supervisor::serve_source_ephemeral(
                    ScriptedSource(Arc::clone(&source_b)),
                    &b,
                    async {
                        let _ = stopped_b.await;
                    },
                    &mut Ready(Some(ready_b)),
                    addr_b_tx,
                )
                .await
            });
            let (addrs_a, addrs_b) = timeout(WAIT, async {
                let mut addrs_a = None;
                let mut addrs_b = None;
                let mut a_ready = false;
                let mut b_ready = false;
                while !(addrs_a.is_some() && addrs_b.is_some() && a_ready && b_ready) {
                    tokio::select! {
                        res = &mut addr_a_rx, if addrs_a.is_none() => {
                            addrs_a = Some(res.expect("runtime A dropped address channel"));
                        }
                        res = &mut addr_b_rx, if addrs_b.is_none() => {
                            addrs_b = Some(res.expect("runtime B dropped address channel"));
                        }
                        res = &mut ready_a_rx, if !a_ready => {
                            res.expect("runtime A dropped ready channel");
                            a_ready = true;
                        }
                        res = &mut ready_b_rx, if !b_ready => {
                            res.expect("runtime B dropped ready channel");
                            b_ready = true;
                        }
                        result = server_a.as_mut() => {
                            panic!("runtime A exited before ready: {:?}", result.err());
                        }
                        result = server_b.as_mut() => {
                            panic!("runtime B exited before ready: {:?}", result.err());
                        }
                    }
                }
                (addrs_a.unwrap(), addrs_b.unwrap())
            })
            .await
            .unwrap();
            let ((rtsp_a, http_a), (rtsp_b, http_b)) = (addrs_a, addrs_b);
            assert_ne!(rtsp_a, rtsp_b);
            assert_ne!(http_a, http_b);
            assert_ne!(rtsp_a, http_a);
            assert_ne!(rtsp_b, http_b);
            let mut client_cfg_a = a.clone();
            let mut client_cfg_b = b.clone();
            client_cfg_a.rtsp_port = rtsp_a.port();
            client_cfg_a.onvif_port = http_a.port();
            client_cfg_b.rtsp_port = rtsp_b.port();
            client_cfg_b.onvif_port = http_b.port();

            let clients = exercise_independent_sources(
                &client_cfg_a,
                &client_cfg_b,
                &source_a,
                &source_b,
                &images,
                (stop_a, stop_b),
                done_a_rx,
            );
            let (result_a, result_b, ()) = timeout(Duration::from_secs(90), async {
                tokio::join!(server_a, server_b, clients)
            })
            .await
            .unwrap();
            result_a.unwrap();
            result_b.unwrap();
        }
    }

    #[tokio::test]
    async fn a_camera_returning_with_an_invalid_resolution_fails_closed() {
        let (result, released) = Box::pin(retry_bind(|| async {
            let cfg = cfg();
            let sim = |width, height| SonySimConfig {
                warmup_reads: 0,
                live_view_jpeg: jpeg(width, height),
                ..SonySimConfig::default()
            };
            let mut first = sony_camera(sim(64, 48));
            first.inject(Endpoint::BulkOut, 18, Fault::Disconnect);
            let queue = Arc::new(Mutex::new(VecDeque::from([first])));
            let released = Arc::new(Mutex::new(Vec::new()));
            let factory = Hotplug {
                queue: Arc::clone(&queue),
                released: Arc::clone(&released),
            };
            let (ready, ready_rx) = oneshot::channel();
            let mut out = Ready(Some(ready));
            let server = Box::pin(tethercam::supervisor::serve(
                factory,
                &cfg,
                None,
                std::future::pending(),
                &mut out,
            ));
            let clients = async {
                ready_rx.await.unwrap();
                let main_uri = uri(&cfg, "GetStreamUri", "main").await;
                let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
                let mut main = Client::open(addr).await.unwrap();
                main.authenticate(&main_uri).await.unwrap();
                main.play(&main_uri).await.unwrap();
                wait_for_state(&cfg, "waiting").await;
                queue.lock().unwrap().push_back(sony_camera(sim(33, 33)));
            };
            let result = run_with_clients(Duration::from_secs(60), server, clients).await;
            match result {
                Err(
                    error @ (tethercam::supervisor::RunError::Rtsp(
                        tethercam::rtsp::ServerError::Bind(_),
                    )
                    | tethercam::supervisor::RunError::Http(
                        tethercam::onvif::http::ServerError::Bind(_),
                    )),
                ) => Err(error),
                other => Ok((other, released)),
            }
        }))
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(tethercam::supervisor::RunError::Pipeline(_))
        ));
        // Both bodies were closed cleanly; the invalid second one was never streamed.
        assert_eq!(released.lock().unwrap().len(), 2);
    }

    async fn verify_dual_stream_clients(cfg: &Config, queue: &Arc<Mutex<VecDeque<SimCamera>>>) {
        use tokio::io::AsyncReadExt;

        let sim = |width, height| SonySimConfig {
            warmup_reads: 0,
            live_view_jpeg: jpeg(width, height),
            ..SonySimConfig::default()
        };
        let profiles = soap(cfg, "<trt:GetProfiles/>").await;
        assert!(profiles.contains("token=\"main\""), "{profiles}");
        assert!(profiles.contains("token=\"mjpeg\""), "{profiles}");
        assert!(profiles.contains("token=\"sub\""), "{profiles}");
        let sub_profile = soap(
            cfg,
            "<trt:GetProfile><trt:ProfileToken>sub</trt:ProfileToken></trt:GetProfile>",
        )
        .await;
        assert!(sub_profile.contains("<tt:Width>320</tt:Width>"));
        assert!(sub_profile.contains("<tt:Height>240</tt:Height>"));
        let encoders = soap(cfg, "<trt:GetVideoEncoderConfigurations/>").await;
        assert!(encoders.contains("token=\"video_encoder_main\""));
        assert!(encoders.contains("token=\"video_encoder_sub\""));
        let main_uri = uri(cfg, "GetStreamUri", "main").await;
        let sub_uri = uri(cfg, "GetStreamUri", "sub").await;
        let addr = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
        assert_eq!(sub_uri, format!("rtsp://{addr}/live/sub"));

        let mut old_main = Client::open(addr).await.unwrap();
        old_main.authenticate(&main_uri).await.unwrap();
        old_main.play(&main_uri).await.unwrap();
        let mut old_sub = Client::open(addr).await.unwrap();
        old_sub.authenticate(&sub_uri).await.unwrap();
        old_sub.play(&sub_uri).await.unwrap();
        let sub_packets = timeout(WAIT, old_sub.frame(96)).await.unwrap().unwrap();
        assert!(annexb::contains_idr(&annex_b(&sub_packets).unwrap()));

        // Unplug and return at 640x360 -> main 640x360, sub 320x176.
        wait_for_state(cfg, "waiting").await;
        queue.lock().unwrap().push_back(sony_camera(sim(640, 360)));
        wait_for_state(cfg, "ready").await;

        for mut old in [old_main, old_sub] {
            let mut tail = Vec::new();
            timeout(WAIT, old.socket.read_to_end(&mut tail))
                .await
                .unwrap()
                .unwrap();
        }

        let updated_profiles = soap(cfg, "<trt:GetProfiles/>").await;
        assert!(updated_profiles.contains("<tt:Width>640</tt:Width>"));
        assert!(updated_profiles.contains("<tt:Height>360</tt:Height>"));
        assert!(updated_profiles.contains("<tt:Width>320</tt:Width>"));
        assert!(updated_profiles.contains("<tt:Height>176</tt:Height>"));

        let mut new_sub = Client::open(addr).await.unwrap();
        new_sub.authenticate(&sub_uri).await.unwrap();
        assert_eq!(
            new_sub
                .request("DESCRIBE", &sub_uri, "")
                .await
                .unwrap()
                .status,
            200
        );
        new_sub.play(&sub_uri).await.unwrap();
        let resized_packets = timeout(WAIT, new_sub.frame(96)).await.unwrap().unwrap();
        let au = annex_b(&resized_packets).unwrap();
        assert!(annexb::contains_idr(&au));
        let expected_sub_sps = SoftwareH264Encoder::configure(EncoderConfig {
            width: 320,
            height: 176,
            fps: cfg.streams.sub.frame_rate,
            bitrate_bps: cfg.streams.sub.bitrate,
            keyframe_interval: cfg.streams.sub.frame_rate * 2,
            profile: Profile::Baseline,
        })
        .unwrap()
        .sps()
        .to_vec();
        let actual_sps = annexb::nal_units(&au)
            .find(|n| annexb::nal_unit_type(n) == Some(7))
            .unwrap();
        assert_eq!(actual_sps, expected_sub_sps.as_slice());
    }

    #[tokio::test]
    async fn dual_stream_onvif_rtsp_and_mid_stream_resolution_change() {
        Box::pin(retry_bind(|| async {
            let mut cfg = cfg();
            cfg.streams.sub.enabled = true;
            cfg.streams.sub.max_width = 320;
            cfg.streams.sub.max_height = 240;
            cfg.streams.sub.bitrate = 400_000;
            cfg.streams.sub.frame_rate = 10;

            let mut first = sony_camera(SonySimConfig {
                warmup_reads: 0,
                live_view_jpeg: jpeg(640, 480),
                ..SonySimConfig::default()
            });
            first.inject(Endpoint::BulkOut, 24, Fault::Disconnect);
            let queue = Arc::new(Mutex::new(VecDeque::from([first])));
            let released = Arc::new(Mutex::new(Vec::new()));
            let factory = Hotplug {
                queue: Arc::clone(&queue),
                released: Arc::clone(&released),
            };
            let (stop, stopped) = oneshot::channel();
            let (ready, ready_rx) = oneshot::channel();
            let mut out = Ready(Some(ready));
            let server = Box::pin(tethercam::supervisor::serve(
                factory,
                &cfg,
                None,
                async {
                    let _ = stopped.await;
                },
                &mut out,
            ));
            Box::pin(run_with_clients(Duration::from_secs(60), server, async {
                ready_rx.await.unwrap();
                verify_dual_stream_clients(&cfg, &queue).await;
                stop.send(()).unwrap();
            }))
            .await?;
            assert_eq!(released.lock().unwrap().len(), 2);
            Ok(())
        }))
        .await
        .unwrap();
    }

    async fn onvif_post_raw(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
        let mut http = Client::open(addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        http.socket.write_all(req.as_bytes()).await.unwrap();
        let rep = http.reply().await.unwrap();
        (rep.status, String::from_utf8(rep.body).unwrap())
    }

    fn wsse_header(cfg: &Config, tag: &str) -> String {
        use tethercam::onvif::auth::wsse::UsernameToken;
        use tethercam::onvif::time::{Clock as _, SystemClock, format_datetime};

        let now = SystemClock.now_unix();
        UsernameToken::digest_for(
            cfg.credentials.username.expose(),
            cfg.credentials.password.expose(),
            tag.as_bytes(),
            &format_datetime(now),
        )
        .to_header_xml()
    }

    #[tokio::test]
    async fn sony_imaging_runtime_serves_imaging_service_and_omits_ptz() {
        use tethercam::transport::sim::sony::sony_camera_with_imaging;

        Box::pin(retry_bind(|| async {
            let cfg = cfg();
            let cam = sony_camera_with_imaging(SonySimConfig {
                warmup_reads: 0,
                live_view_jpeg: jpeg(64, 48),
                ..SonySimConfig::default()
            });
            let (ready, ready_rx) = oneshot::channel();
            let (stop, stopped) = oneshot::channel();
            let mut out = Ready(Some(ready));
            let factory = Hotplug {
                queue: Arc::new(Mutex::new(VecDeque::from([cam]))),
                released: Arc::new(Mutex::new(Vec::new())),
            };
            let server = Box::pin(tethercam::supervisor::serve(
                factory,
                &cfg,
                None,
                async {
                    let _ = stopped.await;
                },
                &mut out,
            ));
            let onvif_addr = SocketAddr::new(cfg.onvif_address, cfg.onvif_port);
            Box::pin(run_with_clients(Duration::from_secs(30), server, async {
                ready_rx.await.unwrap();

                let caps_body = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><tds:GetCapabilities xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><tds:Category>All</tds:Category></tds:GetCapabilities></s:Body></s:Envelope>"#;
                let (caps_status, caps) =
                    onvif_post_raw(onvif_addr, "/onvif/device_service", caps_body).await;
                assert_eq!(caps_status, 200);
                assert!(caps.contains("/onvif/imaging_service"));
                assert!(!caps.contains("/onvif/ptz_service"));

                let ptz_probe = format!(
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Header>{}</s:Header><s:Body><tptz:GetNodes xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"/></s:Body></s:Envelope>"#,
                    wsse_header(&cfg, "sony-ptz-404")
                );
                let (ptz_status, _) =
                    onvif_post_raw(onvif_addr, "/onvif/ptz_service", &ptz_probe).await;
                assert_eq!(ptz_status, 404);

                let unauth_req = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body><timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings></s:Body></s:Envelope>"#;
                let (unauth_status, _) =
                    onvif_post_raw(onvif_addr, "/onvif/imaging_service", unauth_req).await;
                assert_eq!(unauth_status, 401);

                let set_req = format!(
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tt="http://www.onvif.org/ver10/schema"><s:Header>{}</s:Header><s:Body><timg:SetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Contrast>100</tt:Contrast><tt:Exposure><tt:Mode>MANUAL</tt:Mode><tt:ExposureTime>2500</tt:ExposureTime></tt:Exposure><tt:Focus><tt:AutoFocusMode>MANUAL</tt:AutoFocusMode></tt:Focus><tt:WhiteBalance><tt:Mode>MANUAL</tt:Mode></tt:WhiteBalance></timg:ImagingSettings></timg:SetImagingSettings></s:Body></s:Envelope>"#,
                    wsse_header(&cfg, "sony-img-set-01")
                );
                let (set_status, set_body) =
                    onvif_post_raw(onvif_addr, "/onvif/imaging_service", &set_req).await;
                assert_eq!(set_status, 200, "{set_body}");

                let get_req = format!(
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Header>{}</s:Header><s:Body><timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings></s:Body></s:Envelope>"#,
                    wsse_header(&cfg, "sony-img-get-01")
                );
                let (get_status, get_body) =
                    onvif_post_raw(onvif_addr, "/onvif/imaging_service", &get_req).await;
                assert_eq!(get_status, 200);
                assert!(get_body.contains("<tt:Contrast>100</tt:Contrast>"));
                assert!(get_body.contains("<tt:ExposureTime>2500</tt:ExposureTime>"));
                assert!(get_body.contains("<tt:AutoFocusMode>MANUAL</tt:AutoFocusMode>"));

                let out_of_range_req = format!(
                    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tt="http://www.onvif.org/ver10/schema"><s:Header>{}</s:Header><s:Body><timg:SetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Exposure><tt:ExposureTime>5</tt:ExposureTime></tt:Exposure></timg:ImagingSettings></timg:SetImagingSettings></s:Body></s:Envelope>"#,
                    wsse_header(&cfg, "sony-img-bad-01")
                );
                let (fault_status, fault_body) =
                    onvif_post_raw(onvif_addr, "/onvif/imaging_service", &out_of_range_req).await;
                assert_eq!(fault_status, 400);
                assert!(fault_body.contains("ter:SettingsInvalid"));

                stop.send(()).unwrap();
            }))
            .await
        }))
        .await
        .unwrap();
    }
}
