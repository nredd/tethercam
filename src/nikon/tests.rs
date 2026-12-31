//! End-to-end tests for the Nikon PTP driver against [`SimNikonSession`].
//!
//! References:
//! - `docs/architecture.md`

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::sim::{SimNikonConfig, SimNikonSession};
use super::*;
use crate::ptp::session::{PtpSession, SessionError};
use crate::ptp::{CodecError, DevicePropCode, ResponseCode};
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

fn fast_config() -> NikonConfig {
    NikonConfig::new(
        Duration::ZERO,
        Duration::from_millis(50),
        Duration::from_millis(50),
    )
}

/// Shared no-op body for lifecycle tests (exercised in a succeeding test so its single region
/// stays 100% covered).
pub(super) async fn noop_body<S: PtpSession>(
    _cam: &mut NikonCamera<&mut S>,
) -> Result<(), NikonError> {
    Ok(())
}

pub(super) fn count_ops(session: &SimNikonSession, operation: u16) -> usize {
    session
        .commands()
        .iter()
        .filter(|cmd| cmd.operation == operation)
        .count()
}

#[test]
fn default_config_has_expected_budgets() {
    let cfg = NikonConfig::default();
    assert_eq!(cfg.poll_interval, Duration::from_millis(50));
    assert_eq!(cfg.live_view_timeout, Duration::from_secs(5));
    assert_eq!(cfg.capture_timeout, Duration::from_secs(15));
    assert!(!cfg.allow_mtp_alias);
    assert_eq!(VENDOR_ID, 0x04B0);
}

#[tokio::test]
async fn run_connects_streams_live_view_captures_still_and_cleans_up() {
    let sim_cfg = SimNikonConfig {
        start_live_view_codes: vec![response::DEVICE_BUSY],
        device_ready_codes: vec![response::DEVICE_BUSY],
        warm_up_codes: vec![response::NOT_LIVE_VIEW, response::DEVICE_BUSY],
        capture_init_codes: vec![response::DEVICE_BUSY],
        capture_event_delay: 1,
        ..SimNikonConfig::default()
    };
    let expected_jpeg = sim_cfg.live_view_jpeg.clone();
    let expected_still = sim_cfg.still_bytes.clone();
    let serial = sim_cfg.device_info.serial_number.clone();
    let mut session = SimNikonSession::new(sim_cfg);
    session.push_event(0xC199, 1);

    let (frame, still) = NikonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.device_info().manufacturer, "Nikon Corporation");
        assert_eq!(cam.device_info().model, "Z Simulated");
        assert_eq!(cam.battery_level(), Some(100));
        assert_eq!(cam.live_view_prohibit(), Some(0));

        let shown = format!("{cam:?}");
        assert!(!shown.contains("SimNikonSession"));
        assert!(!shown.contains(&serial), "{shown}");

        assert_eq!(cam.refresh_battery_level().await.unwrap(), Some(100));
        let frame = cam.next_live_view_frame().await.unwrap();
        let still = cam.capture_still().await.unwrap();
        let still_debug = format!("{still:?}");
        assert!(still_debug.contains("CapturedStill"));
        assert!(!still_debug.contains("255, 216"));
        Ok((frame, still))
    })
    .await
    .unwrap();

    assert_eq!(frame, expected_jpeg);
    assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);
    assert_eq!(still.data, expected_still);
    assert_eq!(session.sdram_handles(), [0u32; 0]);
    assert!(!session.live_view_active());
    assert_eq!(session.camera_mode(), 0);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);

    NikonCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(session.close_count(), 2);
}

