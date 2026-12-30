//! Exercise Sony lifecycle through an independently implemented session boundary.
//!
//! References:
//! - `docs/architecture.md`, Sony driver contract
use std::time::{Duration, Instant};

use tethercam::ptp::HEADER_LEN;
use tethercam::ptp::session::{Event, Outcome, PtpSession, Session, SessionConfig, SessionError};
use tethercam::sony::{LiveViewError, Protocol, SonyCamera, SonyConfig, SonyError, op};
use tethercam::transport::TransportError;
use tethercam::transport::sim::SimCamera;
use tethercam::transport::sim::sony::{SonySimConfig, sony_camera};

const SONY_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

struct ObservedSession {
    raw: Session<SimCamera>,
    operations: Vec<u16>,
    closed: usize,
    fail_close: bool,
}

impl PtpSession for ObservedSession {
    fn now(&self) -> Instant {
        self.raw.now()
    }
    fn is_open(&self) -> bool {
        self.raw.is_open()
    }
    async fn open(&mut self) -> Result<(), SessionError> {
        self.raw.open().await
    }
    async fn close(&mut self) -> Result<(), SessionError> {
        self.closed += 1;
        self.raw.close().await?;
        if self.fail_close {
            Err(TransportError::Disconnected.into())
        } else {
            Ok(())
        }
    }
    async fn transaction(
        &mut self, operation: u16, params: &[u32], data: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        self.operations.push(operation);
        self.raw.transaction(operation, params, data).await
    }
    async fn transaction_within(
        &mut self, limit: Duration, operation: u16, params: &[u32], data: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        self.operations.push(operation);
        self.raw
            .transaction_within(limit, operation, params, data)
            .await
    }
    async fn get_device_info(&mut self) -> Result<Vec<u8>, SessionError> {
        self.raw.get_device_info().await
    }
    async fn poll_event(&mut self) -> Result<Option<Event>, SessionError> {
        self.raw.poll_event().await
    }
    async fn poll_event_within(
        &mut self, timeout: Duration,
    ) -> Result<Option<Event>, SessionError> {
        self.raw.poll_event_within(timeout).await
    }
}

fn observed() -> ObservedSession {
    ObservedSession {
        raw: Session::new(
            sony_camera(SonySimConfig::default()),
            SessionConfig::default(),
        ),
        operations: Vec::new(),
        closed: 0,
        fail_close: true,
    }
}

#[tokio::test]
async fn unsupported_bounded_receive_sends_no_command() {
    let mut session = observed();
    session.open().await.unwrap();
    assert_eq!(
        session.receive_bounded(0x9153, &[], 1024).await,
        Err(SessionError::BoundedReceiveUnsupported)
    );
    assert_eq!(session.operations, [0_u16; 0]);
    session.fail_close = false;
    session.close().await.unwrap();
}

#[tokio::test]
async fn sony_uses_session_boundary_and_preserves_close_error_precedence() {
    let mut session = observed();
    let result = SonyCamera::run(&mut session, SonyConfig::default(), async |camera| {
        assert_ne!(camera.device_info().model, "");
        camera.refresh_properties().await?;
        Err::<(), _>(SonyError::LiveViewNotReady)
    })
    .await;
    assert!(matches!(result, Err(SonyError::LiveViewNotReady)));
    assert_ne!(session.operations, [0_u16; 0]);
    assert_eq!(session.closed, 1);
    assert!(!session.raw.is_open());

    let mut session = observed();
    let result = SonyCamera::run(&mut session, SonyConfig::default(), async |_| Ok(())).await;
    assert!(matches!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    ));
    assert_eq!(session.closed, 1);
    assert!(!session.raw.is_open());
}

struct BoundedObservedSession {
    inner: ObservedSession,
    bounded_supported: bool,
    bounded_calls: usize,
    last_max_bytes: Option<usize>,
}

