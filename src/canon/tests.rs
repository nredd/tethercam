//! End-to-end tests for the Canon EOS PTP driver against [`SimCanonSession`].
//!
//! References:
//! - `docs/architecture.md`

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::sim::{SimCanonConfig, SimCanonSession, encode_segment};
use super::*;
use crate::ptp::session::{PtpSession, SessionError};
use crate::ptp::{CodecError, DevicePropCode, OperationCode, ResponseCode};
use crate::transport::TransportError;

thread_local! {
    static TEST_TICKS_MS: Cell<u64> = const { Cell::new(0) };
    static MANUAL_CLOCK_MS: Cell<u64> = const { Cell::new(0) };
}

fn reset_clock() {
    TEST_TICKS_MS.with(|ticks| ticks.set(0));
}

fn set_manual_clock_ms(ms: u64) {
    MANUAL_CLOCK_MS.with(|clock| clock.set(ms));
}

fn manual_clock() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    MANUAL_CLOCK_MS
        .with(|clock| *BASE.get_or_init(Instant::now) + Duration::from_millis(clock.get()))
}

fn stepping_clock() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    TEST_TICKS_MS.with(|ticks| {
        let value = ticks.get();
        ticks.set(value + 10);
        *BASE.get_or_init(Instant::now) + Duration::from_millis(value)
    })
}

fn fast_config() -> CanonConfig {
    CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(50))
}

/// Shared no-op body for handshake-failure tests (and exercised in a succeeding test so its
/// single region stays 100% covered).
async fn noop_body<S: PtpSession>(_cam: &mut CanonCamera<&mut S>) -> Result<(), CanonError> {
    Ok(())
}

#[test]
fn default_config_has_expected_budgets() {
    let cfg = CanonConfig::default();
    assert_eq!(cfg.poll_interval, Duration::from_millis(50));
    assert_eq!(cfg.live_view_timeout, Duration::from_secs(5));
    assert_eq!(cfg.capture_timeout, Duration::from_secs(15));
    assert!(!cfg.allow_mtp_alias);
    assert_eq!(VENDOR_ID, 0x04A9);
}

/// `(operation, params)` of every command the simulator received.
fn ops(session: &SimCanonSession) -> Vec<(u16, Vec<u32>)> {
    session
        .commands()
        .iter()
        .map(|cmd| (cmd.operation, cmd.params.clone()))
        .collect()
}

fn count_ops(session: &SimCanonSession, operation: u16) -> usize {
    session
        .commands()
        .iter()
        .filter(|cmd| cmd.operation == operation)
        .count()
}

#[tokio::test]
async fn latest_evf_change_controls_writes() {
    for restore in [false, true] {
        let mut session = SimCanonSession::new(SimCanonConfig::default());
        session.push_property_raw(prop::EVF_MODE, &[0]);
        session.push_property_raw(prop::EVF_OUTPUT_DEVICE, &[0; 3]);
        if restore {
            session.push_property_changed(prop::EVF_MODE, 0);
            session.push_property_changed(prop::EVF_OUTPUT_DEVICE, 0);
        }
        CanonCamera::run(&mut session, fast_config(), async |cam| {
            assert_eq!(cam.evf_mode(), restore.then_some(1));
            assert_eq!(cam.evf_output(), restore.then_some(evf_output::PC));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX),
            usize::from(restore) * 3
        );
    }
}

#[tokio::test]
async fn reopen_reports_current_evf_state() {
    for lose_session in [false, true] {
        let mut cfg = SimCanonConfig::default();
        if lose_session {
            cfg.fail_operation = Some((
                op::GET_VIEWFINDER_DATA,
                SessionError::Transport(TransportError::Disconnected),
            ));
        }
        let mut session = SimCanonSession::new(cfg);
        let first = CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.fetch_live_view_frame().await
        })
        .await;
        assert_eq!(
            count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX),
            if lose_session { 2 } else { 3 }
        );
        assert_eq!(first.is_err(), lose_session);
        let before = count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX);
        CanonCamera::run(&mut session, fast_config(), noop_body)
            .await
            .unwrap();
        assert_eq!(
            count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX) - before,
            if lose_session { 0 } else { 2 }
        );
    }
}

#[tokio::test]
async fn simulator_checks_raw_and_segmented_receive_lengths() {
    for raw in [None, Some(vec![0; 35])] {
        let mut session = SimCanonSession::new(SimCanonConfig {
            initial_evf_output: Some(evf_output::PC),
            live_view_raw: raw,
            live_view_jpeg: vec![0; 4],
            ..Default::default()
        });
        session.open().await.unwrap();
        assert_eq!(
            session.receive_bounded(op::GET_EVENT_DATA, &[], 0).await,
            Err(SessionError::BoundedReceiveUnsupported)
        );
        assert_eq!(
            session
                .receive_bounded(op::GET_VIEWFINDER_DATA, &[], 34)
                .await,
            Err(SessionError::DataTooLarge {
                announced: 35,
                limit: 34
            })
        );
        assert_eq!(
            session
                .receive_bounded(op::GET_VIEWFINDER_DATA, &[], 35)
                .await
                .unwrap()
                .data
                .len(),
            35
        );
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn internal_drain_errors_still_clean_up() {
    let mut malformed = SimCanonSession::new(SimCanonConfig::default());
    malformed.push_raw_events(&3u32.to_le_bytes());
    assert_eq!(
        CanonCamera::run(&mut malformed, fast_config(), noop_body).await,
        Err(CanonError::EventDrainMalformed(
            EventStreamError::InvalidRecordSize { size: 3 }
        ))
    );
    assert_eq!(malformed.event_mode(), 0);
    assert_eq!(malformed.remote_mode(), 1);
    assert_eq!(malformed.close_count(), 1);

    let mut teardown = SimCanonSession::new(SimCanonConfig::default());
    teardown.push_raw_events(&3u32.to_le_bytes());
    teardown.hold_events_until_live_view();
    assert_eq!(
        CanonCamera::run(&mut teardown, fast_config(), noop_body).await,
        Err(CanonError::EventDrainMalformed(
            EventStreamError::InvalidRecordSize { size: 3 }
        ))
    );
    assert_eq!(teardown.evf_output(), evf_output::OFF);
    assert_eq!(teardown.remote_mode(), 1);
    assert_eq!(teardown.event_mode(), 0);
    assert_eq!(teardown.close_count(), 1);

    let mut exhausted = SimCanonSession::new(SimCanonConfig::default());
    exhausted.repeat_events();
    assert_eq!(
        CanonCamera::run(&mut exhausted, fast_config(), noop_body).await,
        Err(CanonError::EventDrainExhausted { limit: 32 })
    );
    assert_eq!(count_ops(&exhausted, op::GET_EVENT_DATA), 64);
    assert_eq!(exhausted.remote_mode(), 1);
    assert_eq!(exhausted.event_mode(), 0);
    assert_eq!(exhausted.close_count(), 1);
}

#[tokio::test]
async fn run_connects_streams_live_view_pumps_events_and_cleans_up() {
    let sim_cfg = SimCanonConfig {
        warm_up_codes: vec![response::EVF_NOT_READY, response::DEVICE_BUSY],
        ..SimCanonConfig::default()
    };
    let expected_jpeg = sim_cfg.live_view_jpeg.clone();
    let serial = sim_cfg.device_info.serial_number.clone();
    let mut session = SimCanonSession::new(sim_cfg);

    let frame = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.device_info().manufacturer, "Canon Inc.");
        assert_eq!(cam.device_info().model, "EOS Simulated");
        assert_eq!(cam.evf_mode(), Some(1));
        assert_eq!(cam.evf_output(), Some(evf_output::PC));
        // The initial property dump was drained by the handshake.
        assert_eq!(cam.battery_level(), Some(battery::FULL));
        let shown = format!("{cam:?}");
        assert!(!shown.contains("SimCanonSession"));
        assert!(!shown.contains("255, 216, 255, 219"));
        assert!(!shown.contains(&serial), "{shown}");

        assert_eq!(cam.pump_events().await.unwrap(), EventBatch::default());

        cam.next_live_view_frame().await
    })
    .await
    .unwrap();

    assert_eq!(frame, expected_jpeg);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);
    // Teardown reset the camera: remote mode toggled 0 -> 1, event mode off, EVF output off.
    assert_eq!(session.remote_mode(), 1);
    assert_eq!(session.event_mode(), 0);
    assert_eq!(session.evf_mode(), 1);
    assert_eq!(session.evf_output(), evf_output::OFF);
    let live_view = (op::GET_VIEWFINDER_DATA, vec![0x0020_0000, 0, 0]);
    assert_eq!(
        ops(&session),
        vec![
            (op::SET_REMOTE_MODE, vec![1]),
            (op::SET_EVENT_MODE, vec![1]),
            (op::GET_EVENT_DATA, vec![]),
            (op::GET_EVENT_DATA, vec![]),
            (op::SET_DEVICE_PROP_VALUE_EX, vec![]),
            (op::SET_DEVICE_PROP_VALUE_EX, vec![]),
            (op::GET_EVENT_DATA, vec![]),
            live_view.clone(),
            live_view.clone(),
            live_view,
            (op::SET_DEVICE_PROP_VALUE_EX, vec![]),
            (op::GET_EVENT_DATA, vec![]),
            (op::SET_REMOTE_MODE, vec![0]),
            (op::SET_REMOTE_MODE, vec![1]),
            (op::SET_EVENT_MODE, vec![0]),
        ]
    );

    // Also run without a battery report and a no-op body.
    let mut no_battery = SimCanonSession::new(SimCanonConfig {
        battery_level: None,
        ..SimCanonConfig::default()
    });
    CanonCamera::run(&mut no_battery, fast_config(), async |cam| {
        assert_eq!(cam.battery_level(), None);
        Ok(())
    })
    .await
    .unwrap();
    CanonCamera::run(&mut no_battery, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(no_battery.close_count(), 2);
}