#[tokio::test]
async fn run_handles_optional_operations_and_properties_absent() {
    let mut cfg = SimNikonConfig {
        battery_level: None,
        ..SimNikonConfig::default()
    };
    cfg.device_info.device_properties_supported.clear();
    cfg.device_info.operations_supported.retain(|code| {
        ![
            op::CHANGE_CAMERA_MODE,
            op::DEVICE_READY,
            op::GET_DEVICE_PROP_VALUE,
            op::DELETE_IMAGE_SDRAM,
        ]
        .contains(&code.0)
    });
    let mut session = SimNikonSession::new(cfg);

    let still = NikonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.battery_level(), None);
        assert_eq!(cam.live_view_prohibit(), None);
        assert_eq!(cam.refresh_battery_level().await.unwrap(), None);
        let _ = cam.next_live_view_frame().await.unwrap();
        cam.capture_still().await
    })
    .await
    .unwrap();

    assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);
    assert_eq!(count_ops(&session, op::CHANGE_CAMERA_MODE), 0);
    assert_eq!(count_ops(&session, op::DEVICE_READY), 0);
    assert_eq!(count_ops(&session, op::DELETE_IMAGE_SDRAM), 0);
    assert_eq!(count_ops(&session, op::DELETE_OBJECT), 1);
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);

    // Properties advertised without `GET_DEVICE_PROP_VALUE` skip property reads cleanly.
    let mut no_prop_read = SimNikonConfig::default();
    no_prop_read
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::GET_DEVICE_PROP_VALUE);
    let mut session = SimNikonSession::new(no_prop_read);
    NikonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.battery_level(), None);
        assert_eq!(cam.live_view_prohibit(), None);
        assert_eq!(cam.refresh_battery_level().await.unwrap(), None);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn run_rejects_foreign_and_mtp_unverified_identities() {
    let mut foreign = SimNikonConfig::default();
    foreign.device_info.vendor_extension_id = 1;
    let mut session = SimNikonSession::new(foreign);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Unsupported)
    );
    assert_eq!(session.commands(), []);
    assert_eq!(session.close_count(), 1);

    let mut allowed_cfg = fast_config();
    allowed_cfg.allow_mtp_alias = true;
    for alias in [6, u32::MAX] {
        let mut cfg = SimNikonConfig::default();
        cfg.device_info.vendor_extension_id = alias;
        let mut session = SimNikonSession::new(cfg.clone());
        assert_eq!(
            NikonCamera::run(&mut session, fast_config(), noop_body).await,
            Err(NikonError::IdentityUnverified)
        );
        assert_eq!(session.commands(), []);
        assert_eq!(session.close_count(), 1);

        // Opt-in accepts both MTP aliases when required Nikon operations are present.
        let mut allowed_session = SimNikonSession::new(cfg.clone());
        NikonCamera::run(&mut allowed_session, allowed_cfg.clone(), noop_body)
            .await
            .unwrap();
        assert_eq!(allowed_session.close_count(), 1);

        // Missing a required operation fails with `Unsupported` even when opted in.
        cfg.device_info
            .operations_supported
            .retain(|op_code| op_code.0 != op::GET_LIVE_VIEW_IMG);
        let mut missing_op = SimNikonSession::new(cfg);
        assert_eq!(
            NikonCamera::run(&mut missing_op, allowed_cfg.clone(), noop_body).await,
            Err(NikonError::Unsupported)
        );
        assert_eq!(missing_op.commands(), []);
        assert_eq!(missing_op.close_count(), 1);
    }

    let mut missing_op = SimNikonConfig::default();
    missing_op
        .device_info
        .operations_supported
        .retain(|op_code| op_code.0 != op::GET_LIVE_VIEW_IMG);
    let mut session = SimNikonSession::new(missing_op);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Unsupported)
    );
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn run_propagates_open_devinfo_and_handshake_failures() {
    let mut session = SimNikonSession::new(SimNikonConfig {
        open_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert_eq!(session.close_count(), 0);

    let mut session = SimNikonSession::new(SimNikonConfig {
        device_info_override: Some(Err(SessionError::Transport(TransportError::Timeout))),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(SessionError::Transport(
            TransportError::Timeout
        )))
    );
    assert_eq!(session.close_count(), 1);

    let mut session = SimNikonSession::new(SimNikonConfig {
        device_info_override: Some(Ok(vec![0x01])),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Codec(CodecError::Truncated {
            needed: 2,
            available: 1,
        }))
    );
    assert_eq!(session.close_count(), 1);

    // `LiveViewProhibit` non-zero aborts before `StartLiveView` while restoring camera mode.
    let mut session = SimNikonSession::new(SimNikonConfig {
        live_view_prohibit: 0x0000_0004,
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::LiveViewProhibited {
            condition: 0x0000_0004,
        })
    );
    assert_eq!(count_ops(&session, op::START_LIVE_VIEW), 0);
    assert_eq!(session.camera_mode(), 0);
    assert_eq!(session.close_count(), 1);

    // `GET_DEVICE_PROP_VALUE` error during `LiveViewProhibit` or `BatteryLevel` read.
    let prop_err = SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    };
    for fail_param in [
        u32::from(prop::LIVE_VIEW_PROHIBIT.0),
        u32::from(prop::BATTERY_LEVEL.0),
    ] {
        let mut session = SimNikonSession::new(SimNikonConfig {
            fail_param: Some((op::GET_DEVICE_PROP_VALUE, fail_param, prop_err.clone())),
            ..SimNikonConfig::default()
        });
        assert_eq!(
            NikonCamera::run(&mut session, fast_config(), noop_body).await,
            Err(NikonError::Session(prop_err.clone()))
        );
        assert_eq!(session.camera_mode(), 0);
    }
}

#[tokio::test]
async fn handshake_handles_camera_mode_start_live_view_and_device_ready_errors() {
    // `ChangeCameraMode` busy retries then expires, refused, and hard error.
    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_param: Some((
            op::CHANGE_CAMERA_MODE,
            1,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: Vec::new(),
            },
        )),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::LiveViewNotReady)
    );

    for code in [
        response::CHANGE_CAMERA_MODE_FAILED,
        response::INVALID_STATUS,
    ] {
        let mut session = SimNikonSession::new(SimNikonConfig {
            fail_param: Some((
                op::CHANGE_CAMERA_MODE,
                1,
                SessionError::Response {
                    code,
                    params: Vec::new(),
                },
            )),
            ..SimNikonConfig::default()
        });
        assert_eq!(
            NikonCamera::run(&mut session, fast_config(), noop_body).await,
            Err(NikonError::LiveViewProhibited { condition: 0 })
        );
    }

    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::CHANGE_CAMERA_MODE, timeout.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(timeout.clone()))
    );

    // `ChangeCameraMode` retries `DEVICE_BUSY` once then succeeds.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((
            op::CHANGE_CAMERA_MODE,
            1,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: Vec::new(),
            },
        )),
        ..SimNikonConfig::default()
    });
    NikonCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(count_ops(&session, op::CHANGE_CAMERA_MODE), 3);
}

#[tokio::test]
async fn handshake_handles_start_live_view_and_device_ready_errors() {
    let timeout = SessionError::Transport(TransportError::Timeout);
    // `StartLiveView` timeout, `InvalidStatus`, and hard error.
    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        start_live_view_codes: vec![response::DEVICE_BUSY; 16],
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::LiveViewNotReady)
    );

    let mut session = SimNikonSession::new(SimNikonConfig {
        start_live_view_codes: vec![response::INVALID_STATUS],
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::LiveViewProhibited { condition: 0 })
    );

    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::START_LIVE_VIEW, timeout.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(timeout.clone()))
    );

    // `DeviceReady` timeout and hard error after `StartLiveView` still trigger `EndLiveView`.
    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        device_ready_codes: vec![response::DEVICE_BUSY; 16],
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::LiveViewNotReady)
    );
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);

    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((
            op::DEVICE_READY,
            SessionError::Response {
                code: ResponseCode::GENERAL_ERROR.code(),
                params: Vec::new(),
            },
        )),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        }))
    );
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);
}