impl PtpSession for BoundedObservedSession {
    fn now(&self) -> Instant {
        self.inner.now()
    }
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }
    async fn open(&mut self) -> Result<(), SessionError> {
        self.inner.open().await
    }
    async fn close(&mut self) -> Result<(), SessionError> {
        self.inner.close().await
    }
    async fn transaction(
        &mut self, operation: u16, params: &[u32], data: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        self.inner.transaction(operation, params, data).await
    }
    async fn receive_bounded(
        &mut self, operation: u16, params: &[u32], max_bytes: usize,
    ) -> Result<Outcome, SessionError> {
        self.bounded_calls += 1;
        self.last_max_bytes = Some(max_bytes);
        if !self.bounded_supported {
            return Err(SessionError::BoundedReceiveUnsupported);
        }
        let raw = &mut self.inner.raw;
        raw.receive_bounded(operation, params, max_bytes).await
    }
    async fn transaction_within(
        &mut self, limit: Duration, operation: u16, params: &[u32], data: Option<&[u8]>,
    ) -> Result<Outcome, SessionError> {
        self.inner
            .transaction_within(limit, operation, params, data)
            .await
    }
    async fn get_device_info(&mut self) -> Result<Vec<u8>, SessionError> {
        self.inner.get_device_info().await
    }
    async fn poll_event(&mut self) -> Result<Option<Event>, SessionError> {
        self.inner.poll_event().await
    }
    async fn poll_event_within(
        &mut self, timeout: Duration,
    ) -> Result<Option<Event>, SessionError> {
        self.inner.poll_event_within(timeout).await
    }
}

fn bounded_session(
    jpeg: Vec<u8>, bounded_supported: bool, live_view_denied: u32,
) -> BoundedObservedSession {
    BoundedObservedSession {
        inner: ObservedSession {
            raw: Session::new(
                sony_camera(SonySimConfig {
                    max_version: 200,
                    warmup_reads: 0,
                    live_view_denied,
                    live_view_jpeg: jpeg,
                    ..SonySimConfig::default()
                }),
                SessionConfig::default(),
            ),
            operations: Vec::new(),
            closed: 0,
            fail_close: false,
        },
        bounded_supported,
        bounded_calls: 0,
        last_max_bytes: None,
    }
}

fn fast_v200_config() -> SonyConfig {
    SonyConfig {
        protocol: Protocol::V200,
        poll_interval: Duration::ZERO,
        ..SonyConfig::default()
    }
}

fn get_object_transactions(session: &BoundedObservedSession) -> usize {
    session
        .inner
        .operations
        .iter()
        .filter(|&&code| code == op::GET_OBJECT)
        .count()
}

#[tokio::test]
async fn sony_live_view_uses_receive_bounded_and_propagates_data_too_large() {
    let jpeg = vec![0xFF, 0xD8, 1, 2, 0xFF, 0xD9];
    let mut bounded = bounded_session(jpeg.clone(), true, 1);
    SonyCamera::run(&mut bounded, fast_v200_config(), async |camera| {
        assert_eq!(
            camera.fetch_live_view_frame().await,
            Err(SonyError::LiveViewNotReady)
        );
        assert_eq!(camera.fetch_live_view_frame().await.unwrap(), jpeg);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(bounded.bounded_calls, 2);
    assert_eq!(bounded.last_max_bytes, Some(SONY_MAX_RESPONSE_BYTES));
    assert_eq!(get_object_transactions(&bounded), 0);

    let mut oversized = bounded_session(vec![0xFF; SONY_MAX_RESPONSE_BYTES], true, 0);
    SonyCamera::run(&mut oversized, fast_v200_config(), async |camera| {
        assert_eq!(
            camera.fetch_live_view_frame().await,
            Err(SonyError::Session(SessionError::DataTooLarge {
                announced: HEADER_LEN + 8 + SONY_MAX_RESPONSE_BYTES,
                limit: SONY_MAX_RESPONSE_BYTES,
            }))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(oversized.bounded_calls, 1);
    assert_eq!(get_object_transactions(&oversized), 0);
}

#[tokio::test]
async fn sony_live_view_falls_back_on_bounded_unsupported_and_caps_response() {
    let jpeg = vec![0xFF, 0xD8, 3, 4, 0xFF, 0xD9];
    let mut fallback = bounded_session(jpeg.clone(), false, 0);
    SonyCamera::run(&mut fallback, fast_v200_config(), async |camera| {
        assert_eq!(camera.fetch_live_view_frame().await.unwrap(), jpeg);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(fallback.bounded_calls, 1);
    assert_eq!(get_object_transactions(&fallback), 1);

    let mut oversized = bounded_session(vec![0xFF; SONY_MAX_RESPONSE_BYTES], false, 0);
    SonyCamera::run(&mut oversized, fast_v200_config(), async |camera| {
        assert_eq!(
            camera.fetch_live_view_frame().await,
            Err(SonyError::LiveView(LiveViewError::TooLarge {
                len: 8 + SONY_MAX_RESPONSE_BYTES,
                limit: SONY_MAX_RESPONSE_BYTES,
            }))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(oversized.bounded_calls, 1);
    assert_eq!(get_object_transactions(&oversized), 1);
}
