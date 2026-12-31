//! End-to-end tests for the Fujifilm X-series PTP driver against [`SimFujifilmSession`].
//!
//! References:
//! - `docs/architecture.md`, "Fujifilm PTP driver contract"

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::sim::{SimFujifilmConfig, SimFujifilmSession};
use super::*;
use crate::ptp::session::{Event, PtpSession, SessionError};
use crate::ptp::{CodecError, DataType, DevicePropCode, ResponseCode};
use crate::transport::TransportError;

thread_local! {
    static TEST_TICKS_MS: Cell<u64> = const { Cell::new(0) };
}

pub(super) fn reset_clock() {
    TEST_TICKS_MS.with(|ticks| ticks.set(0));
}

pub(super) fn stepping_clock() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    TEST_TICKS_MS.with(|ticks| {
        let value = ticks.get();
        ticks.set(value + 10);
        *BASE.get_or_init(Instant::now) + Duration::from_millis(value)
    })
}

fn fast_config() -> FujifilmConfig {
    FujifilmConfig {
        poll_interval: Duration::ZERO,
        live_view_timeout: Duration::from_millis(50),
        capture_timeout: Duration::from_millis(50),
        event_poll_timeout: Duration::ZERO,
        max_still_bytes: 1024 * 1024,
        live_view_method: LiveViewMethod::Auto,
        allow_mtp_alias: false,
    }
}

async fn noop_body<S: PtpSession>(_cam: &mut FujifilmCamera<&mut S>) -> Result<(), FujifilmError> {
    Ok(())
}

fn ops(session: &SimFujifilmSession) -> Vec<(u16, Vec<u32>)> {
    session
        .commands()
        .iter()
        .map(|cmd| (cmd.operation, cmd.params.clone()))
        .collect()
}

fn count_ops(session: &SimFujifilmSession, operation: u16) -> usize {
    session
        .commands()
        .iter()
        .filter(|cmd| cmd.operation == operation)
        .count()
}

#[test]
fn default_config_and_vendor_id_have_expected_values() {
    let cfg = FujifilmConfig::default();
    assert_eq!(cfg.poll_interval, Duration::from_millis(50));
    assert_eq!(cfg.live_view_timeout, Duration::from_secs(5));
    assert_eq!(cfg.capture_timeout, Duration::from_secs(15));
    assert_eq!(cfg.event_poll_timeout, Duration::from_millis(50));
    assert_eq!(cfg.max_still_bytes, 64 * 1024 * 1024);
    assert_eq!(cfg.live_view_method, LiveViewMethod::Auto);
    assert!(!cfg.allow_mtp_alias);
    assert_eq!(VENDOR_ID, 0x04CB);
}

#[tokio::test]
async fn run_connects_streams_live_view_captures_still_and_restores_state() {
    let sim_cfg = SimFujifilmConfig {
        warm_up_codes: vec![
            response::DEVICE_BUSY,
            response::NO_THUMBNAIL_PRESENT,
            response::INVALID_OBJECT_HANDLE,
        ],
        prop_busy_count: 1,
        capture_busy_count: 1,
        capture_event_delay: 1,
        ..SimFujifilmConfig::default()
    };
    let expected_jpeg = sim_cfg.live_view_jpeg.clone();
    let expected_still = sim_cfg.still_image.clone();
    let serial = sim_cfg.device_info.serial_number.clone();
    let mut session = SimFujifilmSession::new(sim_cfg);
    // Queue an initial event to verify handshake drains stale startup events.
    session.push_event(Event {
        code: event::CAPTURE_COMPLETE,
        transaction_id: 99,
        params: Vec::new(),
    });

    let (frame, still) = FujifilmCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.device_info().manufacturer, "FUJIFILM");
        assert_eq!(cam.device_info().model, "X-T5 Simulated");
        assert_eq!(cam.usb_mode(), Some(usb_mode::PC_TETHER));
        assert_eq!(cam.tether_mode(), Some(tether_mode::PC_LIVE_VIEW));
        assert_eq!(cam.capture_state(), Some(capture_state::IDLE));
        assert_eq!(cam.battery_level(), Some(85));
        assert_eq!(cam.live_view_op(), op::GET_THUMB);
        assert!(cam.supports_capture());

        let shown = format!("{cam:?}");
        assert!(!shown.contains("SimFujifilmSession"));
        assert!(!shown.contains(&serial), "{shown}");

        assert_eq!(cam.pump_events().await.unwrap(), []);

        let frame = cam.next_live_view_frame().await.unwrap();
        let still = cam.capture_still().await.unwrap();
        let still_dbg = format!("{still:?}");
        assert!(still_dbg.contains("[REDACTED]"));
        assert!(!still_dbg.contains("DSCF0001.JPG"));
        assert!(!still_dbg.contains("255, 216"), "{still_dbg}");
        Ok((frame, still))
    })
    .await
    .unwrap();

    assert_eq!(frame, expected_jpeg);
    assert_eq!(still.handle, 0x0001_0001);
    assert_eq!(still.info.filename, "DSCF0001.JPG");
    assert_eq!(still.data, expected_still);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);
    assert_eq!(session.usb_mode(), Some(usb_mode::CAMERA));
    assert_eq!(session.tether_mode(), Some(tether_mode::OFF));
    assert_eq!(session.capture_state(), Some(capture_state::IDLE));
    let recorded = ops(&session);
    assert!(recorded.contains(&(op::GET_THUMB, vec![handle::LIVE_VIEW])));
    assert!(recorded.contains(&(op::INITIATE_CAPTURE, vec![0, 0])));
    assert!(recorded.contains(&(op::GET_OBJECT_INFO, vec![0x0001_0001])));
    assert!(recorded.contains(&(op::GET_OBJECT, vec![0x0001_0001])));
}