#[tokio::test]
async fn teardown_runs_best_effort_and_preserves_error_precedence() {
    let general = || SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    };

    // Body error wins over `EndLiveView`, `ChangeCameraMode(0)`, and `close` failures.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::END_LIVE_VIEW, general())),
        fail_param: Some((op::CHANGE_CAMERA_MODE, 0, general())),
        close_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimNikonConfig::default()
    });
    let err = NikonCamera::run(&mut session, fast_config(), async |_| {
        Err::<(), _>(NikonError::LiveViewNotReady)
    })
    .await
    .unwrap_err();
    assert_eq!(err, NikonError::LiveViewNotReady);
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);
    assert_eq!(count_ops(&session, op::CHANGE_CAMERA_MODE), 2);
    assert_eq!(session.close_count(), 1);

    // `EndLiveView` fails on `Ok` body -> `ChangeCameraMode(0)` still runs, first error wins.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::END_LIVE_VIEW, general())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(general()))
    );
    assert_eq!(session.camera_mode(), 0);
    assert_eq!(session.close_count(), 1);

    // `ChangeCameraMode(0)` fails on `Ok` body.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_param: Some((op::CHANGE_CAMERA_MODE, 0, general())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(general()))
    );
    assert_eq!(session.close_count(), 1);

    // `close` fails on `Ok` body.
    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut session = SimNikonSession::new(SimNikonConfig {
        close_failure: Some(timeout.clone()),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(NikonError::Session(timeout))
    );
    assert_eq!(session.close_count(), 1);

    // Transport error handled inside body closes session; teardown reports `NotOpen`.
    let disconnect = SessionError::Transport(TransportError::Disconnected);
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::GET_LIVE_VIEW_IMG, disconnect.clone())),
        ..SimNikonConfig::default()
    });
    let res = NikonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(
            cam.fetch_live_view_frame().await,
            Err(NikonError::Session(disconnect))
        );
        Ok(())
    })
    .await;
    assert_eq!(res, Err(NikonError::Session(SessionError::NotOpen)));
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 0);
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn live_view_timeout_and_non_retryable_errors() {
    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        warm_up_codes: vec![response::NOT_LIVE_VIEW; 16],
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    let err = NikonCamera::run(&mut session, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, NikonError::LiveViewNotReady);
    assert_eq!(count_ops(&session, op::GET_LIVE_VIEW_IMG), 2);
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);

    let mut session = SimNikonSession::new(SimNikonConfig {
        warm_up_codes: vec![ResponseCode::OPERATION_NOT_SUPPORTED.code()],
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.fetch_live_view_frame().await
        })
        .await,
        Err(NikonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        }))
    );

    let mut session = SimNikonSession::new(SimNikonConfig {
        live_view_raw: Some(vec![0x00, 0x01, 0x02, 0x03]),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.next_live_view_frame().await
        })
        .await,
        Err(NikonError::InvalidFrame(LiveViewError::MissingSoi))
    );
}

#[tokio::test]
async fn capture_still_handles_events_fallbacks_refusals_timeouts_and_cleanup() {
    // Missing capture operations returns `CaptureUnsupported`.
    let mut no_capture = SimNikonConfig::default();
    no_capture
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::INITIATE_CAPTURE_REC_IN_SDRAM);
    let mut session = SimNikonSession::new(no_capture);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::CaptureUnsupported)
    );

    let mut no_get_obj = SimNikonConfig::default();
    no_get_obj
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::GET_OBJECT);
    let mut session = SimNikonSession::new(no_get_obj);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::CaptureUnsupported)
    );

    // `ObjectAdded`, `ObjectAddedInSDRAM`, and `CaptureCompleteRecInSdram` fallback.
    for (event_code, handle) in [
        (event::OBJECT_ADDED_IN_SDRAM, SDRAM_OBJECT_HANDLE),
        (event::OBJECT_ADDED, 0x0001_2345),
        (event::CAPTURE_COMPLETE_REC_IN_SDRAM, SDRAM_OBJECT_HANDLE),
    ] {
        let mut session = SimNikonSession::new(SimNikonConfig {
            capture_event_code: event_code,
            capture_handle: handle,
            ..SimNikonConfig::default()
        });
        let still = NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap();
        assert_eq!(still.handle, handle);
    }

    // Refusals (`OutOfFocus`, `InvalidStatus`, `AccessDenied`, `GeneralError`).
    for code in [
        response::OUT_OF_FOCUS,
        response::INVALID_STATUS,
        ResponseCode::ACCESS_DENIED.code(),
        ResponseCode::GENERAL_ERROR.code(),
    ] {
        let mut session = SimNikonSession::new(SimNikonConfig {
            capture_init_codes: vec![code],
            ..SimNikonConfig::default()
        });
        assert_eq!(
            NikonCamera::run(&mut session, fast_config(), async |cam| {
                cam.capture_still().await
            })
            .await,
            Err(NikonError::CaptureRefused {
                operation: "initiate_capture",
                code,
            })
        );
    }
}

#[tokio::test]
async fn capture_still_handles_init_hard_errors_and_wait_timeouts() {
    // `InitiateCaptureRecInSdram` hard error and `DeviceBusy` timeout.
    let mut session = SimNikonSession::new(SimNikonConfig {
        capture_init_codes: vec![ResponseCode::OPERATION_NOT_SUPPORTED.code()],
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        }))
    );

    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        capture_init_codes: vec![response::DEVICE_BUSY; 16],
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::CaptureTimeout)
    );
}