/// Runs a no-op body against a body reporting `mode` / `output` initially, returning the
/// simulator and the `(evf_mode, evf_output)` the body observed.
async fn handshake_with(
    mode: Option<u16>, output: Option<u32>,
) -> (SimCanonSession, (Option<u16>, Option<u32>)) {
    let mut session = SimCanonSession::new(SimCanonConfig {
        initial_evf_mode: mode,
        initial_evf_output: output,
        ..SimCanonConfig::default()
    });
    let seen = CanonCamera::run(&mut session, fast_config(), async |cam| {
        Ok((cam.evf_mode(), cam.evf_output()))
    })
    .await
    .unwrap();
    (session, seen)
}

#[tokio::test]
async fn handshake_sets_evf_only_when_libgphoto2_would() {
    // Neither property reported: nothing to set, nothing to undo.
    let (session, seen) = handshake_with(None, None).await;
    assert_eq!(seen, (None, None));
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX), 0);
    // Retried waiting for `EVFOutputDevice` with a drain between each pause.
    assert_eq!(count_ops(&session, op::GET_EVENT_DATA), 2 + 9 + 1);

    // Already on, and PC (or PC plus another bit) already selected: leave both alone.
    for output in [evf_output::PC, evf_output::PC | evf_output::TFT, 0x8] {
        let (session, seen) = handshake_with(Some(1), Some(output)).await;
        assert_eq!(seen, (Some(1), Some(output)));
        assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX), 0);
        assert_eq!(session.evf_output(), output);
    }

    // Mode off and output TFT: set both, then switch the output off in teardown.
    let (session, seen) = handshake_with(Some(0), Some(evf_output::TFT)).await;
    assert_eq!(seen, (Some(1), Some(evf_output::PC)));
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX), 3);
    assert_eq!(session.evf_mode(), 1);
    assert_eq!(session.evf_output(), evf_output::OFF);

    // Mode already on, output off: only the output is touched.
    let (session, seen) = handshake_with(Some(1), Some(evf_output::OFF)).await;
    assert_eq!(seen, (Some(1), Some(evf_output::PC)));
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX), 2);

    // Mode not reported: never written, output still set.
    let (session, seen) = handshake_with(None, Some(evf_output::OFF)).await;
    assert_eq!(seen, (None, Some(evf_output::PC)));
    assert_eq!(session.evf_mode(), 0);
    assert_eq!(count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX), 2);
}

#[tokio::test]
async fn live_view_accepts_pc_output_with_other_bits() {
    let mut session = SimCanonSession::new(SimCanonConfig {
        initial_evf_mode: Some(1),
        initial_evf_output: Some(evf_output::PC | evf_output::TFT),
        ..SimCanonConfig::default()
    });
    let expected = SimCanonConfig::default().live_view_jpeg;
    let frame = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap();
    assert_eq!(frame, expected);
}

#[tokio::test]
async fn handshake_tolerates_device_busy_setting_evf_mode_in_movie_mode() {
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_prop: Some((
            prop::EVF_MODE,
            1,
            SessionError::Response {
                code: response::DEVICE_BUSY,
                params: Vec::new(),
            },
        )),
        ..SimCanonConfig::default()
    });
    let seen = CanonCamera::run(&mut session, fast_config(), async |cam| {
        Ok((cam.evf_mode(), cam.evf_output()))
    })
    .await
    .unwrap();
    // Mode stays as reported, but live view output was still enabled.
    assert_eq!(seen, (Some(0), Some(evf_output::PC)));
}

#[tokio::test]
async fn handshake_retries_until_the_initial_dump_arrives() {
    let mut session = SimCanonSession::new(SimCanonConfig {
        initial_dump_delay: 3,
        ..SimCanonConfig::default()
    });
    let seen = CanonCamera::run(&mut session, fast_config(), async |cam| {
        Ok((cam.battery_level(), cam.evf_output()))
    })
    .await
    .unwrap();
    assert_eq!(seen, (Some(battery::FULL), Some(evf_output::PC)));

    // A dump that never comes within the retry budget leaves the state unknown.
    let (_, seen) = {
        let mut session = SimCanonSession::new(SimCanonConfig {
            initial_dump_delay: 50,
            ..SimCanonConfig::default()
        });
        let seen = CanonCamera::run(&mut session, fast_config(), async |cam| {
            Ok((cam.evf_mode(), cam.evf_output()))
        })
        .await
        .unwrap();
        (session, seen)
    };
    assert_eq!(seen, (None, None));
}

#[tokio::test]
async fn teardown_is_best_effort_and_reports_the_first_failure() {
    let fail = |op_code, mode| SimCanonConfig {
        fail_param: Some((
            op_code,
            mode,
            SessionError::Response {
                code: ResponseCode::GENERAL_ERROR.code(),
                params: Vec::new(),
            },
        )),
        ..SimCanonConfig::default()
    };
    let general = CanonError::Session(SessionError::Response {
        code: ResponseCode::GENERAL_ERROR.code(),
        params: Vec::new(),
    });

    // `SetRemoteMode(0)` fails: the display re-enable and `SetEventMode(0)` still run.
    let mut session = SimCanonSession::new(fail(op::SET_REMOTE_MODE, 0));
    let err = CanonCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(err, general);
    let tail: Vec<_> = ops(&session).into_iter().rev().take(2).collect();
    assert_eq!(
        tail,
        vec![
            (op::SET_EVENT_MODE, vec![0]),
            (op::SET_REMOTE_MODE, vec![1])
        ]
    );
    assert_eq!(session.close_count(), 1);

    // `SetEventMode(0)` fails last.
    let mut session = SimCanonSession::new(fail(op::SET_EVENT_MODE, 0));
    let err = CanonCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(err, general);
    assert_eq!(session.close_count(), 1);
}

#[test]
fn simulator_debug_omits_raw_payloads() {
    let secret = [234, 131, 207, 197];
    let cfg = SimCanonConfig {
        live_view_raw: Some(secret.to_vec()),
        live_view_jpeg: secret.to_vec(),
        device_info_override: Some(Ok(secret.to_vec())),
        ..Default::default()
    };
    let mut session = SimCanonSession::new(cfg.clone());
    session.push_raw_events(&secret);
    session.hold_events_until_live_view();
    session.push_raw_events(&secret);
    for shown in [format!("{cfg:?}"), format!("{session:?}")] {
        assert!(!shown.contains("234, 131, 207, 197"));
    }
}

#[tokio::test]
async fn run_rejects_foreign_namespace_before_vendor_commands() {
    let mut cfg = SimCanonConfig::default();
    cfg.device_info.vendor_extension_id = 1;
    let mut session = SimCanonSession::new(cfg);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), noop_body).await,
        Err(CanonError::Unsupported)
    );
    assert_eq!(session.commands(), []);
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn mtp_aliases_do_not_verify_canon_identity() {
    let mut allowed_cfg = fast_config();
    allowed_cfg.allow_mtp_alias = true;
    for vendor_extension_id in [6, u32::MAX] {
        let mut cfg = SimCanonConfig::default();
        cfg.device_info.vendor_extension_id = vendor_extension_id;
        cfg.device_info.manufacturer = "Canon Inc.".into();
        let mut session = SimCanonSession::new(cfg.clone());
        assert_eq!(
            CanonCamera::run(&mut session, fast_config(), noop_body).await,
            Err(CanonError::IdentityUnverified)
        );
        assert_eq!(session.commands(), []);
        assert_eq!(session.close_count(), 1);

        // Opt-in accepts both MTP aliases when required Canon EOS operations are present.
        let mut allowed_session = SimCanonSession::new(cfg.clone());
        CanonCamera::run(&mut allowed_session, allowed_cfg.clone(), noop_body)
            .await
            .unwrap();
        assert_eq!(allowed_session.close_count(), 1);

        // Missing a required operation still fails with `Unsupported` even when opted in.
        cfg.device_info
            .operations_supported
            .retain(|op_code| op_code.0 != op::GET_VIEWFINDER_DATA);
        let mut missing_op = SimCanonSession::new(cfg);
        assert_eq!(
            CanonCamera::run(&mut missing_op, allowed_cfg.clone(), noop_body).await,
            Err(CanonError::Unsupported)
        );
        assert_eq!(missing_op.commands(), []);
        assert_eq!(missing_op.close_count(), 1);
    }
}

#[test]
fn set_device_prop_value_ex_matches_wire_bytes() {
    // Source-derived fixtures, not a hardware capture: libgphoto2 at ca8bf2e9a655,
    // library.c uses UINT16 = 1 for EVFMode and UINT32 = 2 for EVFOutputDevice.
    // ptp_canon_eos_setdevicepropvalue in ptp.c zero-initializes 12 bytes for both.
    assert_eq!(
        camera::encode_set_prop_u32(prop::EVF_MODE, 1),
        [0x0C, 0, 0, 0, 0xB1, 0xD1, 0, 0, 1, 0, 0, 0]
    );
    assert_eq!(
        camera::encode_set_prop_u32(prop::EVF_OUTPUT_DEVICE, evf_output::PC),
        [0x0C, 0, 0, 0, 0xB0, 0xD1, 0, 0, 2, 0, 0, 0]
    );
}

