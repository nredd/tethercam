//! End-to-end tests for the Canon EOS PTP driver against [`SimCanonSession`].
//!
//! References:
//! - `docs/architecture.md`

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::sim::{SimCanonConfig, SimCanonSession};
use super::*;
use crate::ptp::session::{PtpSession, SessionError};
use crate::ptp::{CodecError, DevicePropCode, ResponseCode};
use crate::transport::TransportError;

thread_local! {
    static TEST_TICKS_MS: Cell<u64> = const { Cell::new(0) };
}

fn reset_clock() {
    TEST_TICKS_MS.with(|ticks| ticks.set(0));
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
    CanonConfig {
        poll_interval: Duration::ZERO,
        live_view_timeout: Duration::from_millis(50),
        capture_timeout: Duration::from_millis(50),
        download_timeout: Duration::from_secs(5),
    }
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
    assert_eq!(cfg.capture_timeout, Duration::from_secs(35));
    assert_eq!(cfg.download_timeout, Duration::from_secs(300));
    assert_eq!(VENDOR_ID, 0x04A9);
}

#[tokio::test]
async fn run_connects_streams_live_view_pumps_events_and_cleans_up() {
    let sim_cfg = SimCanonConfig {
        warm_up_codes: vec![response::EVF_NOT_READY, response::DEVICE_BUSY],
        ..SimCanonConfig::default()
    };
    let expected_jpeg = sim_cfg.live_view_jpeg.clone();
    let mut session = SimCanonSession::new(sim_cfg);

    let frame = CanonCamera::run(&mut session, fast_config(), async |cam| {
        assert_eq!(cam.device_info().manufacturer, "Canon Inc.");
        assert_eq!(cam.device_info().model, "EOS Simulated");
        assert!(cam.capabilities().live_view);
        assert!(cam.capabilities().still_capture);
        assert!(cam.capabilities().partial_object_ex);
        assert_eq!(cam.evf_mode(), 1);
        assert_eq!(cam.evf_output(), evf_output::PC);
        assert_eq!(cam.battery_level(), None);

        let events = cam.pump_events().await.unwrap();
        assert_eq!(
            events,
            vec![CanonEvent::PropertyChanged {
                code: prop::BATTERY_LEVEL,
                value: 100,
            }]
        );
        assert_eq!(cam.battery_level(), Some(100));

        cam.next_live_view_frame().await
    })
    .await
    .unwrap();

    assert_eq!(frame, expected_jpeg);
    assert!(!session.is_open());
    assert_eq!(session.close_count(), 1);
    assert_eq!(session.remote_mode(), 1);
    assert_eq!(session.event_mode(), 1);
    assert_eq!(session.evf_mode(), 1);
    assert_eq!(session.evf_output(), evf_output::OFF);
    assert_eq!(session.commands()[0].operation, op::SET_REMOTE_MODE);
    assert_eq!(session.commands()[1].operation, op::SET_EVENT_MODE);
    assert_eq!(
        session.commands()[2].operation,
        op::SET_DEVICE_PROP_VALUE_EX
    );
    assert_eq!(
        session.commands()[3].operation,
        op::SET_DEVICE_PROP_VALUE_EX
    );
    assert_eq!(
        session.commands().last().unwrap().operation,
        op::SET_DEVICE_PROP_VALUE_EX
    );

    // Also run with battery_level = None and noop_body to verify empty initial events.
    let mut no_battery = SimCanonSession::new(SimCanonConfig {
        battery_level: None,
        ..SimCanonConfig::default()
    });
    CanonCamera::run(&mut no_battery, fast_config(), noop_body)
        .await
        .unwrap();
    assert_eq!(no_battery.close_count(), 1);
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
        let mut session = SimCanonSession::new(SimCanonConfig {
            fail_prop: Some((
                prop_code,
                val,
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
        let property_commands = session
            .commands()
            .iter()
            .filter(|cmd| cmd.operation == op::SET_DEVICE_PROP_VALUE_EX)
            .count();
        assert_eq!(
            property_commands,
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
        release_on_failure: Some((
            release::HALF_PRESS,
            SessionError::Transport(TransportError::Disconnected),
        )),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(sim_cfg);

    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Transport(TransportError::Disconnected))
    );
    assert_eq!(session.close_count(), 1);
    assert_eq!(session.evf_output(), evf_output::PC);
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
async fn pump_events_updates_evf_and_propagates_session_and_stream_errors() {
    let mut session = SimCanonSession::new(SimCanonConfig::default());
    session.push_property_changed(prop::EVF_OUTPUT_DEVICE, evf_output::TFT);
    session.push_property_changed(prop::EVF_MODE, 0);
    session.push_property_changed(DevicePropCode(0xD199), 7);
    let mut unknown = Vec::new();
    unknown.extend_from_slice(&8u32.to_le_bytes());
    unknown.extend_from_slice(&0xC199u32.to_le_bytes());
    session.push_raw_events(&unknown);

    CanonCamera::run(&mut session, fast_config(), async |cam| {
        let events = cam.pump_events().await.unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(cam.evf_output(), evf_output::TFT);
        assert_eq!(cam.evf_mode(), 0);
        assert_eq!(cam.battery_level(), Some(100));
        Ok(())
    })
    .await
    .unwrap();

    let mut corrupt = SimCanonSession::new(SimCanonConfig::default());
    corrupt.push_raw_events(&3u32.to_le_bytes());
    let err = CanonCamera::run(&mut corrupt, fast_config(), async |cam| {
        cam.pump_events().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::EventStream(EventStreamError::InvalidRecordSize { size: 3 })
    );

    let mut event_tx_fail = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((
            op::GET_EVENT_DATA,
            SessionError::Transport(TransportError::Timeout),
        )),
        ..SimCanonConfig::default()
    });
    let err = CanonCamera::run(&mut event_tx_fail, fast_config(), async |cam| {
        cam.pump_events().await
    })
    .await
    .unwrap_err();
    assert_eq!(
        err,
        CanonError::Session(SessionError::Transport(TransportError::Timeout))
    );
}

#[tokio::test]
async fn capture_still_downloads_ex_and_ex64_and_redacts_debug() {
    let sim_cfg = SimCanonConfig {
        capture_delay_polls: 2,
        ..SimCanonConfig::default()
    };
    let expected = sim_cfg.still_jpeg.clone();
    let mut session = SimCanonSession::new(sim_cfg);
    let mut unknown = Vec::new();
    unknown.extend_from_slice(&8u32.to_le_bytes());
    unknown.extend_from_slice(&0xC1AAu32.to_le_bytes());
    session.push_raw_events(&unknown);

    let image = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(image.handle, 0x0001_0001);
    assert_eq!(image.format, 0x3801);
    assert_eq!(image.data, expected);
    assert!(!session.half_pressed());
    assert!(!session.full_pressed());

    let debug = format!("{image:?}");
    assert!(debug.contains("CapturedImage"));
    assert!(debug.contains("0x00010001"));
    assert!(debug.contains("0x3801"));
    assert!(debug.contains(&format!("bytes: {}", expected.len())));
    assert!(!debug.contains("170"));

    let ex64_cfg = SimCanonConfig {
        still_event_64: true,
        still_format: 0xB108,
        ..SimCanonConfig::default()
    };
    let mut session64 = SimCanonSession::new(ex64_cfg);
    let image64 = CanonCamera::run(&mut session64, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap();
    assert_eq!(image64.format, 0xB108);
}

#[tokio::test]
async fn capture_still_handles_unsupported_and_movie_mode_refusals() {
    let mut no_capture = SimCanonConfig::default();
    no_capture
        .device_info
        .operations_supported
        .retain(|c| c.0 != op::REMOTE_RELEASE_ON);
    let mut session = SimCanonSession::new(no_capture);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert_eq!(err, CanonError::CaptureUnsupported);

    for (stage, refusal_code) in [
        (release::HALF_PRESS, ResponseCode::ACCESS_DENIED.code()),
        (release::FULL_PRESS, ResponseCode::DEVICE_BUSY.code()),
        (release::HALF_PRESS, ResponseCode::GENERAL_ERROR.code()),
        (release::FULL_PRESS, response::EVF_NOT_READY),
    ] {
        let movie = SimCanonConfig {
            release_on_failure: Some((
                stage,
                SessionError::Response {
                    code: refusal_code,
                    params: Vec::new(),
                },
            )),
            ..SimCanonConfig::default()
        };
        let mut session = SimCanonSession::new(movie);
        let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            CanonError::CaptureRefused {
                operation: "remote_release_on",
                code: refusal_code,
            }
        );
        let release_offs = session
            .commands()
            .iter()
            .filter(|cmd| cmd.operation == op::REMOTE_RELEASE_OFF)
            .count();
        assert_eq!(release_offs, 2);
    }
}

#[tokio::test]
async fn capture_still_propagates_fatal_press_release_wait_download_and_timeout() {
    let unsupported_press = SimCanonConfig {
        release_on_failure: Some((
            release::HALF_PRESS,
            SessionError::Response {
                code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
                params: Vec::new(),
            },
        )),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(unsupported_press);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(SessionError::Response {
            code: ResponseCode::OPERATION_NOT_SUPPORTED.code(),
            params: Vec::new(),
        })
    );

    let stuck_release = SimCanonConfig {
        release_off_failure: Some(SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        }),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(stuck_release);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        })
    );

    let double_fail = SimCanonConfig {
        release_on_failure: Some((
            release::HALF_PRESS,
            SessionError::Response {
                code: ResponseCode::ACCESS_DENIED.code(),
                params: Vec::new(),
            },
        )),
        release_off_failure: Some(SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        }),
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(double_fail);
    assert_eq!(
        CanonCamera::run(&mut session, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(SessionError::Response {
            code: ResponseCode::GENERAL_ERROR.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .commands()
            .iter()
            .filter(|cmd| cmd.operation == op::REMOTE_RELEASE_OFF)
            .count(),
        2
    );
}

#[tokio::test]
async fn capture_still_propagates_wait_download_and_timeout() {
    // Error while waiting for ObjectAdded in GetEventData
    let mut wait_err = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((
            op::GET_EVENT_DATA,
            SessionError::Transport(TransportError::Disconnected),
        )),
        ..SimCanonConfig::default()
    });
    assert_eq!(
        CanonCamera::run(&mut wait_err, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(SessionError::Transport(TransportError::Disconnected))
    );

    // Error downloading captured still via GetObject
    let mut dl_err = SimCanonSession::new(SimCanonConfig {
        fail_operation: Some((
            op::GET_OBJECT,
            SessionError::Transport(TransportError::Timeout),
        )),
        ..SimCanonConfig::default()
    });
    assert_eq!(
        CanonCamera::run(&mut dl_err, fast_config(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err(),
        CanonError::Session(SessionError::Transport(TransportError::Timeout))
    );

    reset_clock();
    let never_arrives = SimCanonConfig {
        capture_delay_polls: u32::MAX,
        ..SimCanonConfig::default()
    };
    let mut session = SimCanonSession::new(never_arrives).with_clock(stepping_clock);
    let err = CanonCamera::run(&mut session, fast_config(), async |cam| {
        cam.capture_still().await
    })
    .await
    .unwrap_err();
    assert!(matches!(err, CanonError::CaptureTimeout { waited } if !waited.is_zero()));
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
        session
            .transaction(op::REMOTE_RELEASE_ON, &[99], None)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .transaction(op::REMOTE_RELEASE_OFF, &[99], None)
            .await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session.transaction(op::GET_OBJECT, &[], None).await,
        Err(SessionError::Response {
            code: ResponseCode::INVALID_PARAMETER.code(),
            params: Vec::new(),
        })
    );
    assert_eq!(
        session
            .transaction(op::GET_OBJECT, &[0xDEAD_BEEF], None)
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