#[tokio::test]
async fn capture_still_handles_wait_and_event_failures() {
    reset_clock();
    let mut busy_wait_cfg = SimNikonConfig::default();
    busy_wait_cfg
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::DEVICE_READY);
    busy_wait_cfg.capture_event_delay = 16;
    let mut session = SimNikonSession::new(busy_wait_cfg).with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::CaptureTimeout)
    );

    // `DEVICE_READY` returns `DEVICE_BUSY` on call #2 (during capture wait) then timeout on #2..
    reset_clock();
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((
            op::DEVICE_READY,
            2,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: Vec::new(),
            },
        )),
        ..SimNikonConfig::default()
    });
    let still = NikonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);

    // `DEVICE_READY` hard error during capture wait.
    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::DEVICE_READY, 2, timeout.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(timeout.clone()))
    );

    // `GetEvent` failure and malformed `GetEvent` during pre-capture drain abort before shutter.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::GET_EVENT, timeout.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(timeout))
    );
    assert_eq!(count_ops(&session, op::INITIATE_CAPTURE_REC_IN_SDRAM), 0);

    let mut session = SimNikonSession::new(SimNikonConfig::default());
    session.push_raw_events(&[0x01]);
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::EventStreamMalformed(
            EventStreamError::TruncatedCount { available: 1 }
        ))
    );
    assert_eq!(count_ops(&session, op::INITIATE_CAPTURE_REC_IN_SDRAM), 0);

    // Empty still payload is rejected after SDRAM cleanup.
    let mut session = SimNikonSession::new(SimNikonConfig {
        still_bytes: Vec::new(),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::InvalidStill {
            reason: "empty still payload",
        })
    );
    assert_eq!(session.sdram_handles(), [0u32; 0]);
}

#[tokio::test]
async fn capture_still_handles_download_and_delete_failures() {
    // Oversized still rejected by `receive_bounded` (`GetObject`) still frees SDRAM best-effort.
    let mut session = SimNikonSession::new(SimNikonConfig {
        still_bytes: vec![0xFF; MAX_STILL_BYTES + 1],
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(SessionError::DataTooLarge {
            announced: MAX_STILL_BYTES + 1,
            limit: MAX_STILL_BYTES,
        }))
    );
    assert_eq!(session.sdram_handles(), [0u32; 0]);
    assert_eq!(count_ops(&session, op::DELETE_IMAGE_SDRAM), 1);

    // Transport loss during `GetObject` closes session and skips SDRAM deletion.
    let mut lost_on_get = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((
            op::GET_OBJECT,
            SessionError::Transport(crate::transport::TransportError::Disconnected),
        )),
        ..SimNikonConfig::default()
    });
    assert!(matches!(
        NikonCamera::run(&mut lost_on_get, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(SessionError::Transport(_)))
    ));
    assert_eq!(count_ops(&lost_on_get, op::DELETE_IMAGE_SDRAM), 0);

    // `DelImageSDRAM` response error keeps session open so `EndLiveView` still runs.
    let general = SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    };
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::DELETE_IMAGE_SDRAM, general.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(general.clone()))
    );
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 1);

    // When `DelImageSDRAM` is unsupported, `DeleteObject` failure is propagated cleanly.
    let mut del_obj_fail = SimNikonConfig {
        fail_operation: Some((op::DELETE_OBJECT, general)),
        ..SimNikonConfig::default()
    };
    del_obj_fail
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::DELETE_IMAGE_SDRAM);
    let mut session = SimNikonSession::new(del_obj_fail);
    assert!(matches!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(SessionError::Response { .. }))
    ));
    assert_eq!(count_ops(&session, op::DELETE_OBJECT), 1);

    // Neither `DelImageSDRAM` nor `DeleteObject` supported: still leaves SDRAM cleanup skipped.
    let mut no_del = SimNikonConfig::default();
    no_del
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::DELETE_IMAGE_SDRAM && c.0 != op::DELETE_OBJECT);
    let mut session = SimNikonSession::new(no_del);
    assert!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .is_ok()
    );
    assert_eq!(session.sdram_handles(), &[SDRAM_OBJECT_HANDLE]);
}

#[test]
fn simulator_debug_omits_raw_payloads() {
    let secret = [234, 131, 207, 197];
    let cfg = SimNikonConfig {
        live_view_raw: Some(secret.to_vec()),
        live_view_jpeg: secret.to_vec(),
        still_bytes: secret.to_vec(),
        device_info_override: Some(Ok(secret.to_vec())),
        ..Default::default()
    };
    let mut session = SimNikonSession::new(cfg.clone());
    session.push_raw_events(&secret);
    for shown in [format!("{cfg:?}"), format!("{session:?}")] {
        assert!(!shown.contains("234, 131, 207, 197"));
    }
}