#[tokio::test]
async fn handshake_skips_writes_when_already_tethered_or_properties_absent() {
    let already_tethered = SimFujifilmConfig {
        initial_usb_mode: Some((DataType::UInt32, usb_mode::PC_TETHER)),
        initial_tether_mode: Some((DataType::UInt32, tether_mode::PC_LIVE_VIEW)),
        initial_capture_state: Some((DataType::UInt32, capture_state::IDLE)),
        battery_level: Some((DataType::UInt32, 90)),
        ..SimFujifilmConfig::default()
    };
    let mut session = SimFujifilmSession::new(already_tethered);
    FujifilmCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE), 0);

    let mut no_props = SimFujifilmConfig {
        initial_usb_mode: None,
        initial_tether_mode: None,
        initial_capture_state: None,
        battery_level: None,
        ..SimFujifilmConfig::default()
    };
    no_props.device_info.device_properties_supported.clear();
    let mut session = SimFujifilmSession::new(no_props);
    FujifilmCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.usb_mode(), None);
        assert_eq!(cam.tether_mode(), None);
        assert_eq!(cam.capture_state(), None);
        assert_eq!(cam.battery_level(), None);
        let still = cam.capture_still().await.unwrap();
        assert_eq!(still.handle, 0x0001_0001);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count_ops(&session, op::GET_DEVICE_PROP_DESC), 0);
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE), 0);
}

#[tokio::test]
async fn live_view_methods_and_auto_fallback_to_get_object() {
    // `Auto` falls back permanently from `GetThumb` `0x2005` to `GetObject`.
    let expected = SimFujifilmConfig::default().live_view_jpeg;
    let mut session = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((
            op::GET_THUMB,
            SessionError::Response {
                code: response::OPERATION_NOT_SUPPORTED,
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    FujifilmCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.live_view_op(), op::GET_THUMB);
        let first = cam.fetch_live_view_frame().await.unwrap();
        assert_eq!(first, expected);
        assert_eq!(cam.live_view_op(), op::GET_OBJECT);
        let second = cam.fetch_live_view_frame().await.unwrap();
        assert_eq!(second, expected);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count_ops(&session, op::GET_THUMB), 1);
    assert_eq!(count_ops(&session, op::GET_OBJECT), 2);

    // Explicit `GetThumb` and `GetObject` modes + `Auto` when `GET_THUMB` is not advertised.
    let mut no_thumb = SimFujifilmConfig::default();
    no_thumb
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::GET_THUMB);
    for (method, expected_op) in [
        (LiveViewMethod::Auto, op::GET_OBJECT),
        (LiveViewMethod::GetObject, op::GET_OBJECT),
    ] {
        let mut session = SimFujifilmSession::new(no_thumb.clone());
        let cfg = FujifilmConfig {
            live_view_method: method,
            ..fast_config()
        };
        FujifilmCamera::run(&mut session, cfg, async |cam| {
            assert_eq!(cam.live_view_op(), expected_op);
            assert_eq!(cam.fetch_live_view_frame().await.unwrap(), expected);
            Ok(())
        })
        .await
        .unwrap();
    }

    let mut thumb_session = SimFujifilmSession::new(SimFujifilmConfig::default());
    let thumb_cfg = FujifilmConfig {
        live_view_method: LiveViewMethod::GetThumb,
        ..fast_config()
    };
    FujifilmCamera::run(&mut thumb_session, thumb_cfg.clone(), async |cam| {
        assert_eq!(cam.live_view_op(), op::GET_THUMB);
        assert_eq!(cam.fetch_live_view_frame().await.unwrap(), expected);
        Ok(())
    })
    .await
    .unwrap();

    // Requiring `GetThumb` when absent fails `connect` with `Unsupported`.
    let mut unsupported = SimFujifilmSession::new(no_thumb);
    assert_eq!(
        FujifilmCamera::run(&mut unsupported, thumb_cfg.clone(), noop_body).await,
        Err(FujifilmError::Unsupported)
    );

    // Explicit `LiveViewMethod::GetThumb` does NOT fall back on `OperationNotSupported`.
    let mut no_fallback = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((
            op::GET_THUMB,
            SessionError::Response {
                code: response::OPERATION_NOT_SUPPORTED,
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut no_fallback, thumb_cfg, async |cam| {
            cam.fetch_live_view_frame().await
        })
        .await,
        Err(FujifilmError::Session(SessionError::Response {
            code: response::OPERATION_NOT_SUPPORTED,
            params: Vec::new(),
        }))
    );
}

#[tokio::test]
async fn run_rejects_foreign_and_unverified_namespaces_and_missing_ops() {
    let mut foreign = SimFujifilmConfig::default();
    foreign.device_info.vendor_extension_id = 1;
    let mut session = SimFujifilmSession::new(foreign);
    assert_eq!(
        FujifilmCamera::run(&mut session, fast_config(), noop_body).await,
        Err(FujifilmError::Unsupported)
    );
    assert_eq!(session.commands(), []);
    assert_eq!(session.close_count(), 1);

    for alias in [0x0000_0006, u32::MAX] {
        let mut cfg = SimFujifilmConfig::default();
        cfg.device_info.vendor_extension_id = alias;
        let mut session = SimFujifilmSession::new(cfg);
        assert_eq!(
            FujifilmCamera::run(&mut session, fast_config(), noop_body).await,
            Err(FujifilmError::IdentityUnverified)
        );
        assert_eq!(session.commands(), []);
        assert_eq!(session.close_count(), 1);
    }

    let mut missing_op = SimFujifilmConfig::default();
    missing_op
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::GET_OBJECT);
    let mut session = SimFujifilmSession::new(missing_op);
    assert_eq!(
        FujifilmCamera::run(&mut session, fast_config(), noop_body).await,
        Err(FujifilmError::Unsupported)
    );
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn run_propagates_open_and_devinfo_failures() {
    let mut open_fail = SimFujifilmSession::new(SimFujifilmConfig {
        open_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut open_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert_eq!(open_fail.close_count(), 0);

    let mut devinfo_fail = SimFujifilmSession::new(SimFujifilmConfig {
        device_info_override: Some(Err(SessionError::Transport(TransportError::Timeout))),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut devinfo_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(SessionError::Transport(
            TransportError::Timeout
        )))
    );
    assert_eq!(devinfo_fail.close_count(), 1);

    let mut devinfo_corrupt = SimFujifilmSession::new(SimFujifilmConfig {
        device_info_override: Some(Ok(vec![0x01])),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut devinfo_corrupt, fast_config(), noop_body).await,
        Err(FujifilmError::Codec(CodecError::Truncated {
            needed: 2,
            available: 1,
        }))
    );
}

#[tokio::test]
async fn run_propagates_teardown_and_close_failures() {
    // Body error wins over teardown and close failures.
    let mut body_wins = SimFujifilmSession::new(SimFujifilmConfig {
        fail_prop: Some((
            prop::TETHER_MODE,
            tether_mode::OFF,
            SessionError::Response {
                code: ResponseCode::GENERAL_ERROR.code(),
                params: Vec::new(),
            },
        )),
        close_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimFujifilmConfig::default()
    });
    let err = FujifilmCamera::run(&mut body_wins, fast_config(), async |_| {
        Err::<(), _>(FujifilmError::LiveViewNotReady)
    })
    .await
    .unwrap_err();
    assert_eq!(err, FujifilmError::LiveViewNotReady);
    assert_eq!(body_wins.close_count(), 1);

    // Teardown failure surfaces on `Ok(body)` and still restores remaining props + closes.
    let general = SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    };
    let mut teardown_tether_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_prop: Some((prop::TETHER_MODE, tether_mode::OFF, general.clone())),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut teardown_tether_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(general.clone()))
    );
    assert_eq!(teardown_tether_fail.usb_mode(), Some(usb_mode::CAMERA));
    assert_eq!(teardown_tether_fail.close_count(), 1);

    let mut teardown_usb_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_prop: Some((prop::USB_MODE, usb_mode::CAMERA, general.clone())),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut teardown_usb_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(general))
    );
    assert_eq!(teardown_usb_fail.tether_mode(), Some(tether_mode::OFF));
    assert_eq!(teardown_usb_fail.close_count(), 1);

    // Close failure surfaces after clean teardown.
    let mut close_fail = SimFujifilmSession::new(SimFujifilmConfig {
        close_failure: Some(SessionError::Transport(TransportError::Timeout)),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut close_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(SessionError::Transport(
            TransportError::Timeout
        )))
    );

    // Handled transport loss during body reports `NotOpen` rather than claiming teardown succeeded.
    let mut disconnect_body = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((
            op::GET_THUMB,
            SessionError::Transport(TransportError::Disconnected),
        )),
        ..SimFujifilmConfig::default()
    });
    let res = FujifilmCamera::run(&mut disconnect_body, fast_config(), async |cam| {
        assert!(cam.fetch_live_view_frame().await.is_err());
        Ok(())
    })
    .await;
    assert_eq!(res, Err(FujifilmError::Session(SessionError::NotOpen)));
    assert_eq!(disconnect_body.close_count(), 1);
}