#[tokio::test]
async fn run_rejects_unsupported_device_and_closes_session() {
    let mut sim_cfg = SimCanonConfig::default();
    sim_cfg
        .device_info
        .operations_supported
        .retain(|op_code| op_code.0 != op::GET_VIEWFINDER_DATA);
    let mut session = SimCanonSession::new(sim_cfg);

    let err = CanonCamera::run(&mut session, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(err, CanonError::Unsupported);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn run_propagates_open_and_every_handshake_stage_failure() {
    let open_fail = SimCanonConfig {
        open_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(open_fail);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), noop_body)
            .await
            .unwrap_err(),
        CanonError::Session(SessionError::Transport(TransportError::Disconnected))
    );
    assert_eq!(session.close_count(), 0);

    let devinfo_fail = SimCanonConfig {
        device_info_override: Some(Err(SessionError::Transport(TransportError::Timeout))),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(devinfo_fail);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), noop_body)
            .await
            .unwrap_err(),
        CanonError::Session(SessionError::Transport(TransportError::Timeout))
    );
    assert_eq!(session.close_count(), 1);

    let devinfo_corrupt = SimCanonConfig {
        device_info_override: Some(Ok(vec![0x01])),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(devinfo_corrupt);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), noop_body)
            .await
            .unwrap_err(),
        CanonError::Codec(CodecError::Truncated {
            needed: 2,
            available: 1,
        })
    );
    assert_eq!(session.close_count(), 1);

    for fail_op in [op::SET_REMOTE_MODE, op::SET_EVENT_MODE] {
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_operation: Some((
                fail_op,
                SessionError::Response {
                    code: ResponseCode::DEVICE_BUSY.code(),
                    params: Vec::new(),
                },
            )),
            ..SimCanonConfig::default()
        });
        assert_eq!(
            CanonCamera::run(&mut session, fast_config(), noop_body)
                .await
                .unwrap_err(),
            CanonError::Session(SessionError::Response {
                code: ResponseCode::DEVICE_BUSY.code(),
                params: Vec::new(),
            })
        );
        assert_eq!(session.close_count(), 1);
    }

    for (prop_code, val) in [
        (prop::EVF_MODE, 1),
        (prop::EVF_OUTPUT_DEVICE, evf_output::PC),
    ] {
        let general = || SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        };
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_prop: Some((prop_code, val, general())),
            ..SimCanonConfig::default()
        });
        assert_eq!(
            CanonCamera::run(&mut session, fast_config(), noop_body)
                .await
                .unwrap_err(),
            CanonError::Session(general())
        );
        assert_eq!(session.close_count(), 1);
        // Mode failure: nothing to undo. Output failure: mode, failed PC, then teardown OFF.
        assert_eq!(
            count_ops(&session, op::SET_DEVICE_PROP_VALUE_EX),
            if prop_code == prop::EVF_OUTPUT_DEVICE {
                3
            } else {
                1
            }
        );
    }
}

#[tokio::test]
async fn run_body_error_wins_over_evf_off_and_close_errors() {
    let sim_cfg = SimCanonConfig {
        fail_prop: Some((
            prop::EVF_OUTPUT_DEVICE,
            evf_output::OFF,
            SessionError::Response {
                code: ResponseCode::GENERAL_ERROR.code(),
                params: Vec::new(),
            },
        )),
        close_failure: Some(SessionError::Transport(TransportError::Disconnected)),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(sim_cfg);

    let err = CanonCamera::run(&mut session, fast_config(), async |_| {
        Err::<(), _>(CanonError::LiveViewNotReady)
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::LiveViewNotReady);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn run_reports_evf_off_and_close_errors_after_ok_body() {
    let evf_off_fail = SimCanonConfig {
        fail_prop: Some((
            prop::EVF_OUTPUT_DEVICE,
            evf_output::OFF,
            SessionError::Response {
                code: ResponseCode::DEVICE_BUSY.code(),
                params: Vec::new(),
            },
        )),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(evf_off_fail);
    let err = CanonCamera::run(&mut session, fast_config(), async |_| Ok(42))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Response {
            code: ResponseCode::DEVICE_BUSY.code(),
            params: Vec::new(),
        })
    );
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);

    let close_fail = SimCanonConfig {
        close_failure: Some(SessionError::Transport(TransportError::Timeout)),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(close_fail);
    let err = CanonCamera::run(&mut session, fast_config(), async |_| Ok(42))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Transport(TransportError::Timeout))
    );
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn run_skips_evf_off_when_session_already_closed_by_transport_error() {
    let sim_cfg = SimCanonConfig {
        fail_operation: Some((
            op::GET_VIEWFINDER_DATA,
            SessionError::Transport(TransportError::Disconnected),
        )),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(sim_cfg);

    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Transport(TransportError::Disconnected))
    );
    assert_eq!(session.close_count(), 1);
    assert_eq!(session.evf_output(), evf_output::PC);
    let handled = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert!(cam.fetch_live_view_frame().await.is_err());
        Ok(())
    })
    .await;
    assert_eq!(handled, Err(CanonError::Session(SessionError::NotOpen)));
    assert_eq!(session.close_count(), 2);
}

#[tokio::test]
async fn handled_nth_disconnect_skips_all_teardown_transactions() {
    let disconnect = SessionError::Transport(TransportError::Disconnected);
    let cfg = SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, disconnect.clone())),
        ..Default::default()
    };
    let mut session = SimCanonSession::new(cfg);
    let result = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(
            cam.pump_events().await,
            Err(CanonError::Session(disconnect))
        );
        Ok(())
    })
    .await;
    assert_eq!(result, Err(CanonError::Session(SessionError::NotOpen)));
    assert_eq!(
        ops(&session),
        [
            (op::SET_REMOTE_MODE, vec![1]),
            (op::SET_EVENT_MODE, vec![1]),
            (op::GET_EVENT_DATA, vec![]),
            (op::GET_EVENT_DATA, vec![]),
            (op::SET_DEVICE_PROP_VALUE_EX, vec![]),
            (op::SET_DEVICE_PROP_VALUE_EX, vec![]),
            (op::GET_EVENT_DATA, vec![]),
        ]
    );
    assert_eq!(session.close_count(), 1);
}

#[tokio::test]
async fn param_and_property_transport_failures_close_the_simulator() {
    let failure = SessionError::Transport(TransportError::Timeout);
    let payload = camera::encode_set_prop_u32(prop::EVF_MODE, 1);
    let param_cfg = SimCanonConfig {
        fail_param: Some((op::SET_REMOTE_MODE, 1, failure.clone())),
        ..Default::default()
    };
    let prop_cfg = SimCanonConfig {
        fail_prop: Some((prop::EVF_MODE, 1, failure.clone())),
        ..Default::default()
    };
    for (cfg, op, params, data) in [
        (param_cfg, op::SET_REMOTE_MODE, &[1][..], None),
        (
            prop_cfg,
            op::SET_DEVICE_PROP_VALUE_EX,
            &[][..],
            Some(payload.as_slice()),
        ),
    ] {
        let mut session = SimCanonSession::new(cfg);
        session.open().await.unwrap();
        assert_eq!(
            session.transaction(op, params, data).await.unwrap_err(),
            failure
        );
        assert!(!session.is_open());
        assert_eq!(
            session
                .transaction(op::GET_EVENT_DATA, &[], None)
                .await
                .unwrap_err(),
            SessionError::NotOpen
        );
        assert_eq!(session.commands().len(), 1);
    }
}

#[tokio::test]
async fn live_view_timeout_and_non_retryable_errors() {
    reset_clock();
    let busy_forever = SimCanonConfig {
        warm_up_codes: vec![response::EVF_NOT_READY; 16],
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(busy_forever).with_clock(stepping_clock);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::LiveViewNotReady);
    assert_eq!(count_ops(&session, op::GET_VIEWFINDER_DATA), 2);

    let hard_error = SimCanonConfig {
        warm_up_codes: vec![ResponseCode::OPERATION_NOT_SUPPORTED.code()],
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(hard_error);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );

    let corrupt_jpeg = SimCanonConfig {
        live_view_jpeg: vec![0x00, 0x01, 0x02, 0x03],
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(corrupt_jpeg);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::InvalidFrame(LiveViewError::MissingSoi));
}