#[tokio::test]
async fn sim_session_enforces_open_bounds_and_invalid_operations() {
    let mut session = SimNikonSession::new(SimNikonConfig::default());
    assert_eq!(session.get_device_info().await, Err(SessionError::NotOpen));
    assert_eq!(
        session.transaction(op::GET_EVENT, &[], None).await,
        Err(SessionError::NotOpen)
    );
    assert_eq!(session.poll_event().await, Err(SessionError::NotOpen));

    session.open().await.unwrap();
    assert_eq!(session.open().await, Err(SessionError::AlreadyOpen));
    assert_eq!(session.poll_event().await, Ok(None));
    assert!(
        session
            .transaction_within(Duration::from_secs(1), op::GET_EVENT, &[], None)
            .await
            .is_ok()
    );
    assert_eq!(
        session.poll_event_within(Duration::from_millis(1)).await,
        Ok(None)
    );

    // Bounded receive enforcement.
    assert_eq!(
        session.receive_bounded(op::GET_EVENT, &[], 0).await,
        Err(SessionError::BoundedReceiveUnsupported)
    );
    assert_eq!(
        session.receive_bounded(op::GET_LIVE_VIEW_IMG, &[], 0).await,
        Err(SessionError::Response {
            code: response::NOT_LIVE_VIEW,
            params: Vec::new(),
        })
    );
    session
        .transaction(op::START_LIVE_VIEW, &[], None)
        .await
        .unwrap();
    assert_eq!(
        session
            .receive_bounded(op::GET_LIVE_VIEW_IMG, &[], 10)
            .await,
        Err(SessionError::DataTooLarge {
            announced: 394,
            limit: 10,
        })
    );

    // Unknown property, unknown handle, unknown opcode.
    assert_eq!(
        session
            .transaction(
                op::GET_DEVICE_PROP_VALUE,
                &[u32::from(DevicePropCode(0xD999).0)],
                None
            )
            .await,
        Err(SessionError::Response {
            code: ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .receive_bounded(op::GET_OBJECT, &[0x1234], 1024)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_OBJECT_HANDLE.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .transaction(op::DELETE_IMAGE_SDRAM, &[0x1234], None)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_OBJECT_HANDLE.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session.transaction(0x9999, &[], None).await,
        Err(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn sim_session_handles_device_ready_and_missing_battery_errors() {
    // `DEVICE_READY` retry exhaustion directly in `wait_device_ready`.
    reset_clock();
    let mut busy_forever = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((
            op::DEVICE_READY,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: Vec::new(),
            },
        )),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    busy_forever.open().await.unwrap();
    assert_eq!(
        NikonCamera::run(
            &mut SimNikonSession::new(SimNikonConfig {
                device_ready_codes: vec![response::DEVICE_BUSY; 16],
                ..SimNikonConfig::default()
            })
            .with_clock(stepping_clock),
            fast_config(),
            noop_body
        )
        .await,
        Err(NikonError::LiveViewNotReady)
    );
    assert_eq!(busy_forever.commands(), []);
    busy_forever.close().await.unwrap();

    // Malformed `LIVE_VIEW_PROHIBIT` and `BATTERY_LEVEL` payloads return `NikonError::Codec`.
    let mut bad_prohibit = SimNikonSession::new(SimNikonConfig::default());
    bad_prohibit.push_raw_prop(prop::LIVE_VIEW_PROHIBIT, &[0x01, 0x02]);
    assert!(matches!(
        NikonCamera::run(&mut bad_prohibit, fast_config(), noop_body).await,
        Err(NikonError::Codec(_))
    ));

    let mut bad_battery_connect = SimNikonSession::new(SimNikonConfig::default());
    bad_battery_connect.push_raw_prop(prop::BATTERY_LEVEL, &[]);
    assert!(matches!(
        NikonCamera::run(&mut bad_battery_connect, fast_config(), noop_body).await,
        Err(NikonError::Codec(_))
    ));

    let mut bad_battery_refresh = SimNikonSession::new(SimNikonConfig::default());
    assert!(matches!(
        NikonCamera::run(&mut bad_battery_refresh, fast_config(), async |cam| {
            cam.session_mut().push_raw_prop(prop::BATTERY_LEVEL, &[]);
            cam.refresh_battery_level().await
        })
        .await,
        Err(NikonError::Codec(_))
    ));

    // `ObjectAddedInSdram` takes priority over `CaptureCompleteRecInSdram` / `ObjectAdded` in the
    // same `GetEvent` batch.
    assert_eq!(
        super::camera::extract_sdram_handle(&[
            NikonEvent::CaptureCompleteRecInSdram { param: 0 },
            NikonEvent::ObjectAdded {
                handle: 0x0000_0042
            },
            NikonEvent::ObjectAddedInSdram {
                handle: 0x0000_0099
            },
        ]),
        Some(0x0000_0099)
    );
    assert_eq!(
        super::camera::extract_sdram_handle(&[
            NikonEvent::CaptureCompleteRecInSdram { param: 0 },
            NikonEvent::ObjectAdded {
                handle: 0x0000_0042
            },
        ]),
        Some(0x0000_0042)
    );

    // `BATTERY_LEVEL` property read when `battery_level` is `None` returns unsupported.
    let mut no_battery = SimNikonSession::new(SimNikonConfig {
        battery_level: None,
        ..SimNikonConfig::default()
    });
    no_battery.open().await.unwrap();
    assert_eq!(
        no_battery
            .transaction(
                op::GET_DEVICE_PROP_VALUE,
                &[u32::from(prop::BATTERY_LEVEL.0)],
                None
            )
            .await,
        Err(SessionError::Response {
            code: ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );
    no_battery.close().await.unwrap();
}

fn nikon_run_flag_body(
    cam: &mut NikonCamera<&mut SimNikonSession>, fail: bool,
) -> Result<u32, NikonError> {
    let _ = cam.device_info();
    if fail {
        Err(NikonError::Unsupported)
    } else {
        Ok(7)
    }
}

#[tokio::test]
async fn run_covers_connect_err_body_ok_and_body_err_with_one_body_type() {
    let mut bad_cfg = SimNikonConfig::default();
    bad_cfg.device_info.vendor_extension_id = 1;
    let outcomes = [
        (bad_cfg, false, Err(NikonError::Unsupported)),
        (SimNikonConfig::default(), false, Ok(7)),
        (
            SimNikonConfig::default(),
            true,
            Err(NikonError::Unsupported),
        ),
    ];
    for (cfg, fail, expected) in outcomes {
        let mut session = SimNikonSession::new(cfg);
        assert_eq!(
            NikonCamera::run(&mut session, fast_config(), async |cam| {
                nikon_run_flag_body(cam, fail)
            })
            .await,
            expected
        );
    }
}

#[tokio::test]
async fn capture_still_with_format_queries_object_info_and_handles_fallbacks() {
    // Advertised `GetObjectInfo` returns camera-reported format before SDRAM deletion.
    let mut session = SimNikonSession::new(SimNikonConfig {
        object_format: Some(0xB101),
        still_bytes: vec![0x01, 0x02, 0x03],
        ..SimNikonConfig::default()
    });
    let (still, fmt) = NikonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still_with_format().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);
    assert_eq!(fmt, Some(0xB101));
    assert_eq!(count_ops(&session, op::GET_OBJECT_INFO), 1);
    assert_eq!(count_ops(&session, op::DELETE_IMAGE_SDRAM), 1);
    let info_pos = session
        .commands()
        .iter()
        .position(|c| c.operation == op::GET_OBJECT_INFO)
        .unwrap();
    let obj_pos = session
        .commands()
        .iter()
        .position(|c| c.operation == op::GET_OBJECT)
        .unwrap();
    assert!(info_pos < obj_pos);

    // Absent `GetObjectInfo` skips the query and returns `None`.
    let mut no_info = SimNikonConfig::default();
    no_info
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::GET_OBJECT_INFO);
    let mut session = SimNikonSession::new(no_info);
    let (_, fmt) = NikonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still_with_format().await
    })
    .await
    .unwrap();
    assert_eq!(fmt, None);
    assert_eq!(count_ops(&session, op::GET_OBJECT_INFO), 0);

    // `OperationNotSupported` and `InvalidObjectHandle` from `GetObjectInfo` return `Ok(None)`.
    for code in [
        ResponseCode::OPERATION_NOT_SUPPORTED.code(),
        ResponseCode::INVALID_OBJECT_HANDLE.code(),
    ] {
        let mut session = SimNikonSession::new(SimNikonConfig {
            fail_operation: Some((
                op::GET_OBJECT_INFO,
                SessionError::Response {
                    code,
                    params: Vec::new(),
                },
            )),
            ..SimNikonConfig::default()
        });
        let (_, fmt) = NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still_with_format().await
        })
        .await
        .unwrap();
        assert_eq!(fmt, None);
        assert_eq!(count_ops(&session, op::DELETE_IMAGE_SDRAM), 1);
    }
}