#[tokio::test]
async fn handshake_retries_and_timeout_on_device_busy() {
    reset_clock();
    let mut session = SimFujifilmSession::new(SimFujifilmConfig {
        prop_busy_count: u32::MAX,
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    let err = FujifilmCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        FujifilmError::Session(SessionError::Response {
            code: response::DEVICE_BUSY,
            params: Vec::new(),
        })
    );

    // Zero-budget `ensure_prop_mode` and `read_prop_u32` return `LiveViewNotReady` without
    // fabricating `DEVICE_BUSY`.
    let mut zero_session = SimFujifilmSession::new(SimFujifilmConfig::default());
    let zero_cfg = FujifilmConfig {
        live_view_timeout: Duration::ZERO,
        ..fast_config()
    };
    assert_eq!(
        FujifilmCamera::run(&mut zero_session, zero_cfg.clone(), noop_body).await,
        Err(FujifilmError::LiveViewNotReady)
    );
    assert_eq!(count_ops(&zero_session, op::GET_DEVICE_PROP_DESC), 0);

    let mut read_only_cfg = SimFujifilmConfig::default();
    read_only_cfg
        .device_info
        .device_properties_supported
        .retain(|p| *p == prop::BATTERY_LEVEL);
    let mut zero_read_session = SimFujifilmSession::new(read_only_cfg);
    assert_eq!(
        FujifilmCamera::run(&mut zero_read_session, zero_cfg, noop_body).await,
        Err(FujifilmError::LiveViewNotReady)
    );
    assert_eq!(count_ops(&zero_read_session, op::GET_DEVICE_PROP_VALUE), 0);

    // Real `DEVICE_BUSY` response parameters are preserved on retry exhaustion.
    reset_clock();
    let busy_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![7],
    };
    let mut busy_param_session = SimFujifilmSession::new(SimFujifilmConfig {
        fail_get_prop: Some((prop::USB_MODE, busy_param.clone())),
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        FujifilmCamera::run(&mut busy_param_session, fast_config(), noop_body).await,
        Err(FujifilmError::Session(busy_param))
    );

    // Handshake steps share one `live_view_timeout` budget from `connect_fujifilm`.
    reset_clock();
    let shared_cfg = FujifilmConfig {
        live_view_timeout: Duration::from_millis(25),
        ..fast_config()
    };
    let mut shared_session = SimFujifilmSession::new(SimFujifilmConfig {
        prop_busy_count: 1,
        fail_get_prop: Some((
            prop::TETHER_MODE,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: vec![5],
            },
        )),
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        FujifilmCamera::run(&mut shared_session, shared_cfg, noop_body).await,
        Err(FujifilmError::Session(SessionError::Response {
            code: response::DEVICE_BUSY,
            params: vec![5],
        }))
    );
    assert_eq!(count_ops(&shared_session, op::GET_DEVICE_PROP_DESC), 3);

    // Handshake failure while reading `GET_DEVICE_PROP_DESC` propagates.
    let mut get_prop_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_get_prop: Some((
            prop::TETHER_MODE,
            SessionError::Response {
                code: ResponseCode::ACCESS_DENIED.code(),
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    assert!(
        FujifilmCamera::run(&mut get_prop_fail, fast_config(), noop_body)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn live_view_timeout_and_non_retryable_errors() {
    reset_clock();
    let mut busy_forever = SimFujifilmSession::new(SimFujifilmConfig {
        warm_up_codes: vec![response::DEVICE_BUSY; 16],
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    let err = FujifilmCamera::run(&mut busy_forever, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, FujifilmError::LiveViewNotReady);
    assert_eq!(count_ops(&busy_forever, op::GET_THUMB), 2);

    let mut hard_error = SimFujifilmSession::new(SimFujifilmConfig {
        warm_up_codes: vec![ResponseCode::ACCESS_DENIED.code()],
        ..SimFujifilmConfig::default()
    });
    let err = FujifilmCamera::run(&mut hard_error, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        FujifilmError::Session(SessionError::Response {
            code: ResponseCode::ACCESS_DENIED.code(),
            params: Vec::new(),
        })
    );

    let mut corrupt = SimFujifilmSession::new(SimFujifilmConfig {
        live_view_raw: Some(vec![0x00, 0x01, 0x02, 0x03]),
        ..SimFujifilmConfig::default()
    });
    let err = FujifilmCamera::run(&mut corrupt, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, FujifilmError::InvalidFrame(LiveViewError::MissingSoi));
}

#[tokio::test]
async fn pump_events_updates_all_tracked_properties_and_handles_other_events() {
    let mut session = SimFujifilmSession::new(SimFujifilmConfig::default());
    for prop_code in [
        prop::USB_MODE,
        prop::TETHER_MODE,
        prop::CAPTURE_STATE,
        prop::BATTERY_LEVEL,
        DevicePropCode(0xD999),
    ] {
        session.push_event(Event {
            code: event::DEVICE_PROP_CHANGED,
            transaction_id: 1,
            params: vec![u32::from(prop_code.0)],
        });
    }
    session.push_event(Event {
        code: event::CAPTURE_COMPLETE,
        transaction_id: 2,
        params: Vec::new(),
    });
    session.hold_events_until_live_view();

    FujifilmCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.pump_events().await.unwrap(), []);
        let _frame = cam.fetch_live_view_frame().await.unwrap();
        let batch = cam.pump_events().await.unwrap();
        assert_eq!(batch.len(), 6);
        assert_eq!(cam.usb_mode(), Some(usb_mode::PC_TETHER));
        assert_eq!(cam.tether_mode(), Some(tether_mode::PC_LIVE_VIEW));
        assert_eq!(cam.capture_state(), Some(capture_state::IDLE));
        assert_eq!(cam.battery_level(), Some(85));
        Ok(())
    })
    .await
    .unwrap();

    // During `capture_still`, `DevicePropChanged` + `CaptureComplete` are handled and
    // `RequestObjectTransfer` yields the SDRAM still handle.
    let mut transfer_session = SimFujifilmSession::new(SimFujifilmConfig {
        capture_event_delay: 5,
        ..SimFujifilmConfig::default()
    });
    transfer_session.push_event(Event {
        code: event::DEVICE_PROP_CHANGED,
        transaction_id: 10,
        params: vec![u32::from(prop::CAPTURE_STATE.0)],
    });
    transfer_session.push_event(Event {
        code: event::CAPTURE_COMPLETE,
        transaction_id: 11,
        params: Vec::new(),
    });
    transfer_session.push_event(Event {
        code: event::REQUEST_OBJECT_TRANSFER,
        transaction_id: 12,
        params: vec![0x0001_0001],
    });
    transfer_session.hold_events_until_live_view();

    let still = FujifilmCamera::run(&mut transfer_session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x0001_0001);

    // Queueing 32 events exercises the full `MAX_EVENT_DRAIN` pass limit in handshake drain.
    let mut full_drain = SimFujifilmSession::new(SimFujifilmConfig::default());
    for i in 0..32 {
        full_drain.push_event(Event {
            code: event::CAPTURE_COMPLETE,
            transaction_id: i,
            params: Vec::new(),
        });
    }
    FujifilmCamera::run(&mut full_drain, fast_config(), noop_body)
        .await
        .unwrap();

    // Queueing 32 held events exercises the full `MAX_EVENT_DRAIN` pass limit in `pump_events`.
    let mut full_pump = SimFujifilmSession::new(SimFujifilmConfig::default());
    for i in 0..32 {
        full_pump.push_event(Event {
            code: event::CAPTURE_COMPLETE,
            transaction_id: i,
            params: Vec::new(),
        });
    }
    full_pump.hold_events_until_live_view();
    FujifilmCamera::run(&mut full_pump, fast_config(), async |cam| {
        let _frame = cam.fetch_live_view_frame().await.unwrap();
        assert_eq!(cam.pump_events().await.unwrap().len(), 32);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn capture_still_unsupported_and_refusals() {
    // Missing `InitiateCapture` -> `CaptureUnsupported`.
    let mut no_cap = SimFujifilmConfig::default();
    no_cap
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::INITIATE_CAPTURE);
    let mut session = SimFujifilmSession::new(no_cap);
    assert_eq!(
        FujifilmCamera::run(&mut session, fast_config(), async |cam| {
            assert!(!cam.supports_capture());
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureUnsupported)
    );

    // `InitiateCapture` refused with non-busy response -> `CaptureRefused`.
    let mut refused = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((
            op::INITIATE_CAPTURE,
            SessionError::Response {
                code: ResponseCode::STORE_FULL.code(),
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut refused, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureRefused {
            operation: "initiate_capture",
            code: ResponseCode::STORE_FULL.code(),
        })
    );

    // Fatal session responses (`0x2003` / `0x2004`) stay `FujifilmError::Session`, never `CaptureRefused`.
    for fatal in [
        ResponseCode::SESSION_NOT_OPEN.code(),
        ResponseCode::INVALID_TRANSACTION_ID.code(),
    ] {
        let mut session_fatal = SimFujifilmSession::new(SimFujifilmConfig {
            fail_operation: Some((
                op::INITIATE_CAPTURE,
                SessionError::Response {
                    code: fatal,
                    params: Vec::new(),
                },
            )),
            ..SimFujifilmConfig::default()
        });
        assert_eq!(
            FujifilmCamera::run(&mut session_fatal, fast_config(), async |cam| {
                cam.capture_still().await
            })
            .await,
            Err(FujifilmError::Session(SessionError::Response {
                code: fatal,
                params: Vec::new(),
            }))
        );
    }

    // `InitiateCapture` transport failure -> `FujifilmError::Session`.
    let mut cap_tx_err = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((
            op::INITIATE_CAPTURE,
            SessionError::Transport(TransportError::Timeout),
        )),
        ..SimFujifilmConfig::default()
    });
    let res = FujifilmCamera::run(&mut cap_tx_err, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await;
    assert_eq!(
        res,
        Err(FujifilmError::Session(SessionError::Transport(
            TransportError::Timeout
        )))
    );

    // Still image larger than `max_still_bytes` -> `DataTooLarge`.
    let mut too_big_still = SimFujifilmSession::new(SimFujifilmConfig::default());
    let small_cap = FujifilmConfig {
        max_still_bytes: 2,
        ..fast_config()
    };
    assert_eq!(
        FujifilmCamera::run(&mut too_big_still, small_cap, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::Session(SessionError::DataTooLarge {
            announced: 8,
            limit: 2,
        }))
    );
}

#[tokio::test]
async fn capture_still_timeouts() {
    // `CAPTURE_STATE` stays busy past `capture_timeout` -> `CaptureTimeout` (reaching outer loop exit).
    reset_clock();
    let mut busy_state = SimFujifilmSession::new(SimFujifilmConfig {
        initial_capture_state: Some((DataType::UInt16, capture_state::BUSY)),
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    let idle_loop_cfg = FujifilmConfig {
        capture_timeout: Duration::from_millis(60),
        ..fast_config()
    };
    assert_eq!(
        FujifilmCamera::run(&mut busy_state, idle_loop_cfg, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureTimeout {
            timeout: Duration::from_millis(60)
        })
    );

    // `InitiateCapture` busy forever -> `CaptureTimeout`.
    reset_clock();
    let mut busy_cap = SimFujifilmSession::new(SimFujifilmConfig {
        capture_busy_count: u32::MAX,
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        FujifilmCamera::run(&mut busy_cap, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureTimeout {
            timeout: Duration::from_millis(50)
        })
    );

    // Event wait timeout -> `CaptureTimeout`.
    reset_clock();
    let mut event_timeout = SimFujifilmSession::new(SimFujifilmConfig {
        capture_event_delay: u32::MAX,
        ..SimFujifilmConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        FujifilmCamera::run(&mut event_timeout, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureTimeout {
            timeout: Duration::from_millis(50)
        })
    );
}

#[tokio::test]
async fn capture_still_uses_capture_timeout_for_prop_reads() {
    // `CAPTURE_STATE` `DeviceBusy` obeys `capture_timeout`, even when `live_view_timeout` is zero.
    reset_clock();
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut busy_once_cfg = SimFujifilmConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 2, busy.clone())),
        ..SimFujifilmConfig::default()
    };
    busy_once_cfg
        .device_info
        .device_properties_supported
        .retain(|p| *p == prop::CAPTURE_STATE);
    let mut zero_lv = SimFujifilmSession::new(busy_once_cfg).with_clock(stepping_clock);
    let capture_only_cfg = FujifilmConfig {
        live_view_timeout: Duration::from_millis(25),
        capture_timeout: Duration::from_millis(100),
        ..fast_config()
    };
    assert!(
        FujifilmCamera::run(&mut zero_lv, capture_only_cfg, async |cam| {
            cam.capture_still().await
        })
        .await
        .is_ok()
    );

    // Exhausted `DeviceBusy` on `CAPTURE_STATE` during `wait_capture_idle` -> `CaptureTimeout`.
    reset_clock();
    let mut idle_busy_cfg = SimFujifilmConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 2, busy.clone())),
        ..SimFujifilmConfig::default()
    };
    idle_busy_cfg
        .device_info
        .device_properties_supported
        .retain(|p| *p == prop::CAPTURE_STATE);
    let mut idle_busy = SimFujifilmSession::new(idle_busy_cfg).with_clock(stepping_clock);
    let short_cap_cfg = FujifilmConfig {
        live_view_timeout: Duration::from_secs(5),
        capture_timeout: Duration::from_millis(25),
        ..fast_config()
    };
    assert_eq!(
        FujifilmCamera::run(&mut idle_busy, short_cap_cfg.clone(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::CaptureTimeout {
            timeout: Duration::from_millis(25)
        })
    );

    // Non-busy property error during `wait_capture_idle` propagates.
    reset_clock();
    let denied = SessionError::Response {
        code: ResponseCode::ACCESS_DENIED.code(),
        params: Vec::new(),
    };
    let mut idle_denied_cfg = SimFujifilmConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 2, denied.clone())),
        ..SimFujifilmConfig::default()
    };
    idle_denied_cfg
        .device_info
        .device_properties_supported
        .retain(|p| *p == prop::CAPTURE_STATE);
    let mut idle_denied = SimFujifilmSession::new(idle_denied_cfg).with_clock(stepping_clock);
    assert_eq!(
        FujifilmCamera::run(&mut idle_denied, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::Session(denied))
    );
}

#[tokio::test]
async fn capture_still_respects_capture_timeout_on_prop_events() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let denied = SessionError::Response {
        code: ResponseCode::ACCESS_DENIED.code(),
        params: Vec::new(),
    };
    let short_cap_cfg = FujifilmConfig {
        live_view_timeout: Duration::from_secs(5),
        capture_timeout: Duration::from_millis(80),
        ..fast_config()
    };

    // `DevicePropChanged` `DeviceBusy` vs non-busy failure during `wait_for_captured_handle`.
    for (prop_err, expected) in [
        (
            busy,
            FujifilmError::CaptureTimeout {
                timeout: Duration::from_millis(80),
            },
        ),
        (denied.clone(), FujifilmError::Session(denied)),
    ] {
        reset_clock();
        let mut cfg = SimFujifilmConfig {
            fail_get_prop: Some((prop::BATTERY_LEVEL, prop_err)),
            ..SimFujifilmConfig::default()
        };
        cfg.device_info
            .device_properties_supported
            .retain(|p| *p == prop::USB_MODE || *p == prop::TETHER_MODE);
        let mut session = SimFujifilmSession::new(cfg).with_clock(stepping_clock);
        session.push_event(Event {
            code: event::DEVICE_PROP_CHANGED,
            transaction_id: 99,
            params: vec![u32::from(prop::BATTERY_LEVEL.0)],
        });
        session.hold_events_until_live_view();
        assert_eq!(
            FujifilmCamera::run(&mut session, short_cap_cfg.clone(), async |cam| {
                cam.capture_still().await
            })
            .await,
            Err(expected)
        );
    }
}

#[tokio::test]
async fn sim_session_debug_redaction_and_open_guards() {
    let secret = [234, 131, 207, 197];
    let cfg = SimFujifilmConfig {
        live_view_raw: Some(secret.to_vec()),
        live_view_jpeg: secret.to_vec(),
        still_image: secret.to_vec(),
        device_info_override: Some(Ok(secret.to_vec())),
        ..SimFujifilmConfig::default()
    };
    let mut no_props_sim = SimFujifilmSession::new(SimFujifilmConfig {
        initial_capture_state: None,
        battery_level: None,
        ..SimFujifilmConfig::default()
    });
    no_props_sim.set_capture_state(capture_state::BUSY);
    no_props_sim.set_battery_level(10);
    assert_eq!(no_props_sim.capture_state(), None);

    let mut session = SimFujifilmSession::new(cfg.clone());
    session.set_capture_state(capture_state::BUSY);
    session.set_battery_level(42);
    assert_eq!(session.capture_state(), Some(capture_state::BUSY));
    for shown in [format!("{cfg:?}"), format!("{session:?}")] {
        assert!(!shown.contains("234, 131, 207, 197"));
    }

    assert_eq!(session.get_device_info().await, Err(SessionError::NotOpen));
    assert_eq!(
        session
            .transaction(op::GET_DEVICE_PROP_VALUE, &[], None)
            .await,
        Err(SessionError::NotOpen)
    );
    assert_eq!(session.poll_event().await, Err(SessionError::NotOpen));

    session.open().await.unwrap();
    assert_eq!(session.open().await, Err(SessionError::AlreadyOpen));
    assert_eq!(session.poll_event().await, Ok(None));
    assert_eq!(
        session
            .receive_bounded(op::GET_DEVICE_PROP_VALUE, &[], 100)
            .await,
        Err(SessionError::BoundedReceiveUnsupported)
    );
    assert!(
        session
            .transaction_within(
                Duration::from_secs(1),
                op::GET_DEVICE_PROP_VALUE,
                &[u32::from(prop::USB_MODE.0)],
                None
            )
            .await
            .is_ok()
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn sim_session_property_and_handle_validation() {
    let mut session = SimFujifilmSession::new(SimFujifilmConfig::default());
    session.open().await.unwrap();
    for (op_code, params, data_out, expected_code) in [
        (
            op::GET_DEVICE_PROP_DESC,
            Vec::new(),
            None,
            ResponseCode::INVALID_PARAMETER.code(),
        ),
        (
            op::GET_DEVICE_PROP_DESC,
            vec![0xD999],
            None,
            response::DEVICE_PROP_NOT_SUPPORTED,
        ),
        (
            op::GET_DEVICE_PROP_VALUE,
            Vec::new(),
            None,
            ResponseCode::INVALID_PARAMETER.code(),
        ),
        (
            op::GET_DEVICE_PROP_VALUE,
            vec![0xD999],
            None,
            response::DEVICE_PROP_NOT_SUPPORTED,
        ),
        (
            op::SET_DEVICE_PROP_VALUE,
            Vec::new(),
            None,
            ResponseCode::INVALID_PARAMETER.code(),
        ),
        (
            op::SET_DEVICE_PROP_VALUE,
            vec![u32::from(prop::USB_MODE.0)],
            None,
            ResponseCode::INVALID_PARAMETER.code(),
        ),
        (
            op::SET_DEVICE_PROP_VALUE,
            vec![u32::from(prop::USB_MODE.0)],
            Some(&[1, 2, 3][..]),
            ResponseCode::INVALID_PARAMETER.code(),
        ),
        (
            op::SET_DEVICE_PROP_VALUE,
            vec![0xD999],
            Some(&[1, 0][..]),
            response::DEVICE_PROP_NOT_SUPPORTED,
        ),
        (
            op::GET_THUMB,
            vec![handle::LIVE_VIEW],
            None,
            response::NO_THUMBNAIL_PRESENT,
        ),
        (
            op::GET_OBJECT_INFO,
            vec![0x0001_0001],
            None,
            response::INVALID_OBJECT_HANDLE,
        ),
        (
            op::GET_OBJECT,
            vec![0x0001_0001],
            None,
            response::INVALID_OBJECT_HANDLE,
        ),
        (0x9999, Vec::new(), None, response::OPERATION_NOT_SUPPORTED),
    ] {
        assert_eq!(
            session.transaction(op_code, &params, data_out).await,
            Err(SessionError::Response {
                code: expected_code,
                params: Vec::new(),
            })
        );
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn sim_session_bounded_size_and_injected_failures() {
    let mut lv_too_big = SimFujifilmSession::new(SimFujifilmConfig {
        initial_tether_mode: Some((DataType::UInt16, tether_mode::PC_LIVE_VIEW)),
        ..SimFujifilmConfig::default()
    });
    lv_too_big.open().await.unwrap();
    assert_eq!(
        lv_too_big
            .receive_bounded(op::GET_THUMB, &[handle::LIVE_VIEW], 4)
            .await,
        Err(SessionError::DataTooLarge {
            announced: 10,
            limit: 4,
        })
    );
    lv_too_big
        .transaction(op::INITIATE_CAPTURE, &[0, 0], None)
        .await
        .unwrap();
    assert!(matches!(
        lv_too_big
            .receive_bounded(op::GET_OBJECT_INFO, &[0x0001_0001], 4)
            .await,
        Err(SessionError::DataTooLarge { limit: 4, .. })
    ));
    lv_too_big.close().await.unwrap();

    let mut nth_and_get = SimFujifilmSession::new(SimFujifilmConfig {
        fail_nth: Some((
            op::GET_DEVICE_PROP_VALUE,
            1,
            SessionError::Transport(TransportError::Timeout),
        )),
        fail_get_prop: Some((
            prop::BATTERY_LEVEL,
            SessionError::Response {
                code: response::DEVICE_PROP_NOT_SUPPORTED,
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    nth_and_get.open().await.unwrap();
    assert_eq!(
        nth_and_get
            .transaction(
                op::GET_DEVICE_PROP_VALUE,
                &[u32::from(prop::BATTERY_LEVEL.0)],
                None
            )
            .await,
        Err(SessionError::Transport(TransportError::Timeout))
    );
    assert!(!nth_and_get.is_open());

    let mut fail_get_val = SimFujifilmSession::new(SimFujifilmConfig {
        fail_get_prop: Some((
            prop::BATTERY_LEVEL,
            SessionError::Response {
                code: response::DEVICE_PROP_NOT_SUPPORTED,
                params: Vec::new(),
            },
        )),
        ..SimFujifilmConfig::default()
    });
    fail_get_val.open().await.unwrap();
    assert_eq!(
        fail_get_val
            .transaction(
                op::GET_DEVICE_PROP_VALUE,
                &[u32::from(prop::BATTERY_LEVEL.0)],
                None
            )
            .await,
        Err(SessionError::Response {
            code: response::DEVICE_PROP_NOT_SUPPORTED,
            params: Vec::new(),
        })
    );
    fail_get_val.close().await.unwrap();
}

#[tokio::test]
async fn handshake_prop_widths_and_decode_failures() {
    // Exercise `DataType::UInt8` and `DataType::UInt32` in `handle_get_prop_desc` + `prop_desc_scalars`.
    let mut mixed_widths = SimFujifilmSession::new(SimFujifilmConfig {
        initial_usb_mode: Some((DataType::UInt8, usb_mode::CAMERA)),
        initial_tether_mode: Some((DataType::UInt32, tether_mode::OFF)),
        initial_capture_state: Some((DataType::UInt32, capture_state::IDLE)),
        ..SimFujifilmConfig::default()
    });
    FujifilmCamera::run(&mut mixed_widths, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(mixed_widths.usb_mode(), Some(usb_mode::CAMERA));
    assert_eq!(mixed_widths.tether_mode(), Some(tether_mode::OFF));

    // Malformed `GetDevicePropDesc`, `Value::String` desc, connect `set_prop_retry`, and
    // `CAPTURE_STATE` / `BATTERY_LEVEL` `fail_get_prop` / malformed `GetDevicePropValue`.
    let mut corrupt_desc = SimFujifilmSession::new(SimFujifilmConfig {
        raw_prop_override: Some((op::GET_DEVICE_PROP_DESC, prop::USB_MODE, vec![0x01])),
        ..SimFujifilmConfig::default()
    });
    assert!(matches!(
        FujifilmCamera::run(&mut corrupt_desc, fast_config(), noop_body).await,
        Err(FujifilmError::Codec(_))
    ));

    let str_desc_bytes = crate::ptp::DevicePropDesc {
        code: prop::USB_MODE,
        get_set: crate::ptp::GetSet::GetSet,
        factory_default: crate::ptp::Value::String(String::new()),
        current: crate::ptp::Value::String(String::new()),
        form: crate::ptp::PropertyForm::None,
    }
    .to_bytes()
    .unwrap();
    let mut str_desc = SimFujifilmSession::new(SimFujifilmConfig {
        raw_prop_override: Some((op::GET_DEVICE_PROP_DESC, prop::USB_MODE, str_desc_bytes)),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut str_desc, fast_config(), noop_body).await,
        Err(FujifilmError::PropParse(
            PropParseError::UnsupportedLength { len: 0 }
        ))
    );

    let denied = SessionError::Response {
        code: ResponseCode::ACCESS_DENIED.code(),
        params: Vec::new(),
    };
    let mut set_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_prop: Some((prop::USB_MODE, usb_mode::PC_TETHER, denied.clone())),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut set_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(denied.clone()))
    );

    for prop_code in [prop::CAPTURE_STATE, prop::BATTERY_LEVEL] {
        let mut get_fail = SimFujifilmSession::new(SimFujifilmConfig {
            fail_get_prop: Some((prop_code, denied.clone())),
            ..SimFujifilmConfig::default()
        });
        assert_eq!(
            FujifilmCamera::run(&mut get_fail, fast_config(), noop_body).await,
            Err(FujifilmError::Session(denied.clone()))
        );
    }

    let mut bad_scalar = SimFujifilmSession::new(SimFujifilmConfig {
        raw_prop_override: Some((op::GET_DEVICE_PROP_VALUE, prop::CAPTURE_STATE, Vec::new())),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut bad_scalar, fast_config(), noop_body).await,
        Err(FujifilmError::PropParse(PropParseError::Empty))
    );
}

#[tokio::test]
async fn event_poll_and_object_info_failures() {
    let denied = SessionError::Response {
        code: ResponseCode::ACCESS_DENIED.code(),
        params: Vec::new(),
    };
    // Connect drain `poll_event_within` failure.
    let mut drain_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_poll_event: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimFujifilmConfig::default()
    });
    assert!(matches!(
        FujifilmCamera::run(&mut drain_fail, fast_config(), noop_body).await,
        Err(FujifilmError::Session(SessionError::Transport(_)))
    ));

    // `GET_OBJECT_INFO` failure and malformed `ObjectInfo` decode failure.
    let mut info_fail = SimFujifilmSession::new(SimFujifilmConfig {
        fail_operation: Some((op::GET_OBJECT_INFO, denied.clone())),
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut info_fail, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::Session(denied.clone()))
    );

    let mut bad_info = SimFujifilmSession::new(SimFujifilmConfig {
        raw_object_info: Some(vec![0x01]),
        ..SimFujifilmConfig::default()
    });
    assert!(matches!(
        FujifilmCamera::run(&mut bad_info, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::Codec(_))
    ));

    // `pump_events` failure when polling or refreshing changed properties, plus `poll_event` fail
    // during `wait_for_captured_handle`.
    let mut pump_cfg = SimFujifilmConfig {
        fail_get_prop: Some((prop::BATTERY_LEVEL, denied.clone())),
        ..SimFujifilmConfig::default()
    };
    pump_cfg
        .device_info
        .device_properties_supported
        .retain(|p| *p != prop::BATTERY_LEVEL);
    let mut pump_prop_fail = SimFujifilmSession::new(pump_cfg);
    pump_prop_fail.push_event(Event {
        code: event::DEVICE_PROP_CHANGED,
        transaction_id: 21,
        params: vec![u32::from(prop::BATTERY_LEVEL.0)],
    });
    pump_prop_fail.hold_events_until_live_view();
    assert_eq!(
        FujifilmCamera::run(&mut pump_prop_fail, fast_config(), async |cam| {
            let _ = cam.fetch_live_view_frame().await.unwrap();
            cam.pump_events().await
        })
        .await,
        Err(FujifilmError::Session(denied))
    );

    let mut pump_poll_fail = SimFujifilmSession::new(SimFujifilmConfig::default());
    assert!(matches!(
        FujifilmCamera::run(&mut pump_poll_fail, fast_config(), async |cam| {
            cam.session_mut()
                .set_fail_poll_event(Some(SessionError::Transport(TransportError::Timeout)));
            cam.pump_events().await
        })
        .await,
        Err(FujifilmError::Session(SessionError::Transport(_)))
    ));

    let mut wait_poll_fail = SimFujifilmSession::new(SimFujifilmConfig::default());
    assert!(matches!(
        FujifilmCamera::run(&mut wait_poll_fail, fast_config(), async |cam| {
            cam.session_mut()
                .set_fail_poll_event(Some(SessionError::Transport(TransportError::Timeout)));
            cam.capture_still().await
        })
        .await,
        Err(FujifilmError::Session(SessionError::Transport(_)))
    ));
}

fn fujifilm_run_flag_body(
    cam: &mut FujifilmCamera<&mut SimFujifilmSession>, fail: bool,
) -> Result<u32, FujifilmError> {
    let _ = cam.device_info();
    if fail {
        Err(FujifilmError::Unsupported)
    } else {
        Ok(7)
    }
}

#[tokio::test]
async fn run_covers_connect_err_body_ok_and_body_err_with_one_body_type() {
    let mut bad_cfg = SimFujifilmConfig::default();
    bad_cfg.device_info.vendor_extension_id = 1;
    let outcomes = [
        (bad_cfg, false, Err(FujifilmError::Unsupported)),
        (SimFujifilmConfig::default(), false, Ok(7)),
        (
            SimFujifilmConfig::default(),
            true,
            Err(FujifilmError::Unsupported),
        ),
    ];
    for (cfg, fail, expected) in outcomes {
        let mut session = SimFujifilmSession::new(cfg);
        assert_eq!(
            FujifilmCamera::run(&mut session, fast_config(), async |cam| {
                fujifilm_run_flag_body(cam, fail)
            })
            .await,
            expected
        );
    }
}

#[tokio::test]
async fn next_live_view_frame_and_arc_cover_ok_and_errors() {
    let expected = SimFujifilmConfig::default().live_view_jpeg;

    let mut ok_session = SimFujifilmSession::new(SimFujifilmConfig {
        warm_up_codes: vec![response::DEVICE_BUSY],
        ..SimFujifilmConfig::default()
    });
    let frame = FujifilmCamera::run(&mut ok_session, fast_config(), async |cam| {
        cam.next_live_view_arc().await
    })
    .await
    .unwrap();
    assert_eq!(&*frame, expected.as_slice());

    let mut raw_err_session = SimFujifilmSession::new(SimFujifilmConfig {
        warm_up_codes: vec![ResponseCode::ACCESS_DENIED.code()],
        ..SimFujifilmConfig::default()
    });
    assert_eq!(
        FujifilmCamera::run(&mut raw_err_session, fast_config(), async |cam| {
            cam.next_live_view_arc().await
        })
        .await,
        Err(FujifilmError::Session(SessionError::Response {
            code: ResponseCode::ACCESS_DENIED.code(),
            params: Vec::new(),
        }))
    );

    let mut decode_err_session = SimFujifilmSession::new(SimFujifilmConfig {
        live_view_raw: Some(vec![0x00, 0x01, 0x02, 0x03]),
        ..SimFujifilmConfig::default()
    });
    FujifilmCamera::run(&mut decode_err_session, fast_config(), async |cam| {
        assert_eq!(
            cam.next_live_view_frame().await,
            Err(FujifilmError::InvalidFrame(LiveViewError::MissingSoi))
        );
        assert_eq!(
            cam.next_live_view_arc().await,
            Err(FujifilmError::InvalidFrame(LiveViewError::MissingSoi))
        );
        Ok(())
    })
    .await
    .unwrap();
}