#[tokio::test]
async fn pump_events_updates_evf_and_keeps_events_before_a_malformed_record() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    session.push_property_changed(prop::EVF_OUTPUT_DEVICE, evf_output::TFT);
    session.push_property_raw(prop::EVF_MODE, &[0, 0]);
    session.push_property_raw(prop::BATTERY_LEVEL, &[battery::QUARTER.to_le_bytes()[0], 0]);
    // Too short for any tracked property's width: ignored, state keeps its old value.
    session.push_property_raw(prop::BATTERY_LEVEL, &[9]);
    session.push_property_raw(DevicePropCode(0xD199), b"str\0");
    session.push_raw_events(&[8, 0, 0, 0, 0x99, 0xC1, 0, 0]);
    session.hold_events_until_live_view();

    CanonCamera::run(&mut session, fast_config(), async |cam| {
        let batch = cam.pump_events().await.unwrap();
        assert_eq!(batch.error, None);
        assert_eq!(batch.events.len(), 6);
        assert_eq!(cam.evf_output(), Some(evf_output::TFT));
        assert_eq!(cam.evf_mode(), Some(0));
        assert_eq!(cam.battery_level(), Some(battery::QUARTER));
        Ok(())
    })
    .await
    .unwrap();

    // A bad record mid-stream returns what was decoded before it, with the cause.
    let mut corrupt = SimCanonSession::new(SimCanonConfig::default());
    corrupt.push_property_raw(prop::BATTERY_LEVEL, &[battery::HALF.to_le_bytes()[0], 0]);
    corrupt.push_raw_events(&3u32.to_le_bytes());
    corrupt.hold_events_until_live_view();
    let batch = CanonCamera::run(&mut corrupt, fast_config(), async |cam| {
        let batch = cam.pump_events().await.unwrap();
        assert_eq!(cam.battery_level(), Some(battery::HALF));
        Ok(batch)
    })
    .await
    .unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(
        batch.error,
        Some(EventStreamError::InvalidRecordSize { size: 3 })
    );

    // The first `GetEventData` after a default handshake fails: pump_events surfaces it.
    let timeout = || SessionError::Transport(TransportError::Timeout);
    let mut event_tx_fail = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, timeout())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut event_tx_fail, fast_config(), async |cam| {
        cam.pump_events().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(timeout()));

    // A failure draining the initial property dump aborts the handshake.
    let mut dump_fail = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 1, timeout())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut dump_fail, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(err, CanonError::Session(timeout()));

    // A failure while retrying for `EVFOutputDevice` aborts the handshake.
    let mut retry_fail = SimCanonSession::new(SimCanonConfig {
        initial_evf_output: None,
        fail_nth: Some((op::GET_EVENT_DATA, 3, timeout())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut retry_fail, fast_config(), noop_body)
        .await
        .unwrap_err();
    assert_eq!(err, CanonError::Session(timeout()));
}

#[tokio::test]
async fn pump_events_returns_queued_object_events() {
    let mut session = SimCanonSession::new(SimCanonConfig {
        battery_level: None,
        ..SimCanonConfig::default()
    });
    session.push_object_added(0x1234, 0x3801, 77, "IMG_0001.JPG", false);
    session.push_object_added(0x1235, 0xB108, 88, "IMG_0002.CR3", true);
    session.push_request_object_transfer(0x1236, 0x3801, 99, "IMG_0003.JPG");
    session.hold_events_until_live_view();
    let batch = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.pump_events().await
    })
    .await
    .unwrap();
    assert_eq!(batch.error, None);
    assert_eq!(
        batch.events,
        vec![
            CanonEvent::ObjectAdded {
                handle: 0x1234,
                storage_id: 0x0001_0001,
                format: 0x3801,
                size: 77,
                filename: "IMG_0001.JPG".into(),
            },
            CanonEvent::ObjectAdded {
                handle: 0x1235,
                storage_id: 0x0001_0001,
                format: 0xB108,
                size: 88,
                filename: "IMG_0002.CR3".into(),
            },
            CanonEvent::RequestObjectTransfer {
                handle: 0x1236,
                format: 0x3801,
                size: 99,
                filename: "IMG_0003.JPG".into(),
            },
        ]
    );
}

#[tokio::test]
async fn sim_session_enforces_open_and_prop_validation_guards() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    assert_eq!(session.get_device_info().await, Err(SessionError::NotOpen));
    assert_eq!(
        session.transaction(op::GET_EVENT_DATA, &[], None).await,
        Err(SessionError::NotOpen)
    );
    assert_eq!(session.poll_event().await, Err(SessionError::NotOpen));

    session.open().await.unwrap();
    assert_eq!(session.open().await, Err(SessionError::AlreadyOpen));
    assert_eq!(session.poll_event().await, Ok(None));
    assert!(
        session
            .transaction_within(Duration::from_secs(1), op::GET_EVENT_DATA, &[], None)
            .await
            .is_ok()
    );
    assert_eq!(
        session.poll_event_within(Duration::from_millis(1)).await,
        Ok(None)
    );
    assert_eq!(
        session
            .transaction(op::GET_VIEWFINDER_DATA, &[0x0010_0000], None)
            .await,
        Err(SessionError::Response {
            code: response::EVF_NOT_READY,
            params: Vec::new(),
        })
    );

    assert_eq!(
        session
            .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], None)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&[1, 2, 3]))
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    let mut bad_size = [0u8; 12];
    bad_size[..4].copy_from_slice(&8u32.to_le_bytes());
    assert_eq!(
        session
            .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&bad_size))
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn sim_session_rejects_unknown_properties_operations_and_handles() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    session.open().await.unwrap();

    let mut non_u16_prop = [0u8; 12];
    non_u16_prop[..4].copy_from_slice(&12u32.to_le_bytes());
    non_u16_prop[4..8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    assert_eq!(
        session
            .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&non_u16_prop))
            .await,
        Err(SessionError::Response {
            code: ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );
    let unknown_prop = camera::encode_set_prop_u32(DevicePropCode(0xD999), 1);
    assert_eq!(
        session
            .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&unknown_prop))
            .await,
        Err(SessionError::Response {
            code: ResponseCode::DEVICE_PROP_NOT_SUPPORTED.code(),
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
async fn live_view_decodes_segments_and_rejects_bare_jpeg_and_malformed_framing() {
    let bare = SimCanonConfig::default().live_view_jpeg;
    let mut session = SimCanonSession::new(SimCanonConfig {
        live_view_raw: Some(bare.clone()),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CanonError::InvalidFrame(_)));

    let mut session = SimCanonSession::new(SimCanonConfig {
        live_view_raw: Some(encode_segment(1, &bare)),
        ..SimCanonConfig::default()
    });
    let frame = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.fetch_live_view_frame().await
    })
    .await
    .unwrap();
    assert_eq!(frame, bare);

    let mut session = SimCanonSession::new(SimCanonConfig {
        live_view_raw: Some(encode_segment(17, &[0; 4])),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::InvalidFrame(LiveViewError::NoJpegSegment));
}

#[tokio::test]
async fn capture_still_supports_remote_release_on_off_and_request_object_transfer() {
    let still_bytes = vec![0xFF, 0xD8, 0xAA, 0xBB, 0xCC, 0xFF, 0xD9];
    let mut session = SimCanonSession::new(SimCanonConfig {
        still_bytes: still_bytes.clone(),
        capture_handle: 0x0004_0001,
        capture_event_delay: 2,
        ..SimCanonConfig::default()
    });
    // Also deliver an EosState property change while waiting for the capture event.
    session.push_property_raw(prop::BATTERY_LEVEL, &[battery::HALF.to_le_bytes()[0], 0]);
    session.hold_events_until_live_view();

    let (still, battery_after) = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert!(cam.supports_capture());
        let still = cam.capture_still().await.unwrap();
        Ok((still, cam.battery_level()))
    })
    .await
    .unwrap();

    assert_eq!(still.handle, 0x0004_0001);
    assert_eq!(still.object_format, 0x3801);
    assert_eq!(still.data, still_bytes);
    assert_eq!(battery_after, Some(battery::HALF));
    let shown = format!("{still:?}");
    assert!(shown.contains("CapturedStill"), "{shown}");
    assert!(shown.contains("object_format: 14337"), "{shown}");
    assert!(shown.contains("bytes: 7"), "{shown}");
    assert!(!shown.contains("170, 187, 204"), "{shown}");

    assert!(!session.shutter_half_pressed());
    assert!(!session.shutter_full_pressed());
    assert_eq!(session.transferred_handles(), &[0x0004_0001]);
    assert_eq!(session.cancelled_handles(), [0_u32; 0]);

    let capture_ops: Vec<(u16, Vec<u32>)> = ops(&session)
        .into_iter()
        .filter(|(code, _)| {
            matches!(
                *code,
                op::REMOTE_RELEASE_ON
                    | op::REMOTE_RELEASE_OFF
                    | op::GET_OBJECT
                    | op::TRANSFER_COMPLETE
            )
        })
        .collect();
    assert_eq!(
        capture_ops,
        vec![
            (op::REMOTE_RELEASE_ON, vec![release_button::HALF_PRESS, 0]),
            (op::REMOTE_RELEASE_ON, vec![release_button::FULL_PRESS, 0]),
            (op::REMOTE_RELEASE_OFF, vec![release_button::FULL_PRESS]),
            (op::REMOTE_RELEASE_OFF, vec![release_button::HALF_PRESS]),
            (op::GET_OBJECT, vec![0x0004_0001]),
            (op::TRANSFER_COMPLETE, vec![0x0004_0001]),
        ]
    );
}

#[tokio::test]
async fn capture_still_supports_legacy_remote_release_and_object_added() {
    let mut cfg = SimCanonConfig {
        capture_request_transfer: false,
        capture_handle: 0x0005_0002,
        ..SimCanonConfig::default()
    };
    cfg.device_info.operations_supported.retain(|code| {
        !matches!(
            code.0,
            op::REMOTE_RELEASE_ON | op::REMOTE_RELEASE_OFF | op::TRANSFER_COMPLETE
        )
    });
    cfg.device_info
        .operations_supported
        .push(OperationCode(op::REMOTE_RELEASE));
    let expected = cfg.still_bytes.clone();
    let mut session = SimCanonSession::new(cfg);

    let still = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert!(cam.supports_capture());
        cam.capture_still().await
    })
    .await
    .unwrap();

    assert_eq!(still.handle, 0x0005_0002);
    assert_eq!(still.object_format, 0x3801);
    assert_eq!(still.data, expected);
    assert_eq!(session.transferred_handles(), [0_u32; 0]);
    assert_eq!(session.cancelled_handles(), [0_u32; 0]);
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE), 1);
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_ON), 0);
    assert_eq!(count_ops(&session, op::TRANSFER_COMPLETE), 0);
}