#[tokio::test]
async fn capture_still_with_format_cleans_sdram_on_object_info_errors() {
    // Malformed `ObjectInfo` returns `Codec`, skips `GetObject`, and frees SDRAM.
    let mut session = SimNikonSession::new(SimNikonConfig {
        raw_object_info: Some(vec![0x01, 0x02]),
        ..SimNikonConfig::default()
    });
    assert!(matches!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still_with_format().await
        })
        .await,
        Err(NikonError::Codec(_))
    ));
    assert_eq!(count_ops(&session, op::GET_OBJECT), 0);
    assert_eq!(session.sdram_handles(), [0u32; 0]);

    // Transport loss during `GetObjectInfo` closes session and skips SDRAM deletion.
    let mut session = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((
            op::GET_OBJECT_INFO,
            SessionError::Transport(TransportError::Disconnected),
        )),
        ..SimNikonConfig::default()
    });
    assert!(matches!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still_with_format().await
        })
        .await,
        Err(NikonError::Session(SessionError::Transport(_)))
    ));
    assert_eq!(count_ops(&session, op::DELETE_IMAGE_SDRAM), 0);

    // Oversized `GetObjectInfo` is rejected by `receive_bounded` and frees SDRAM.
    let mut session = SimNikonSession::new(SimNikonConfig {
        raw_object_info: Some(vec![0u8; 65 * 1024]),
        ..SimNikonConfig::default()
    });
    assert!(matches!(
        NikonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still_with_format().await
        })
        .await,
        Err(NikonError::Session(SessionError::DataTooLarge { .. }))
    ));
    assert_eq!(count_ops(&session, op::GET_OBJECT), 0);
    assert_eq!(session.sdram_handles(), [0u32; 0]);

    // Direct `GetObjectInfo` on an unknown SDRAM handle returns `InvalidObjectHandle`.
    let mut session = SimNikonSession::new(SimNikonConfig::default());
    session.open().await.unwrap();
    assert_eq!(
        session
            .receive_bounded(op::GET_OBJECT_INFO, &[0x1234], 1024)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_OBJECT_HANDLE.code(),
            params: Vec::new(),
        })
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn capture_still_drains_stale_events_and_enforces_drain_budget() {
    // Stale queued `ObjectAddedInSDRAM` and `CaptureCompleteRecInSdram` events are drained before
    // `InitiateCaptureRecInSdram` so the fresh post-capture handle is downloaded cleanly.
    let fresh_handle = 0x0002_0002;
    let mut session = SimNikonSession::new(SimNikonConfig {
        capture_handle: fresh_handle,
        ..SimNikonConfig::default()
    });
    session.push_event(event::OBJECT_ADDED_IN_SDRAM, 0xDEAD_0001);
    session.push_event(event::CAPTURE_COMPLETE_REC_IN_SDRAM, 0);
    let still = NikonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, fresh_handle);
    let first_event_pos = session
        .commands()
        .iter()
        .position(|c| c.operation == op::GET_EVENT)
        .unwrap();
    let init_pos = session
        .commands()
        .iter()
        .position(|c| c.operation == op::INITIATE_CAPTURE_REC_IN_SDRAM)
        .unwrap();
    assert!(first_event_pos < init_pos);

    // Exhausted `capture_timeout` fails pre-capture drain with `CaptureTimeout` before shutter.
    let mut expired = SimNikonSession::new(SimNikonConfig::default());
    let zero_cap_cfg = NikonConfig::new(Duration::ZERO, Duration::from_millis(50), Duration::ZERO);
    assert_eq!(
        NikonCamera::run(&mut expired, zero_cap_cfg, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::CaptureTimeout)
    );
    assert_eq!(count_ops(&expired, op::GET_EVENT), 0);
    assert_eq!(count_ops(&expired, op::INITIATE_CAPTURE_REC_IN_SDRAM), 0);

    // Post-capture `GetEvent` failure propagates from `wait_for_sdram_handle`.
    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut wait_event_err = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_EVENT, 2, timeout.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut wait_event_err, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(timeout))
    );
    assert_eq!(
        count_ops(&wait_event_err, op::INITIATE_CAPTURE_REC_IN_SDRAM),
        1
    );

    // Handle `0` resolves to `SDRAM_OBJECT_HANDLE`, and unrelated events are ignored.
    assert_eq!(
        super::camera::extract_sdram_handle(&[NikonEvent::ObjectAddedInSdram { handle: 0 }]),
        Some(SDRAM_OBJECT_HANDLE)
    );
    assert_eq!(
        super::camera::extract_sdram_handle(&[NikonEvent::ObjectAdded { handle: 0 }]),
        Some(SDRAM_OBJECT_HANDLE)
    );
    assert_eq!(
        super::camera::extract_sdram_handle(&[
            NikonEvent::PropertyChanged {
                code: prop::BATTERY_LEVEL,
            },
            NikonEvent::CaptureComplete { transaction_id: 1 },
        ]),
        None
    );
}

#[tokio::test]
async fn fetch_live_view_frame_and_next_live_view_arc_cover_ok_and_errors() {
    let expected = SimNikonConfig::default().live_view_jpeg;

    let mut ok_session = SimNikonSession::new(SimNikonConfig {
        warm_up_codes: vec![response::NOT_LIVE_VIEW],
        ..SimNikonConfig::default()
    });
    let (arc_frame, vec_frame) = NikonCamera::run(&mut ok_session, fast_config(), async |cam| {
        let arc_frame = cam.next_live_view_arc().await.unwrap();
        let vec_frame = cam.fetch_live_view_frame().await.unwrap();
        Ok((arc_frame, vec_frame))
    })
    .await
    .unwrap();
    assert_eq!(&*arc_frame, expected.as_slice());
    assert_eq!(vec_frame, expected);

    let mut raw_err_session = SimNikonSession::new(SimNikonConfig {
        warm_up_codes: vec![ResponseCode::OPERATION_NOT_SUPPORTED.code()],
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut raw_err_session, fast_config(), async |cam| {
            cam.next_live_view_arc().await
        })
        .await,
        Err(NikonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        }))
    );

    let mut decode_err_session = SimNikonSession::new(SimNikonConfig {
        live_view_raw: Some(vec![0x00, 0x01, 0x02, 0x03]),
        ..SimNikonConfig::default()
    });
    NikonCamera::run(&mut decode_err_session, fast_config(), async |cam| {
        assert_eq!(
            cam.fetch_live_view_frame().await,
            Err(NikonError::InvalidFrame(LiveViewError::MissingSoi))
        );
        assert_eq!(
            cam.next_live_view_arc().await,
            Err(NikonError::InvalidFrame(LiveViewError::MissingSoi))
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn device_busy_recovers_and_bounds_live_view_prohibit() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };

    let mut prohibit_recover = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 1, busy())),
        ..SimNikonConfig::default()
    });
    NikonCamera::run(&mut prohibit_recover, fast_config(), async |cam| {
        assert_eq!(cam.live_view_prohibit(), Some(0));
        assert_eq!(cam.battery_level(), Some(100));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count_ops(&prohibit_recover, op::GET_DEVICE_PROP_VALUE), 3);

    reset_clock();
    let mut prohibit_timeout = SimNikonSession::new(SimNikonConfig {
        fail_param: Some((
            op::GET_DEVICE_PROP_VALUE,
            u32::from(prop::LIVE_VIEW_PROHIBIT.0),
            busy(),
        )),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut prohibit_timeout, fast_config(), noop_body).await,
        Err(NikonError::LiveViewNotReady)
    );

    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut prohibit_transport = SimNikonSession::new(SimNikonConfig {
        fail_param: Some((
            op::GET_DEVICE_PROP_VALUE,
            u32::from(prop::LIVE_VIEW_PROHIBIT.0),
            timeout.clone(),
        )),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut prohibit_transport, fast_config(), noop_body).await,
        Err(NikonError::Session(timeout))
    );
}

#[tokio::test]
async fn device_busy_recovers_and_bounds_battery_reads() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };

    let mut batt_connect_recover = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 2, busy())),
        ..SimNikonConfig::default()
    });
    NikonCamera::run(&mut batt_connect_recover, fast_config(), async |cam| {
        assert_eq!(cam.battery_level(), Some(100));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        count_ops(&batt_connect_recover, op::GET_DEVICE_PROP_VALUE),
        3
    );

    let mut batt_refresh_recover = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 3, busy())),
        ..SimNikonConfig::default()
    });
    NikonCamera::run(&mut batt_refresh_recover, fast_config(), async |cam| {
        assert_eq!(cam.refresh_battery_level().await, Ok(Some(100)));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        count_ops(&batt_refresh_recover, op::GET_DEVICE_PROP_VALUE),
        4
    );

    reset_clock();
    let busy_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![7],
    };
    let mut batt_connect_busy = SimNikonSession::new(SimNikonConfig {
        fail_param: Some((
            op::GET_DEVICE_PROP_VALUE,
            u32::from(prop::BATTERY_LEVEL.0),
            busy_param.clone(),
        )),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut batt_connect_busy, fast_config(), noop_body).await,
        Err(NikonError::Session(busy_param.clone()))
    );

    reset_clock();
    let mut batt_refresh_busy =
        SimNikonSession::new(SimNikonConfig::default()).with_clock(stepping_clock);
    let err = NikonCamera::run(&mut batt_refresh_busy, fast_config(), async |cam| {
        cam.session_mut()
            .set_fail_operation(Some((op::GET_DEVICE_PROP_VALUE, busy_param.clone())));
        cam.refresh_battery_level().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, NikonError::Session(busy_param));
}