#[tokio::test]
async fn capture_still_prefers_request_object_transfer_when_both_events_appear() {
    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_request_transfer: false,
        capture_handle: 0x0006_0001,
        ..SimCanonConfig::default()
    });
    // Queue an ObjectAdded before RequestObjectTransfer on the same post-shutter GetEventData batch.
    session.push_object_added(0x0006_0099, 0x3801, 10, "CARD.JPG", false);
    session.push_request_object_transfer(0x0006_0001, 0x3801, 10, "HOST.JPG");
    session.hold_events_until_shutter();

    let still = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x0006_0001);
    assert_eq!(session.transferred_handles(), &[0x0006_0001]);
}

#[tokio::test]
async fn capture_still_checks_supported_operations() {
    let cases = [
        vec![op::GET_OBJECT],
        vec![op::REMOTE_RELEASE_ON, op::REMOTE_RELEASE_OFF],
        vec![op::REMOTE_RELEASE_ON],
        vec![op::REMOTE_RELEASE_OFF],
    ];
    for remove in cases {
        let mut cfg = SimCanonConfig::default();
        cfg.device_info
            .operations_supported
            .retain(|code| !remove.contains(&code.0));
        let mut session = SimCanonSession::new(cfg);
        let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
            assert!(!cam.supports_capture());
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(err, CanonError::Unsupported);
        assert_eq!(count_ops(&session, op::REMOTE_RELEASE_ON), 0);
        assert_eq!(count_ops(&session, op::REMOTE_RELEASE), 0);
    }
}

#[tokio::test]
async fn capture_still_releases_shutter_on_release_on_failures() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let disconnect = || SessionError::Transport(TransportError::Disconnected);

    // 1. Half-press refused -> both FULL_PRESS and HALF_PRESS OFF still run.
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_param: Some((op::REMOTE_RELEASE_ON, release_button::HALF_PRESS, busy())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::CaptureRefused {
            operation: "remote_release_on",
            code: response::DEVICE_BUSY,
        }
    );
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 0);
    assert!(!session.shutter_half_pressed());
    assert!(!session.shutter_full_pressed());

    // 2. Full-press refused -> only HALF_PRESS OFF runs and clears half-press state.
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_param: Some((op::REMOTE_RELEASE_ON, release_button::FULL_PRESS, busy())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::CaptureRefused {
            operation: "remote_release_on",
            code: response::DEVICE_BUSY,
        }
    );
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 1);
    assert!(!session.shutter_half_pressed());
    assert!(!session.shutter_full_pressed());

    // 3. Transport failure during HALF_PRESS and FULL_PRESS ON closes session -> OFF skipped.
    for button in [release_button::HALF_PRESS, release_button::FULL_PRESS] {
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_param: Some((op::REMOTE_RELEASE_ON, button, disconnect())),
            ..SimCanonConfig::default()
        });
        let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(err, CanonError::Session(disconnect()));
        assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 0);
    }
}

#[tokio::test]
async fn capture_still_disconnect_on_full_press_over_real_session_preserves_disconnect() {
    use crate::ptp::session::{Session, SessionConfig};
    use crate::transport::Endpoint;
    use crate::transport::sim::{Fault, Reply, SimCamera};

    let info_bytes = SimCanonConfig::default().device_info.to_bytes().unwrap();
    let empty_events = vec![8, 0, 0, 0, 0, 0, 0, 0];
    let mut camera = SimCamera::new()
        .with_device_info(info_bytes)
        .with_operation(op::SET_REMOTE_MODE, Reply::ok())
        .with_operation(op::SET_EVENT_MODE, Reply::ok())
        .with_operation(op::GET_EVENT_DATA, Reply::data(empty_events).cut(&[]))
        .with_operation(op::REMOTE_RELEASE_ON, Reply::ok());
    // Bulk-in transfers (`GET_DEVICE_INFO` uses SimCamera's built-in 2-read data + response;
    // `GET_EVENT_DATA` uses `.cut(&[])` for 1 read each):
    // 0: OPEN_SESSION, 1..=2: GET_DEVICE_INFO, 3: SET_REMOTE_MODE, 4: SET_EVENT_MODE,
    // 5..=14: 10 connect_canon GET_EVENT_DATA polls (1 + EVF_PROP_RETRIES),
    // 15: capture_still pre-shutter GET_EVENT_DATA, 16: HALF_PRESS, 17: FULL_PRESS.
    camera.inject(Endpoint::BulkIn, 17, Fault::Disconnect);
    let mut session = Session::new(camera, SessionConfig::default());
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Transport(TransportError::Disconnected))
    );
    let release_ons: Vec<Vec<u32>> = session
        .transport()
        .commands()
        .iter()
        .filter(|cmd| cmd.code == op::REMOTE_RELEASE_ON)
        .map(|cmd| cmd.params.clone())
        .collect();
    assert_eq!(
        release_ons,
        vec![
            vec![release_button::HALF_PRESS, 0],
            vec![release_button::FULL_PRESS, 0],
        ]
    );
    assert_eq!(
        session
            .transport()
            .commands()
            .iter()
            .filter(|cmd| cmd.code == op::REMOTE_RELEASE_OFF)
            .count(),
        0
    );
    assert!(!session.is_open());
}

#[tokio::test]
async fn capture_still_handles_release_off_and_legacy_release_failures() {
    let busy = || SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let disconnect = || SessionError::Transport(TransportError::Disconnected);

    // 1. FULL_PRESS OFF fails with response error -> HALF_PRESS OFF still runs, error surfaces.
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_param: Some((op::REMOTE_RELEASE_OFF, release_button::FULL_PRESS, busy())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(busy()));
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 2);
    assert!(!session.shutter_half_pressed());

    // 2. FULL_PRESS OFF fails with transport disconnect -> HALF_PRESS OFF skipped cleanly.
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_param: Some((
            op::REMOTE_RELEASE_OFF,
            release_button::FULL_PRESS,
            disconnect(),
        )),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(disconnect()));
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 1);

    // 3. Legacy REMOTE_RELEASE errors map cleanly.
    let mut legacy_cfg = SimCanonConfig {
        fail_operation: Some((op::REMOTE_RELEASE, busy())),
        ..SimCanonConfig::default()
    };
    legacy_cfg
        .device_info
        .operations_supported
        .retain(|code| !matches!(code.0, op::REMOTE_RELEASE_ON | op::REMOTE_RELEASE_OFF));
    legacy_cfg
        .device_info
        .operations_supported
        .push(OperationCode(op::REMOTE_RELEASE));
    let mut session = SimCanonSession::new(legacy_cfg.clone());
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::CaptureRefused {
            operation: "remote_release",
            code: response::DEVICE_BUSY,
        }
    );

    legacy_cfg.fail_operation = Some((op::REMOTE_RELEASE, disconnect()));
    let mut session = SimCanonSession::new(legacy_cfg);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(disconnect()));
}

#[tokio::test]
async fn capture_still_cancels_transfer_on_download_failure() {
    // 1. Download error on RequestObjectTransfer triggers best-effort CancelTransfer.
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::GET_OBJECT, busy.clone())),
        capture_handle: 0x0007_0001,
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(busy));
    assert_eq!(session.cancelled_handles(), &[0x0007_0001]);
    assert_eq!(session.transferred_handles(), [0_u32; 0]);

    // 2. Oversized still payload exceeds MAX_STILL_BYTES -> DataTooLarge + CancelTransfer.
    let mut session = SimCanonSession::new(SimCanonConfig {
        still_bytes: vec![0xAA; MAX_STILL_BYTES + 1],
        capture_handle: 0x0007_0002,
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::DataTooLarge {
            announced: MAX_STILL_BYTES + 1,
            limit: MAX_STILL_BYTES,
        })
    );
    assert_eq!(session.cancelled_handles(), &[0x0007_0002]);

    // 3. Download error on ObjectAdded does NOT call CancelTransfer.
    let not_found = SessionError::Response {
        code: ResponseCode::INVALID_OBJECT_HANDLE.code(),
        params: Vec::new(),
    };
    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_request_transfer: false,
        fail_operation: Some((op::GET_OBJECT, not_found.clone())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(not_found));
    assert_eq!(count_ops(&session, op::CANCEL_TRANSFER), 0);

    // 4. Transport failure during GET_OBJECT closes session -> CancelTransfer skipped cleanly.
    let disconnect = SessionError::Transport(TransportError::Disconnected);
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::GET_OBJECT, disconnect.clone())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(disconnect));
    assert_eq!(count_ops(&session, op::CANCEL_TRANSFER), 0);
}

#[tokio::test]
async fn capture_still_rejects_empty_payload_malformed_events_and_timeout() {
    // 1. Empty still payload sends TransferComplete first, then rejects with InvalidStill.
    let mut session = SimCanonSession::new(SimCanonConfig {
        still_bytes: Vec::new(),
        capture_handle: 0x0007_0005,
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::InvalidStill {
            reason: "empty still payload",
        }
    );
    assert_eq!(session.transferred_handles(), &[0x0007_0005]);

    // 2. Malformed event stream during capture_still fails with EventDrainMalformed.
    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_event_delay: 5,
        ..SimCanonConfig::default()
    });
    session.push_raw_events(&3u32.to_le_bytes());
    session.hold_events_until_live_view();
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::EventDrainMalformed(EventStreamError::InvalidRecordSize { size: 3 })
    );

    // 3. Capture timeout returns CanonError::CaptureTimeout.
    reset_clock();
    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_event_delay: 50,
        ..SimCanonConfig::default()
    })
    .with_clock(stepping_clock);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::CaptureTimeout {
            timeout: Duration::from_millis(50),
        }
    );
}

#[tokio::test]
async fn sim_session_checks_still_capture_parameter_and_handle_guards() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    session.open().await.unwrap();
    let invalid_param = Err(SessionError::Response {
        code: ResponseCode::INVALID_PARAMETER.code(),
        params: Vec::new(),
    });
    assert_eq!(
        session
            .transaction(op::REMOTE_RELEASE_ON, &[99, 0], None)
            .await,
        invalid_param
    );
    assert_eq!(
        session
            .transaction(op::REMOTE_RELEASE_OFF, &[99], None)
            .await,
        invalid_param
    );
    assert_eq!(
        session
            .receive_bounded(op::GET_OBJECT, &[0x9999], 1024)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_OBJECT_HANDLE.code(),
            params: Vec::new(),
        })
    );
    // TransferComplete / CancelTransfer for an unknown handle still succeed idempotently.
    assert!(
        session
            .transaction(op::TRANSFER_COMPLETE, &[0x8888], None)
            .await
            .is_ok()
    );
    assert!(
        session
            .transaction(op::CANCEL_TRANSFER, &[0x8889], None)
            .await
            .is_ok()
    );
    assert_eq!(session.transferred_handles(), &[0x8888]);
    assert_eq!(session.cancelled_handles(), &[0x8889]);
    session.close().await.unwrap();

    // Error display strings format cleanly without exposing secrets.
    let errs = [
        CanonError::CaptureRefused {
            operation: "remote_release_on",
            code: 0x2019,
        }
        .to_string(),
        CanonError::CaptureTimeout {
            timeout: Duration::from_secs(1),
        }
        .to_string(),
        CanonError::InvalidStill {
            reason: "empty still payload",
        }
        .to_string(),
    ];
    assert!(errs.iter().all(|s| !s.is_empty()));
}

#[tokio::test]
async fn capture_still_propagates_transfer_complete_and_event_poll_errors() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::TRANSFER_COMPLETE, busy.clone())),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::Session(busy.clone()));

    for nth in [3, 4] {
        let timeout = SessionError::Transport(TransportError::Timeout);
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_nth: Some((op::GET_EVENT_DATA, nth, timeout.clone())),
            ..SimCanonConfig::default()
        });
        let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(err, CanonError::Session(timeout));
    }
}

#[tokio::test]
async fn drain_telemetry_cancels_unsolicited_transfers_and_propagates_errors() {
    // 1. Unsolicited RequestObjectTransfer (alongside property-change event) during
    //    drain_telemetry_events is cancelled best effort while returning the drained batch;
    //    a subsequent empty drain returns an empty batch.
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    session.push_property_changed(prop::BATTERY_LEVEL, u32::from(battery::FULL));
    session.push_request_object_transfer(0xDEAD_0001, 0x3801, 1024, "UNSOL.JPG");
    session.hold_events_until_live_view();
    let (first, second) = CanonCamera::run(&mut session, fast_config(), async |cam| {
        let first = cam.drain_telemetry_events().await.unwrap();
        let second = cam.drain_telemetry_events().await.unwrap();
        Ok((first, second))
    })
    .await
    .unwrap();
    assert_eq!(first.error, None);
    assert_eq!(
        first.events,
        vec![
            CanonEvent::PropertyChanged {
                code: prop::BATTERY_LEVEL,
                value: u32::from(battery::FULL).to_le_bytes().to_vec(),
            },
            CanonEvent::RequestObjectTransfer {
                handle: 0xDEAD_0001,
                format: 0x3801,
                size: 1024,
                filename: String::from("UNSOL.JPG"),
            },
        ]
    );
    assert_eq!(second.events, Vec::new());
    assert_eq!(second.error, None);
    assert_eq!(session.cancelled_handles(), &[0xDEAD_0001]);

    // 2. Event-poll errors surface cleanly.
    let timeout = SessionError::Transport(TransportError::Timeout);
    let mut drain_err_session = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, timeout.clone())),
        ..SimCanonConfig::default()
    });
    assert_eq!(
        CanonCamera::run(&mut drain_err_session, fast_config(), async |cam| {
            cam.drain_telemetry_events().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(timeout)
    );
}

#[tokio::test]
async fn capture_still_cancels_unselected_and_malformed_batch_transfers() {
    // 1. Skipped non-JPEG RequestObjectTransfer in [raw_xfer, jpg_xfer] is cancelled while JPEG succeeds.
    let mut extra_session = SimCanonSession::new(SimCanonConfig {
        capture_handle: 0x000A_0002,
        ..SimCanonConfig::default()
    });
    extra_session.push_request_object_transfer(0xDEAD_0004, 0xB101, 4096, "IMG.CR3");
    extra_session.hold_events_until_shutter();
    let still = CanonCamera::run(&mut extra_session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x000A_0002);
    assert_eq!(still.object_format, 0x3801);
    assert_eq!(extra_session.transferred_handles(), &[0x000A_0002]);
    assert_eq!(extra_session.cancelled_handles(), &[0xDEAD_0004]);

    // 2. Malformed post-shutter GetEventData batch cancels preceding RequestObjectTransfer handles best effort.
    let mut malformed_wait = SimCanonSession::new(SimCanonConfig {
        capture_event_delay: 1,
        ..SimCanonConfig::default()
    });
    malformed_wait.push_request_object_transfer(0xDEAD_0003, 0x3801, 1024, "PREFIX.JPG");
    malformed_wait.push_raw_events(&3u32.to_le_bytes());
    malformed_wait.hold_events_until_shutter();
    assert_eq!(
        CanonCamera::run(&mut malformed_wait, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::EventDrainMalformed(EventStreamError::InvalidRecordSize { size: 3 })
    );
    assert_eq!(malformed_wait.cancelled_handles(), &[0xDEAD_0003]);
}

#[tokio::test]
async fn capture_still_cancels_stale_and_checks_fatal_codes() {
    // 2. Stale RequestObjectTransfer queued before shutter is drained and cancelled first.
    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_handle: 0x0009_0001,
        ..SimCanonConfig::default()
    });
    session.push_request_object_transfer(0xDEAD_0002, 0x3801, 1024, "STALE.JPG");
    session.hold_events_until_live_view();
    let still = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x0009_0001);
    assert_eq!(session.cancelled_handles(), &[0xDEAD_0002]);
    assert_eq!(session.transferred_handles(), &[0x0009_0001]);

    // 3. Fatal PTP session responses (0x2003 / 0x2004) map to CanonError::Session, not CaptureRefused.
    for fatal in [
        ResponseCode::SESSION_NOT_OPEN.code(),
        ResponseCode::INVALID_TRANSACTION_ID.code(),
    ] {
        let mut on_session = SimCanonSession::new(SimCanonConfig {
            fail_operation: Some((
                op::REMOTE_RELEASE_ON,
                SessionError::Response {
                    code: fatal,
                    params: Vec::new(),
                },
            )),
            ..SimCanonConfig::default()
        });
        assert_eq!(
            CanonCamera::run(&mut on_session, fast_config(), async |cam| {
                cam.capture_still().await
            })
            .await
            .unwrap_err(),
            CanonError::Session(SessionError::Response {
                code: fatal,
                params: Vec::new(),
            })
        );

        let mut legacy_cfg = SimCanonConfig::default();
        legacy_cfg
            .device_info
            .operations_supported
            .retain(|c| !matches!(c.0, op::REMOTE_RELEASE_ON | op::REMOTE_RELEASE_OFF));
        legacy_cfg
            .device_info
            .operations_supported
            .push(OperationCode(op::REMOTE_RELEASE));
        legacy_cfg.fail_operation = Some((
            op::REMOTE_RELEASE,
            SessionError::Response {
                code: fatal,
                params: Vec::new(),
            },
        ));
        let mut legacy_session = SimCanonSession::new(legacy_cfg);
        assert_eq!(
            CanonCamera::run(&mut legacy_session, fast_config(), async |cam| {
                cam.capture_still().await
            })
            .await
            .unwrap_err(),
            CanonError::Session(SessionError::Response {
                code: fatal,
                params: Vec::new(),
            })
        );
    }
}