#[tokio::test]
async fn device_busy_recovers_on_sdram_wait_get_event() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut sdram_event_busy = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_EVENT, 2, busy)),
        ..SimNikonConfig::default()
    });
    let still = NikonCamera::run(&mut sdram_event_busy, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);
    assert_eq!(count_ops(&sdram_event_busy, op::GET_EVENT), 3);

    let general = SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    };
    let mut sdram_event_general = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_EVENT, 2, general.clone())),
        ..SimNikonConfig::default()
    });
    assert_eq!(
        NikonCamera::run(&mut sdram_event_general, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(NikonError::Session(general))
    );
}

#[tokio::test]
async fn poll_telemetry_retries_transient_busy_and_preserves_exhaustion() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };

    let mut telemetry_batt_busy = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 3, busy())),
        ..SimNikonConfig::default()
    });
    telemetry_batt_busy.push_event(
        event::DEVICE_PROP_CHANGED,
        u32::from(prop::APPLICATION_MODE.0),
    );
    NikonCamera::run(&mut telemetry_batt_busy, fast_config(), async |cam| {
        let batch = cam.poll_telemetry().await.unwrap();
        assert_eq!(
            batch.events,
            vec![NikonEvent::PropertyChanged {
                code: prop::APPLICATION_MODE,
            }]
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        count_ops(&telemetry_batt_busy, op::GET_DEVICE_PROP_VALUE),
        4
    );
    assert_eq!(count_ops(&telemetry_batt_busy, op::GET_EVENT), 1);

    let mut telemetry_event_busy = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_EVENT, 1, busy())),
        ..SimNikonConfig::default()
    });
    telemetry_event_busy.push_event(
        event::DEVICE_PROP_CHANGED,
        u32::from(prop::APPLICATION_MODE.0),
    );
    NikonCamera::run(&mut telemetry_event_busy, fast_config(), async |cam| {
        let batch = cam.poll_telemetry().await.unwrap();
        assert_eq!(
            batch.events,
            vec![NikonEvent::PropertyChanged {
                code: prop::APPLICATION_MODE,
            }]
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count_ops(&telemetry_event_busy, op::GET_EVENT), 2);

    reset_clock();
    let busy_event_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![9],
    };
    let mut telemetry_event_timeout = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::GET_EVENT, busy_event_param.clone())),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut telemetry_event_timeout, fast_config(), async |cam| {
            cam.poll_telemetry().await
        })
        .await,
        Err(NikonError::Session(busy_event_param))
    );
}

#[tokio::test]
async fn poll_telemetry_shares_budget_and_attempts_event_at_deadline() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let busy_event_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![9],
    };

    // Baseline `GET_EVENT` exhaustion (`40 ms` budget, no battery busy) makes 2 event attempts.
    reset_clock();
    let cfg_40 = NikonConfig::new(
        Duration::ZERO,
        Duration::from_millis(40),
        Duration::from_millis(50),
    );
    let mut baseline = SimNikonSession::new(SimNikonConfig {
        fail_operation: Some((op::GET_EVENT, busy_event_param.clone())),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut baseline, cfg_40.clone(), async |cam| {
            cam.poll_telemetry().await
        })
        .await,
        Err(NikonError::Session(busy_event_param.clone()))
    );
    assert_eq!(count_ops(&baseline, op::GET_EVENT), 2);

    // Shared-budget deduction: 1 battery `DEVICE_BUSY` retry consumes part of the `40 ms` budget,
    // leaving 1 `GET_EVENT` attempt instead of 2 while preserving the real `DEVICE_BUSY` params.
    reset_clock();
    let mut shared = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 3, busy())),
        fail_operation: Some((op::GET_EVENT, busy_event_param.clone())),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    assert_eq!(
        NikonCamera::run(&mut shared, cfg_40, async |cam| cam.poll_telemetry().await).await,
        Err(NikonError::Session(busy_event_param))
    );
    assert_eq!(count_ops(&shared, op::GET_DEVICE_PROP_VALUE), 4);
    assert_eq!(count_ops(&shared, op::GET_EVENT), 1);

    // Aged `started` already at/past the `25 ms` deadline after 1 battery retry still attempts
    // `GET_EVENT` once and drains queued events rather than fabricating `DEVICE_BUSY`.
    reset_clock();
    let cfg_25 = NikonConfig::new(
        Duration::ZERO,
        Duration::from_millis(25),
        Duration::from_millis(50),
    );
    let mut at_deadline = SimNikonSession::new(SimNikonConfig {
        fail_nth: Some((op::GET_DEVICE_PROP_VALUE, 3, busy())),
        ..SimNikonConfig::default()
    })
    .with_clock(stepping_clock);
    at_deadline.push_event(
        event::DEVICE_PROP_CHANGED,
        u32::from(prop::APPLICATION_MODE.0),
    );
    NikonCamera::run(&mut at_deadline, cfg_25, async |cam| {
        let batch = cam.poll_telemetry().await.unwrap();
        assert_eq!(
            batch.events,
            vec![NikonEvent::PropertyChanged {
                code: prop::APPLICATION_MODE,
            }]
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(count_ops(&at_deadline, op::GET_DEVICE_PROP_VALUE), 4);
    assert_eq!(count_ops(&at_deadline, op::GET_EVENT), 1);
}

#[tokio::test]
async fn connect_with_zero_live_view_timeout_skips_change_camera_mode_and_teardown() {
    let mut session = SimNikonSession::new(SimNikonConfig::default());
    let zero_cfg = NikonConfig::new(Duration::ZERO, Duration::ZERO, Duration::from_millis(50));
    assert_eq!(
        NikonCamera::run(&mut session, zero_cfg, noop_body).await,
        Err(NikonError::LiveViewNotReady)
    );
    assert_eq!(count_ops(&session, op::CHANGE_CAMERA_MODE), 0);
    assert_eq!(count_ops(&session, op::START_LIVE_VIEW), 0);
    assert_eq!(count_ops(&session, op::END_LIVE_VIEW), 0);
    assert_eq!(session.close_count(), 1);
}