#[tokio::test]
async fn capture_still_target_selection_op_gating_and_post_shutter_budget() {
    use super::camera::extract_capture_target;

    // 1. Target preference: JPEG RequestObjectTransfer > non-JPEG RequestObjectTransfer > JPEG ObjectAdded.
    let raw_add = CanonEvent::ObjectAdded {
        handle: 1,
        storage_id: 1,
        format: 0xB101,
        size: 100,
        filename: "IMG.CR3".into(),
    };
    let big_jpg_add = CanonEvent::ObjectAdded {
        handle: 2,
        storage_id: 1,
        format: 0x3801,
        size: u32::try_from(MAX_STILL_BYTES + 1).unwrap(),
        filename: "BIG.JPG".into(),
    };
    let ok_jpg_add = CanonEvent::ObjectAdded {
        handle: 3,
        storage_id: 1,
        format: 0x3801,
        size: 2048,
        filename: "OK.JPG".into(),
    };
    let raw_xfer = CanonEvent::RequestObjectTransfer {
        handle: 4,
        format: 0xB101,
        size: 100,
        filename: "IMG.CR3".into(),
    };
    let raw_xfer2 = CanonEvent::RequestObjectTransfer {
        handle: 6,
        format: 0xB102,
        size: 100,
        filename: "IMG.CRW".into(),
    };
    let jpg_xfer = CanonEvent::RequestObjectTransfer {
        handle: 5,
        format: 0x3801,
        size: 2048,
        filename: "OK.JPG".into(),
    };
    assert_eq!(extract_capture_target(std::slice::from_ref(&raw_add)), None);
    let selected = extract_capture_target(&[raw_add, big_jpg_add, ok_jpg_add.clone()]).unwrap();
    assert_eq!(selected.handle(), 3);
    assert_eq!(selected.format(), 0x3801);
    let fallback = extract_capture_target(&[raw_xfer.clone(), raw_xfer2, ok_jpg_add]).unwrap();
    assert_eq!(fallback.handle(), 4);
    assert_eq!(fallback.format(), 0xB101);
    let preferred = extract_capture_target(&[raw_xfer, jpg_xfer]).unwrap();
    assert_eq!(preferred.handle(), 5);
    assert_eq!(preferred.format(), 0x3801);

    // 2. Omitting 0x9117 / 0x9118 skips TransferComplete and CancelTransfer without error.
    let mut no_ack_cfg = SimCanonConfig::default();
    no_ack_cfg
        .device_info
        .operations_supported
        .retain(|c| !matches!(c.0, op::TRANSFER_COMPLETE | op::CANCEL_TRANSFER));
    let mut ok_session = SimCanonSession::new(no_ack_cfg.clone());
    let still = CanonCamera::run(&mut ok_session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.object_format, 0x3801);
    assert_eq!(count_ops(&ok_session, op::TRANSFER_COMPLETE), 0);

    no_ack_cfg.fail_operation = Some((
        op::GET_OBJECT,
        SessionError::Response {
            code: response::DEVICE_BUSY,
            params: Vec::new(),
        },
    ));
    let mut err_session = SimCanonSession::new(no_ack_cfg);
    assert!(
        CanonCamera::run(&mut err_session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .is_err()
    );
    assert_eq!(count_ops(&err_session, op::CANCEL_TRANSFER), 0);

    // 3. Pre-shutter clock ticks past capture_timeout do not starve post-shutter wait_for_capture_target.
    reset_clock();
    for _ in 0..5 {
        let _ = stepping_clock();
    }
    let cfg = CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(50));
    let mut slow_session = SimCanonSession::new(SimCanonConfig {
        capture_event_delay: 1,
        ..SimCanonConfig::default()
    })
    .with_clock(stepping_clock);
    let still = CanonCamera::run(&mut slow_session, cfg, async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.object_format, 0x3801);
}

fn canon_run_flag_body(
    cam: &mut CanonCamera<&mut SimCanonSession>, fail: bool,
) -> Result<u32, CanonError> {
    let _ = cam.device_info();
    if fail {
        Err(CanonError::Unsupported)
    } else {
        Ok(7)
    }
}

#[tokio::test]
async fn run_covers_connect_err_body_ok_and_body_err_with_one_body_type() {
    let mut bad_cfg = SimCanonConfig::default();
    bad_cfg.device_info.vendor_extension_id = 1;
    let outcomes = [
        (bad_cfg, false, Err(CanonError::Unsupported)),
        (SimCanonConfig::default(), false, Ok(7)),
        (
            SimCanonConfig::default(),
            true,
            Err(CanonError::Unsupported),
        ),
    ];
    for (cfg, fail, expected) in outcomes {
        let mut session = SimCanonSession::new(cfg);
        assert_eq!(
            CanonCamera::run(&mut session, fast_config(), async |cam| {
                canon_run_flag_body(cam, fail)
            })
            .await,
            expected
        );
    }
}

#[tokio::test]
async fn capture_still_deduplicates_transfer_handles_in_order() {
    use super::camera::collect_transfer_handles;

    let battery = CanonEvent::PropertyChanged {
        code: prop::BATTERY_LEVEL,
        value: vec![1, 0, 0, 0],
    };
    let transfer = |handle, format| CanonEvent::RequestObjectTransfer {
        handle,
        format,
        size: 1024,
        filename: "IMG.CR3".into(),
    };
    let events = [
        battery,
        transfer(0xDEAD_0030, 0x3801),
        transfer(0xDEAD_0010, 0xB101),
        transfer(0xDEAD_0020, 0xB101),
        transfer(0xDEAD_0030, 0x3801),
        transfer(0xDEAD_0010, 0xB101),
    ];
    assert_eq!(
        collect_transfer_handles(&events, None),
        vec![0xDEAD_0030, 0xDEAD_0010, 0xDEAD_0020]
    );
    assert_eq!(
        collect_transfer_handles(&events, Some(0xDEAD_0010)),
        vec![0xDEAD_0030, 0xDEAD_0020]
    );

    let mut session = SimCanonSession::new(SimCanonConfig {
        capture_handle: 0x000A_0010,
        ..SimCanonConfig::default()
    });
    session.push_request_object_transfer(0xDEAD_0030, 0xB101, 4096, "C.CR3");
    session.push_request_object_transfer(0xDEAD_0010, 0xB101, 4096, "A.CR3");
    session.push_request_object_transfer(0xDEAD_0030, 0xB101, 4096, "C.CR3");
    session.push_request_object_transfer(0xDEAD_0010, 0xB101, 4096, "A.CR3");
    session.hold_events_until_shutter();
    let still = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x000A_0010);
    assert_eq!(session.transferred_handles(), &[0x000A_0010]);
    assert_eq!(session.cancelled_handles(), &[0xDEAD_0030, 0xDEAD_0010]);
    assert_eq!(count_ops(&session, op::CANCEL_TRANSFER), 2);
}

#[tokio::test]
async fn capture_still_prefers_release_off_error_over_release_on_error() {
    let release_off_err = || SessionError::Response {
        code: ResponseCode::INVALID_TRANSACTION_ID.code(),
        params: Vec::new(),
    };
    let on_errors = [response::DEVICE_BUSY, ResponseCode::SESSION_NOT_OPEN.code()];
    for on_code in on_errors {
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_param: Some((
                op::REMOTE_RELEASE_ON,
                release_button::FULL_PRESS,
                SessionError::Response {
                    code: on_code,
                    params: Vec::new(),
                },
            )),
            fail_operation: Some((op::REMOTE_RELEASE_OFF, release_off_err())),
            ..SimCanonConfig::default()
        });
        let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(err, CanonError::Session(release_off_err()));
        assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 1);
    }
}

#[tokio::test]
async fn next_live_view_arc_covers_ok_raw_err_and_decode_err() {
    let expected = SimCanonConfig::default().live_view_jpeg;
    let mut ok_session = SimCanonSession::new(SimCanonConfig {
        warm_up_codes: vec![response::EVF_NOT_READY],
        ..SimCanonConfig::default()
    });
    let frame = CanonCamera::run(&mut ok_session, fast_config(), async |cam| {
        cam.next_live_view_arc().await
    })
    .await
    .unwrap();
    assert_eq!(&*frame, expected.as_slice());

    let mut raw_err_session = SimCanonSession::new(SimCanonConfig {
        warm_up_codes: vec![ResponseCode::OPERATION_NOT_SUPPORTED.code()],
        ..SimCanonConfig::default()
    });
    let raw_err = CanonCamera::run(&mut raw_err_session, fast_config(), async |cam| {
        cam.next_live_view_arc().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        raw_err,
        CanonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );

    let mut decode_err_session = SimCanonSession::new(SimCanonConfig {
        live_view_raw: Some(encode_segment(17, &[0; 4])),
        ..SimCanonConfig::default()
    });
    let decode_err = CanonCamera::run(&mut decode_err_session, fast_config(), async |cam| {
        cam.next_live_view_arc().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        decode_err,
        CanonError::InvalidFrame(LiveViewError::NoJpegSegment)
    );
}

#[tokio::test]
async fn keep_device_on_fires_every_ten_seconds_and_respects_capability() {
    // 1. Suppressed below 10 s, fired at >= 10 s, suppressed again, then fired at >= 20 s.
    set_manual_clock_ms(0);
    let mut session = SimCanonSession::new(SimCanonConfig::default()).with_clock(manual_clock);
    CanonCamera::run(&mut session, fast_config(), async |cam| {
        set_manual_clock_ms(9_999);
        let _ = cam.next_live_view_frame().await.unwrap();
        let _ = cam.pump_events().await.unwrap();

        set_manual_clock_ms(10_000);
        let _ = cam.next_live_view_arc().await.unwrap();

        set_manual_clock_ms(19_999);
        let _ = cam.pump_events().await.unwrap();

        set_manual_clock_ms(20_000);
        let _ = cam.pump_events().await.unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.keep_alive_count(), 2);
    assert_eq!(count_ops(&session, op::KEEP_DEVICE_ON), 2);

    // 2. Suppressed when `KeepDeviceOn` (0x911D) is not advertised in `DeviceInfo`.
    set_manual_clock_ms(0);
    let mut unsupported_cfg = SimCanonConfig::default();
    unsupported_cfg
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::KEEP_DEVICE_ON);
    let mut unsupported = SimCanonSession::new(unsupported_cfg).with_clock(manual_clock);
    CanonCamera::run(&mut unsupported, fast_config(), async |cam| {
        set_manual_clock_ms(30_000);
        let _ = cam.next_live_view_frame().await.unwrap();
        let _ = cam.pump_events().await.unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(unsupported.keep_alive_count(), 0);
    assert_eq!(count_ops(&unsupported, op::KEEP_DEVICE_ON), 0);
}

#[tokio::test]
async fn keep_device_on_tolerates_busy_and_propagates_fatal_errors() {
    // 1. `DeviceBusy` and `OperationNotSupported` responses are tolerated and advance the timer.
    for code in [
        response::DEVICE_BUSY,
        ResponseCode::OPERATION_NOT_SUPPORTED.code(),
    ] {
        set_manual_clock_ms(0);
        let mut tolerant = SimCanonSession::new(SimCanonConfig {
            fail_operation: Some((
                op::KEEP_DEVICE_ON,
                SessionError::Response {
                    code,
                    params: Vec::new(),
                },
            )),
            ..SimCanonConfig::default()
        })
        .with_clock(manual_clock);
        CanonCamera::run(&mut tolerant, fast_config(), async |cam| {
            set_manual_clock_ms(10_000);
            let _ = cam.next_live_view_frame().await.unwrap();
            set_manual_clock_ms(15_000);
            let _ = cam.pump_events().await.unwrap();
            set_manual_clock_ms(20_000);
            let _ = cam.pump_events().await.unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(tolerant.keep_alive_count(), 0);
        assert_eq!(count_ops(&tolerant, op::KEEP_DEVICE_ON), 2);
    }

    // 2. Fatal transport errors propagate from both `next_live_view_frame` and `pump_events`.
    let timeout = || SessionError::Transport(TransportError::Timeout);
    set_manual_clock_ms(0);
    let mut lv_fail = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::KEEP_DEVICE_ON, timeout())),
        ..SimCanonConfig::default()
    })
    .with_clock(manual_clock);
    let lv_err = CanonCamera::run(&mut lv_fail, fast_config(), async |cam| {
        set_manual_clock_ms(10_000);
        cam.next_live_view_frame().await
    })
    .await
    .unwrap_err();
    assert_eq!(lv_err, CanonError::Session(timeout()));

    set_manual_clock_ms(0);
    let mut ev_fail = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::KEEP_DEVICE_ON, timeout())),
        ..SimCanonConfig::default()
    })
    .with_clock(manual_clock);
    let ev_err = CanonCamera::run(&mut ev_fail, fast_config(), async |cam| {
        set_manual_clock_ms(10_000);
        cam.pump_events().await
    })
    .await
    .unwrap_err();
    assert_eq!(ev_err, CanonError::Session(timeout()));
}

#[tokio::test]
async fn drain_telemetry_retries_busy_preserves_params_and_guards_zero_timeout() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut recovering = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, busy)),
        ..SimCanonConfig::default()
    });
    recovering.push_property_changed(prop::BATTERY_LEVEL, u32::from(battery::HALF));
    recovering.hold_events_until_live_view();
    let batch = CanonCamera::run(&mut recovering, fast_config(), async |cam| {
        cam.drain_telemetry_events().await
    })
    .await
    .unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(count_ops(&recovering, op::GET_EVENT_DATA), 5);

    // Exhaustion preserves the camera's real `DEVICE_BUSY` response parameters.
    reset_clock();
    let busy_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![7],
    };
    let mut exhausted = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, busy_param.clone())),
        ..SimCanonConfig::default()
    })
    .with_clock(stepping_clock);
    let short_lv = CanonConfig::new(Duration::ZERO, Duration::from_millis(5));
    assert_eq!(
        CanonCamera::run(&mut exhausted, short_lv, async |cam| {
            cam.drain_telemetry_events().await
        })
        .await,
        Err(CanonError::Session(busy_param))
    );
    assert_eq!(count_ops(&exhausted, op::GET_EVENT_DATA), 4);

    // Zero `live_view_timeout` returns `LiveViewNotReady` without sending `GetEventData`.
    let mut zero_session = SimCanonSession::new(SimCanonConfig::default());
    let zero_lv = CanonConfig::new(Duration::ZERO, Duration::ZERO);
    assert_eq!(
        CanonCamera::run(&mut zero_session, zero_lv, async |cam| {
            cam.drain_telemetry_events().await
        })
        .await,
        Err(CanonError::LiveViewNotReady)
    );
    assert_eq!(count_ops(&zero_session, op::GET_EVENT_DATA), 3);

    // `KeepDeviceOn` failure during `drain_telemetry_events` propagates cleanly.
    let timeout = SessionError::Transport(TransportError::Timeout);
    set_manual_clock_ms(0);
    let mut keep_alive_fail = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((op::KEEP_DEVICE_ON, timeout.clone())),
        ..SimCanonConfig::default()
    })
    .with_clock(manual_clock);
    assert_eq!(
        CanonCamera::run(&mut keep_alive_fail, fast_config(), async |cam| {
            set_manual_clock_ms(10_000);
            cam.drain_telemetry_events().await
        })
        .await,
        Err(CanonError::Session(timeout))
    );
}

#[tokio::test(start_paused = true)]
async fn drain_telemetry_positive_poll_interval_stops_after_sleep_exhausts_budget() {
    let busy_param = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: vec![11],
    };
    let mut session = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, busy_param.clone())),
        ..SimCanonConfig::default()
    })
    .with_clock(|| tokio::time::Instant::now().into_std());
    let cfg = CanonConfig::new(Duration::from_millis(50), Duration::from_millis(20));
    assert_eq!(
        CanonCamera::run(&mut session, cfg, async |cam| {
            let before = tokio::time::Instant::now();
            let result = cam.drain_telemetry_events().await;
            assert_eq!(before.elapsed(), Duration::from_millis(20));
            result
        })
        .await,
        Err(CanonError::Session(busy_param))
    );
    // 2 handshake drains + 1 telemetry attempt + 1 teardown drain (no post-sleep retry).
    assert_eq!(count_ops(&session, op::GET_EVENT_DATA), 4);
}

#[tokio::test(start_paused = true)]
async fn pre_capture_drain_retries_busy_and_times_out() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut recovering = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, busy.clone())),
        capture_handle: 0x0008_0002,
        ..SimCanonConfig::default()
    })
    .with_clock(|| tokio::time::Instant::now().into_std());
    let retry_cfg = CanonConfig::new(Duration::from_millis(5), Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(20));
    let still = CanonCamera::run(&mut recovering, retry_cfg, async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x0008_0002);
    // 2 handshake drains + 1 busy pre-capture drain + 1 clean drain + 1 capture poll + 1 teardown.
    assert_eq!(count_ops(&recovering, op::GET_EVENT_DATA), 6);

    let mut exhausted = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 3, busy)),
        ..SimCanonConfig::default()
    })
    .with_clock(|| tokio::time::Instant::now().into_std());
    let short_cap = CanonConfig::new(Duration::from_millis(50), Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(20));
    assert_eq!(
        CanonCamera::run(&mut exhausted, short_cap, async |cam| {
            let before = tokio::time::Instant::now();
            let result = cam.capture_still().await;
            assert_eq!(before.elapsed(), Duration::from_millis(20));
            result
        })
        .await,
        Err(CanonError::CaptureTimeout {
            timeout: Duration::from_millis(20),
        })
    );
    // 2 handshake drains + 1 busy pre-capture drain + 1 teardown drain (no post-sleep retry).
    assert_eq!(count_ops(&exhausted, op::GET_EVENT_DATA), 4);
}

#[tokio::test]
async fn wait_for_capture_target_retries_busy_and_times_out() {
    let busy = SessionError::Response {
        code: response::DEVICE_BUSY,
        params: Vec::new(),
    };
    let mut recovering = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 4, busy.clone())),
        capture_handle: 0x0008_0001,
        ..SimCanonConfig::default()
    });
    let still = CanonCamera::run(&mut recovering, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(still.handle, 0x0008_0001);
    assert_eq!(count_ops(&recovering, op::GET_EVENT_DATA), 6);

    reset_clock();
    let mut timeout_session = SimCanonSession::new(SimCanonConfig {
        fail_nth: Some((op::GET_EVENT_DATA, 4, busy)),
        ..SimCanonConfig::default()
    })
    .with_clock(stepping_clock);
    let short_cap = CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(25));
    assert_eq!(
        CanonCamera::run(&mut timeout_session, short_cap, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(CanonError::CaptureTimeout {
            timeout: Duration::from_millis(25),
        })
    );
}

#[tokio::test]
async fn capture_still_with_zero_timeout_returns_immediately_without_sending_ops() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    let zero_cap = fast_config().with_capture_timeout(Duration::ZERO);
    assert_eq!(
        CanonCamera::run(&mut session, zero_cap, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(CanonError::CaptureTimeout {
            timeout: Duration::ZERO,
        })
    );
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_ON), 0);
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_OFF), 0);
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE), 0);
    // Only the 2 handshake drains and 1 teardown drain run; no pre-shutter drain.
    assert_eq!(count_ops(&session, op::GET_EVENT_DATA), 3);
}

#[tokio::test]
async fn pre_shutter_drain_stops_when_capture_timeout_expires_between_passes() {
    reset_clock();
    let mut session = SimCanonSession::new(SimCanonConfig::default()).with_clock(stepping_clock);
    session.push_property_changed(prop::BATTERY_LEVEL, u32::from(battery::HALF));
    session.hold_events_until_live_view();
    let short_cap = CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
        .with_capture_timeout(Duration::from_millis(15));
    assert_eq!(
        CanonCamera::run(&mut session, short_cap, async |cam| {
            cam.capture_still().await
        })
        .await,
        Err(CanonError::CaptureTimeout {
            timeout: Duration::from_millis(15),
        })
    );
    // 2 handshake drains + 1 pre-shutter pass (non-empty) + 1 teardown drain; pass 2 never sends.
    assert_eq!(count_ops(&session, op::GET_EVENT_DATA), 4);
    assert_eq!(count_ops(&session, op::REMOTE_RELEASE_ON), 0);
}
