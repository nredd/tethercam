//! Driver tests against the simulated Sony body, for both protocol generations.
//!
//! References:
//! - Sony SDIO behavior documented in `docs/architecture.md`.

use std::time::{Duration, Instant};

use super::*;
use crate::ptp::session::{RetryBudget, Session, SessionConfig, SessionError};
use crate::ptp::{DevicePropCode, Value};
use crate::transport::sim::sony::{
    Autofocus, Defect, LiveViewMode, Priority, Shutter, SilentWrites, SonySimConfig, Version300,
    sony_camera,
};
use crate::transport::sim::{Fault, SimCamera};
use crate::transport::{Endpoint, TransportError};

/// One body for both successful handshakes and failures that never invoke the body.
async fn connected(_: &mut SonyCamera<'_, Session<SimCamera>>) -> Result<(), SonyError> {
    Ok(())
}

/// Share the frame operation across successful handshakes and early disconnects.
async fn frame(camera: &mut SonyCamera<'_, Session<SimCamera>>) -> Result<Vec<u8>, SonyError> {
    camera.fetch_live_view_frame().await
}

/// Recognize codec failures without an unreachable match arm at every assertion site.
fn is_codec_error(error: &SonyError) -> bool {
    matches!(error, SonyError::Codec(_))
}

/// Extract the retry count while retaining a testable unexpected-variant result.
fn unavailable_attempts(error: &SonyError) -> Option<u32> {
    match error {
        SonyError::ExtInfoUnavailable { attempts } => Some(*attempts),
        _ => None,
    }
}

#[test]
fn error_assertion_helpers_reject_unexpected_variants() {
    assert!(!is_codec_error(&SonyError::LiveViewNotReady));
    assert_eq!(unavailable_attempts(&SonyError::LiveViewNotReady), None);
}

fn session(sim: SonySimConfig) -> Session<SimCamera> {
    Session::new(sony_camera(sim), SessionConfig::default())
}

fn fast() -> SonyConfig {
    SonyConfig {
        poll_interval: Duration::ZERO,
        ..SonyConfig::default()
    }
}

fn body(version: u16) -> SonySimConfig {
    SonySimConfig {
        max_version: version,
        ..SonySimConfig::default()
    }
}

/// Command codes the camera received, in order.
fn codes(session: &Session<SimCamera>) -> Vec<u16> {
    session
        .transport()
        .commands()
        .iter()
        .map(|c| c.code)
        .collect()
}

fn assert_closed(session: &Session<SimCamera>) {
    assert!(!session.is_open());
    assert!(!session.transport().session_open());
    assert!(!session.transport().is_wedged());
}

#[tokio::test]
async fn handshake_negotiates_down_to_an_older_body() {
    let mut session = session(body(200));
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        assert_eq!(camera.device_info().model, "ILCE-SIM");
        assert_eq!(camera.ext_info().version, 200);
        assert_eq!(camera.quirks(), Quirks::default());
        let caps = camera.capabilities();
        assert_eq!(caps.protocol(), Protocol::V200);
        for capability in [
            Capability::LiveView,
            Capability::StillCapture,
            Capability::SetProperty,
            Capability::Battery,
            Capability::PriorityMode,
        ] {
            assert!(caps.supports(capability), "{capability:?}");
        }
        // 2.00 lists the controls inside the property stream, with a single enum list.
        assert!(camera.properties().contains(prop::SHUTTER_FULL_PRESS));
        let aspect = camera.properties().get(DevicePropCode(0xD211)).unwrap();
        assert_eq!(
            aspect.form,
            SonyForm::Enumeration {
                settable: vec![Value::UInt8(1), Value::UInt8(2)],
                reported: Vec::new(),
            }
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        codes(&session),
        [
            0x1002, 0x1001, 0x9201, 0x9201, 0x9202, 0x9201, 0x9209, 0x9205, 0x1003
        ]
    );
    let commands = session.transport().commands();
    assert_eq!(commands[2].params, [1, 0, 0]);
    assert_eq!(commands[3].params, [2, 0, 0]);
    assert_eq!(commands[4].params, [300, 1]);
    assert_eq!(commands[5].params, [3, 0, 0]);
    assert_eq!(commands[6].params, Vec::<u32>::new());
    assert_eq!(commands[7].params, [0xD25A]);
    // Priority mode is written as the declared `INT8`, value 1.
    assert_eq!(session.transport().received_data(), [vec![1]]);
    assert_closed(&session);
}

#[tokio::test]
async fn handshake_with_a_newer_body_uses_the_3_00_layout() {
    let mut session = session(body(300));
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.protocol(), Protocol::V300);
        assert!(!camera.properties().contains(prop::SHUTTER_FULL_PRESS));
        let aspect = camera.properties().get(DevicePropCode(0xD211)).unwrap();
        assert_eq!(
            aspect.form,
            SonyForm::Enumeration {
                settable: vec![Value::UInt8(1), Value::UInt8(2)],
                reported: vec![Value::UInt8(1), Value::UInt8(2)],
            }
        );
        assert!(camera.capabilities().supports(Capability::StillCapture));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().commands()[6].params, [0, 1]);
    assert_closed(&session);
}

#[tokio::test]
async fn a_body_can_be_asked_for_the_older_generation() {
    let mut session = session(body(300));
    let config = SonyConfig {
        protocol: Protocol::V200,
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().commands()[4].params, [200, 1]);
}

#[tokio::test]
async fn ext_info_is_retried_while_busy_or_empty() {
    let sim = SonySimConfig {
        ext_info_busy: 2,
        ext_info_empty: 2,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), connected)
        .await
        .unwrap();
    assert_eq!(codes(&session).iter().filter(|c| **c == 0x9202).count(), 5);
    assert_closed(&session);
}

#[tokio::test]
async fn ext_info_gives_up_and_the_session_still_closes() {
    let sim = SonySimConfig {
        ext_info_empty: 9,
        ..body(200)
    };
    let mut session = session(sim);
    let config = SonyConfig {
        protocol: Protocol::V200,
        ext_info_attempts: 3,
        ..fast()
    };
    let result = SonyCamera::run(&mut session, config, connected).await;
    assert_eq!(result, Err(SonyError::ExtInfoUnavailable { attempts: 3 }));
    assert_eq!(codes(&session).iter().filter(|c| **c == 0x9202).count(), 3);
    assert_closed(&session);
}

#[tokio::test]
async fn ext_info_transport_failure_is_not_retried() {
    let mut camera = sony_camera(body(200));
    // OpenSession, GetDeviceInfo (data + response), phase 1, phase 2 (data + response each),
    // then the ext-info data phase is read number 7.
    camera.inject(Endpoint::BulkIn, 7, Fault::Timeout);
    let mut session = Session::new(camera, SessionConfig::default());
    let config = SonyConfig {
        protocol: Protocol::V200,
        ..fast()
    };
    let result = SonyCamera::run(&mut session, config, connected).await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Timeout
        )))
    );
    assert_eq!(codes(&session).iter().filter(|c| **c == 0x9202).count(), 1);
    assert_closed(&session);
}

#[tokio::test]
async fn a_body_outside_pc_remote_mode_is_refused() {
    let sim = SonySimConfig {
        advertise_sdio: false,
        ..body(200)
    };
    let mut session = session(sim);
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert_eq!(result, Err(SonyError::SdioUnsupported));
    assert_eq!(codes(&session), [0x1002, 0x1001, 0x1003]);
    assert_closed(&session);
}

#[tokio::test]
async fn an_undocumented_old_protocol_is_refused() {
    let mut session = session(body(150));
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert_eq!(result, Err(SonyError::UnsupportedProtocol(150)));
    assert_closed(&session);
}

#[tokio::test]
async fn the_body_error_wins_over_a_clean_close() {
    let mut session = session(body(200));
    let result: Result<(), SonyError> = SonyCamera::run(&mut session, fast(), async |_| {
        Err(SonyError::LiveViewNotReady)
    })
    .await;
    assert_eq!(result, Err(SonyError::LiveViewNotReady));
    assert_closed(&session);
}

#[tokio::test]
async fn set_property_round_trips_through_the_change_event() {
    for version in [200, 300] {
        let mut session = session(body(version));
        SonyCamera::run(&mut session, fast(), async |camera| {
            let aspect = DevicePropCode(0xD211);
            assert_eq!(camera.properties().integer(aspect), Some(0));
            camera.refresh_properties().await.unwrap();
            assert_eq!(camera.properties().integer(aspect), Some(0));
            // The handshake wrote priority mode, and the camera confirmed it with an event.
            assert_eq!(
                camera.pump_events().await.unwrap(),
                [SonyEvent::PropertyChanged(prop::PRIORITY_MODE)]
            );
            camera.set_property(aspect, &Value::UInt8(1)).await.unwrap();
            let events = camera.pump_events().await.unwrap();
            assert_eq!(events, [SonyEvent::PropertyChanged(aspect)]);
            assert_eq!(camera.properties().integer(aspect), Some(1));
            camera
                .set_property(DevicePropCode(0xD1CF), &Value::String("tethercam".into()))
                .await
                .unwrap();
            assert_eq!(camera.pump_events().await.unwrap().len(), 1);
            assert_eq!(camera.pump_events().await.unwrap(), Vec::<SonyEvent>::new());
            Ok(())
        })
        .await
        .unwrap();
        assert_closed(&session);
    }
}

#[tokio::test]
async fn set_property_validates_before_sending() {
    let mut session = session(body(200));
    SonyCamera::run(&mut session, fast(), async |camera| {
        let unknown = DevicePropCode(0xD999);
        assert_eq!(
            camera.set_property(unknown, &Value::UInt8(1)).await,
            Err(SonyError::UnknownProperty(unknown))
        );
        assert_eq!(
            camera
                .set_property(prop::LIVE_VIEW_STATUS, &Value::UInt8(1))
                .await,
            Err(SonyError::NotWritable(prop::LIVE_VIEW_STATUS))
        );
        assert_eq!(
            camera
                .set_property(DevicePropCode(0xD211), &Value::UInt16(1))
                .await,
            Err(SonyError::TypeMismatch {
                code: DevicePropCode(0xD211),
                expected: 0x0002,
                actual: 0x0004,
            })
        );
        let too_long = Value::String("x".repeat(300));
        assert!(is_codec_error(
            &camera
                .set_property(DevicePropCode(0xD1CF), &too_long)
                .await
                .unwrap_err()
        ));
        Ok(())
    })
    .await
    .unwrap();
    // Only the handshake wrote anything.
    assert_eq!(session.transport().received_data().len(), 1);
    assert_closed(&session);
}

#[tokio::test]
async fn control_rejects_unlisted_codes_and_unencodable_values() {
    let mut session = session(body(200));
    SonyCamera::run(&mut session, fast(), async |camera| {
        let unknown = DevicePropCode(0xD999);
        assert_eq!(
            camera.control(unknown, &Value::UInt16(2)).await,
            Err(SonyError::UnsupportedControl(unknown))
        );
        assert!(is_codec_error(
            &camera
                .control(prop::SHUTTER_HALF_PRESS, &Value::String("x".repeat(300)))
                .await
                .unwrap_err()
        ));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn live_view_waits_for_ready_then_hands_out_frames() {
    for version in [200, 300] {
        let jpeg = vec![0xFF, 0xD8, 7, 7, 7, 0xFF, 0xD9];
        let sim = SonySimConfig {
            live_view_jpeg: jpeg.clone(),
            ..body(version)
        };
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            // Right after connecting: not ready, and property values read as zero.
            assert_eq!(frame(camera).await, Err(SonyError::LiveViewNotReady));
            assert_eq!(camera.properties().integer(prop::LIVE_VIEW_STATUS), Some(0));
            assert_eq!(camera.battery().unwrap().percent, Some(0));
            camera.wait_live_view_ready().await.unwrap();
            assert_eq!(camera.properties().integer(prop::LIVE_VIEW_STATUS), Some(1));
            for _ in 0..3 {
                assert_eq!(camera.next_live_view_frame().await.unwrap(), jpeg);
            }
            let battery = camera.battery().unwrap();
            assert_eq!(battery.percent, Some(80));
            assert_eq!(battery.source, PowerSource::Usb);
            Ok(())
        })
        .await
        .unwrap();
        assert_closed(&session);
    }
}

#[tokio::test]
async fn live_view_retries_denied_fetches_within_its_budget() {
    let sim = SonySimConfig {
        live_view_denied: 3,
        warmup_reads: 0,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(camera.next_live_view_frame().await.is_ok());
        Ok(())
    })
    .await
    .unwrap();
    let fetches = codes(&session).iter().filter(|c| **c == 0x1009).count();
    assert_eq!(fetches, 4);
}

#[tokio::test(start_paused = true)]
async fn live_view_budget_runs_out_unless_the_model_quirk_extends_it() {
    for (model, succeeds) in [("ILCE-9999", false), ("ZV-1", true)] {
        let sim = SonySimConfig {
            model: model.to_owned(),
            live_view_denied: 5,
            warmup_reads: 0,
            ..body(200)
        };
        let mut session = session(sim).with_clock(|| tokio::time::Instant::now().into_std());
        let config = SonyConfig {
            live_view_timeout: Duration::from_millis(12),
            poll_interval: Duration::from_millis(5),
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            let frame = camera.next_live_view_frame().await;
            if succeeds {
                assert!(frame.is_ok());
            } else {
                assert_eq!(frame, Err(SonyError::LiveViewNotReady));
            }
            Ok(())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn live_view_readiness_errors() {
    let cases = [
        (LiveViewMode::Unsupported, 2, SonyError::LiveViewUnsupported),
        (LiveViewMode::Absent, 2, SonyError::LiveViewUnsupported),
        (LiveViewMode::Works, u32::MAX, SonyError::LiveViewNotReady),
    ];
    for (live_view, warmup_reads, expected) in cases {
        let sim = SonySimConfig {
            warmup_reads,
            live_view,
            ..body(200)
        };
        ELAPSED.set(Duration::ZERO);
        let mut session = session(sim).with_clock(ticking_now);
        // Only the never-ready case needs a short deadline; the others answer at once.
        let config = SonyConfig {
            live_view_ready_timeout: if warmup_reads == u32::MAX {
                Duration::from_millis(20)
            } else {
                Duration::from_secs(10)
            },
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            assert_eq!(camera.wait_live_view_ready().await, Err(expected.clone()));
            Ok(())
        })
        .await
        .unwrap();
        assert_closed(&session);
    }
}

#[tokio::test]
async fn a_malformed_live_view_object_is_an_error() {
    let sim = SonySimConfig {
        live_view_jpeg: vec![1, 2, 3, 4],
        warmup_reads: 0,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.fetch_live_view_frame().await,
            Err(SonyError::LiveView(LiveViewError::NotJpeg))
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn capture_presses_waits_releases_and_downloads() {
    for (version, event) in [(200, true), (300, true), (200, false), (300, false)] {
        let sim = SonySimConfig {
            emit_object_added: event,
            ..body(version)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            assert_eq!(image.info.filename, "DSC00001.JPG");
            assert_eq!(image.info.object_format, 0x3801);
            // The download cleared the camera's memory.
            camera.refresh_properties().await.unwrap();
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            Ok(())
        })
        .await
        .unwrap();
        let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
        // Half press, full press, release full, release half, as `UINT16`.
        assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
        let controls: Vec<u32> = session
            .transport()
            .commands()
            .iter()
            .filter(|c| c.code == 0x9207)
            .map(|c| c.params[0])
            .collect();
        assert_eq!(controls, [0xD2C1, 0xD2C2, 0xD2C2, 0xD2C1]);
        assert_closed(&session);
    }
}

#[tokio::test]
async fn still_downloads_can_outlast_normal_transaction_timeout() {
    for stale_image in [false, true] {
        ELAPSED.set(Duration::ZERO);
        let still = vec![42; 512 * 1024];
        let sim = SonySimConfig {
            warmup_reads: 0,
            stale_image,
            still: still.clone(),
            ..body(200)
        };
        let session_config = SessionConfig {
            transaction_timeout: Duration::from_millis(20),
            ..SessionConfig::default()
        };
        let mut session = Session::new(sony_camera(sim), session_config).with_clock(ticking_now);
        let config = SonyConfig {
            download_timeout: Duration::from_secs(1),
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            let before = ELAPSED.get();
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            assert!(ELAPSED.get().saturating_sub(before) > Duration::from_millis(20));
            assert!(camera.driver.session.is_open());
            assert_eq!(camera.driver.session.transport().reset_count(), 0);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            codes(&session)
                .iter()
                .filter(|c| **c == op::GET_OBJECT)
                .count(),
            if stale_image { 2 } else { 1 }
        );
        assert_eq!(session.transport().reset_count(), 0);
        assert_eq!(codes(&session).last(), Some(&0x1003));
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_discards_a_stale_image_first() {
    let sim = SonySimConfig {
        stale_image: true,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        // Values read as zero until the camera warms up, which would hide the stale image.
        camera.wait_live_view_ready().await.unwrap();
        assert!(camera.capture_still().await.is_ok());
        Ok(())
    })
    .await
    .unwrap();
    let codes = codes(&session);
    let downloads: Vec<usize> = codes
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == op::GET_OBJECT)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(downloads.len(), 2, "one discard, one real download");
    // A late image, e.g. one that landed after an earlier capture timed out, is discarded before
    // the shutter is pressed: it can never be mistaken for the new capture's image.
    let first_press = codes
        .iter()
        .position(|c| *c == op::SDIO_CONTROL_DEVICE)
        .unwrap();
    assert!(downloads[0] < first_press && first_press < downloads[1]);
}

thread_local! {
    /// Fake time elapsed on this test thread.
    static ELAPSED: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

fn fake_now() -> Instant {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BASE.get_or_init(Instant::now) + ELAPSED.get()
}

fn advance(by: Duration) {
    ELAPSED.set(ELAPSED.get() + by);
}

fn ticking_now() -> Instant {
    let now = fake_now();
    advance(Duration::from_millis(1));
    now
}

/// A session whose clock only moves when an idle interrupt read spends its timeout.
fn fake_clock_session(sim: SonySimConfig) -> Session<SimCamera> {
    ELAPSED.set(Duration::ZERO);
    Session::new(
        sony_camera(sim).with_idle_sink(advance),
        SessionConfig::default(),
    )
    .with_clock(fake_now)
}

#[tokio::test]
async fn capture_ends_at_its_deadline_on_the_injected_clock_and_releases_the_shutter() {
    let sim = SonySimConfig {
        shutter: Shutter::NoImage,
        ..body(200)
    };
    let mut session = fake_clock_session(sim);
    let config = SonyConfig {
        capture_timeout: Duration::from_secs(1),
        event_poll_timeout: Duration::from_millis(100),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::from_secs(1)
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    // The one-second wait plus the polls before it, nowhere near the 5 s transfer timeout
    // per poll that real hardware would have charged.
    let elapsed = ELAPSED.get();
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(1500), "{elapsed:?}");
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);
}

#[tokio::test]
async fn event_refresh_is_skipped_after_budget_expires() {
    let mut session = fake_clock_session(body(200));
    let config = SonyConfig {
        event_poll_timeout: Duration::from_millis(50),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        let before = camera.driver.session.transport().commands().len();
        let started = camera.driver.session.now();
        let (events, refreshed) = camera
            .driver
            .pump_events_inner(Some(RetryBudget::new(
                started,
                Duration::from_millis(10),
                Duration::ZERO,
            )))
            .await
            .unwrap();
        assert_eq!(refreshed, None);
        assert_eq!(events, [SonyEvent::PropertyChanged(prop::PRIORITY_MODE)]);
        assert_eq!(camera.driver.session.transport().commands().len(), before);
        assert_eq!(camera.driver.session.transport().reset_count(), 0);
        camera.refresh_properties().await.unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(codes(&session).last(), Some(&0x1003));
    assert_eq!(session.transport().reset_count(), 0);
}

#[tokio::test]
async fn pumping_events_costs_at_most_the_short_poll_timeout() {
    let mut session = fake_clock_session(body(200));
    let config = SonyConfig {
        event_poll_timeout: Duration::from_millis(50),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        camera.wait_live_view_ready().await.unwrap();
        for _ in 0..3 {
            let before = ELAPSED.get();
            camera.next_live_view_frame().await.unwrap();
            camera.pump_events().await.unwrap();
            assert!(ELAPSED.get().saturating_sub(before) <= Duration::from_millis(50));
        }
        Ok(())
    })
    .await
    .unwrap();
    // The session's own 5 s transfer timeout was never charged.
    assert!(ELAPSED.get() < Duration::from_secs(1));
}

#[tokio::test]
async fn capture_needs_the_shutter_controls() {
    let sim = SonySimConfig {
        shutter: Shutter::NoControls,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(!camera.capabilities().supports(Capability::StillCapture));
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureUnsupported)
        );
        Ok(())
    })
    .await
    .unwrap();
}

/// A whole session, for the fault sweep.
async fn workflow(session: &mut Session<SimCamera>) -> Result<(), SonyError> {
    SonyCamera::run(session, fast(), async |camera| {
        camera.wait_live_view_ready().await?;
        camera.next_live_view_frame().await?;
        camera.next_live_view_frame().await?;
        camera
            .set_property(DevicePropCode(0xD211), &Value::UInt8(1))
            .await?;
        camera.pump_events().await?;
        camera.capture_still().await?;
        camera.pump_events().await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn every_failure_point_closes_the_session_cleanly() {
    for (stale_image, emit_object_added, shutter, version_300) in [
        (false, true, Shutter::Works, Version300::Negotiates),
        (true, false, Shutter::Works, Version300::Rejects(0x201D)),
        (false, false, Shutter::AfterRelease, Version300::Stalls),
    ] {
        sweep(stale_image, emit_object_added, shutter, version_300).await;
    }
}

async fn sweep(
    stale_image: bool, emit_object_added: bool, shutter: Shutter, version_300: Version300,
) {
    let faults = [
        Fault::Stall,
        Fault::Timeout,
        Fault::ShortRead(3),
        Fault::Disconnect,
    ];
    let endpoints = [Endpoint::BulkOut, Endpoint::BulkIn, Endpoint::InterruptIn];
    let (mut failures, mut successes) = (0, 0);
    for fault in faults {
        for endpoint in endpoints {
            for after in 0..160 {
                let sim = SonySimConfig {
                    warmup_reads: 1,
                    stale_image,
                    emit_object_added,
                    shutter,
                    version_300,
                    ..body(300)
                };
                let mut camera = sony_camera(sim);
                camera.inject(endpoint, after, fault);
                let mut session = Session::new(camera, SessionConfig::default());
                match workflow(&mut session).await {
                    Ok(()) => successes += 1,
                    Err(_) => failures += 1,
                }
                assert!(!session.is_open(), "{fault:?} {endpoint:?} {after}");
                if fault != Fault::Disconnect {
                    assert!(
                        !session.transport().session_open(),
                        "session left open: {fault:?} {endpoint:?} {after}"
                    );
                    assert!(
                        !session.transport().is_wedged(),
                        "camera wedged: {fault:?} {endpoint:?} {after}"
                    );
                }
            }
        }
    }
    assert!(failures > 100, "{failures} failures");
    assert!(successes > 100, "{successes} successes");
}

#[tokio::test]
async fn zero_wait_budgets_do_not_start_operations() {
    let sim = SonySimConfig {
        shutter: Shutter::NoImage,
        ..body(200)
    };
    let mut session = fake_clock_session(sim);
    let config = SonyConfig {
        live_view_ready_timeout: Duration::ZERO,
        live_view_timeout: Duration::ZERO,
        capture_timeout: Duration::ZERO,
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        let before = camera.driver.session.transport().commands().len();
        assert_eq!(
            camera.wait_live_view_ready().await,
            Err(SonyError::LiveViewNotReady)
        );
        assert_eq!(
            camera.next_live_view_frame().await,
            Err(SonyError::LiveViewNotReady)
        );
        assert_eq!(camera.driver.session.transport().commands().len(), before);
        let capture_start = camera.driver.session.transport().commands().len();
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::ZERO
            })
        );
        let capture_commands = &camera.driver.session.transport().commands()[capture_start..];
        assert_eq!(
            capture_commands.last().unwrap().code,
            op::SDIO_CONTROL_DEVICE
        );
        camera.refresh_properties().await.unwrap();
        assert!(camera.driver.session.is_open());
        assert_eq!(camera.driver.session.transport().reset_count(), 0);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().reset_count(), 0);
    assert_eq!(codes(&session).last(), Some(&0x1003));
    assert_closed(&session);

    let mut session = fake_clock_session(body(200));
    let config = SonyConfig {
        protocol: Protocol::V200,
        ext_info_timeout: Duration::ZERO,
        ..fast()
    };
    assert_eq!(
        SonyCamera::run(&mut session, config, connected).await,
        Err(SonyError::ExtInfoUnavailable { attempts: 0 })
    );
    assert_eq!(ext_info_requests(&session), Vec::<Vec<u32>>::new());
    assert_eq!(session.transport().reset_count(), 0);
    assert_eq!(codes(&session).last(), Some(&0x1003));
    assert_closed(&session);
}

#[tokio::test]
async fn started_transaction_can_finish_after_wait_budget() {
    ELAPSED.set(Duration::ZERO);
    let sim = SonySimConfig {
        warmup_reads: 0,
        ..body(200)
    };
    let mut session = session(sim).with_clock(ticking_now);
    let config = SonyConfig {
        live_view_ready_timeout: Duration::from_millis(2),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        let before = ELAPSED.get();
        camera.wait_live_view_ready().await.unwrap();
        assert!(ELAPSED.get().saturating_sub(before) > Duration::from_millis(2));
        assert_eq!(camera.driver.session.transport().reset_count(), 0);
        assert!(camera.driver.session.is_open());
        camera.refresh_properties().await.unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().reset_count(), 0);
    assert_eq!(codes(&session).last(), Some(&0x1003));
}

#[tokio::test]
async fn slow_wait_transactions_preserve_the_session() {
    for (frame, millis) in [(false, 5), (true, 10), (true, 20)] {
        ELAPSED.set(Duration::ZERO);
        let mut session = session(body(200)).with_clock(ticking_now);
        let config = SonyConfig {
            live_view_ready_timeout: Duration::from_millis(5),
            live_view_timeout: Duration::from_millis(millis),
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            let result = if frame {
                camera.next_live_view_frame().await.map(|_| ())
            } else {
                camera.wait_live_view_ready().await
            };
            assert_eq!(result, Err(SonyError::LiveViewNotReady));
            assert_eq!(camera.driver.session.transport().reset_count(), 0);
            assert!(camera.driver.session.is_open());
            camera.refresh_properties().await.unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(session.transport().reset_count(), 0);
        assert_eq!(codes(&session).last(), Some(&0x1003));
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_consumes_property_refresh_finished_after_deadline() {
    ELAPSED.set(Duration::ZERO);
    let sim = SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::AfterRelease,
        emit_object_added: false,
        ..body(200)
    };
    let still = sim.still.clone();
    let mut session = session(sim).with_clock(ticking_now);
    let config = SonyConfig {
        capture_timeout: Duration::from_millis(5),
        event_poll_timeout: Duration::from_millis(50),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        let image = camera.capture_still().await.unwrap();
        assert_eq!(image.data, still);
        assert_eq!(camera.driver.session.transport().reset_count(), 0);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().reset_count(), 0);
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);
}

#[tokio::test]
async fn capture_budget_covers_event_and_property_reads() {
    for millis in [1, 3, 5, 10, 20, 40] {
        ELAPSED.set(Duration::ZERO);
        let sim = SonySimConfig {
            shutter: Shutter::NoImage,
            ..body(200)
        };
        let mut session = session(sim).with_clock(ticking_now);
        let config = SonyConfig {
            capture_timeout: Duration::from_millis(millis),
            event_poll_timeout: Duration::ZERO,
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            assert_eq!(
                camera.capture_still().await,
                Err(SonyError::CaptureTimeout {
                    timeout: Duration::from_millis(millis)
                })
            );
            assert_eq!(camera.driver.session.transport().reset_count(), 0);
            assert!(camera.driver.session.is_open());
            camera.refresh_properties().await.unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(session.transport().reset_count(), 0);
        assert_eq!(codes(&session).last(), Some(&0x1003));
        assert_closed(&session);
    }
}

#[tokio::test]
async fn a_disconnect_mid_frame_surfaces_and_closes() {
    let sim = SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: vec![0xFF, 0xD8, 9, 0xFF, 0xD9],
        ..body(200)
    };
    let mut camera = sony_camera(sim);
    // Handshake reads: see `ext_info_transport_failure_is_not_retried`, plus phase 3, the
    // property table and the priority write; the live-view data phase is read 13.
    camera.inject(Endpoint::BulkIn, 13, Fault::Disconnect);
    let mut session = Session::new(camera, SessionConfig::default());
    let result = SonyCamera::run(&mut session, fast(), frame).await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert!(!session.is_open());
}

#[tokio::test]
async fn a_garbage_device_info_is_an_error() {
    let camera = sony_camera(body(200)).with_device_info(vec![1, 2, 3]);
    let mut session = Session::new(camera, SessionConfig::default());
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert!(is_codec_error(&result.unwrap_err()));
    assert_closed(&session);
}

#[tokio::test]
async fn a_body_without_priority_mode_is_not_written_to() {
    let sim = SonySimConfig {
        priority: Priority::Absent,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(!camera.capabilities().supports(Capability::PriorityMode));
        Ok(())
    })
    .await
    .unwrap();
    assert!(!codes(&session).contains(&0x9205));
    assert_closed(&session);
}

#[tokio::test]
async fn a_truncated_property_table_is_an_error() {
    let sim = SonySimConfig {
        defect: Defect::TruncatedTable,
        ..body(200)
    };
    let mut session = session(sim);
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert!(is_codec_error(&result.unwrap_err()));
    assert_closed(&session);
}

#[tokio::test]
async fn a_garbage_object_info_fails_the_capture_but_releases_the_shutter() {
    let sim = SonySimConfig {
        defect: Defect::BadObjectInfo,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(is_codec_error(&camera.capture_still().await.unwrap_err()));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(session.transport().received_data().len(), 5);
    assert_closed(&session);
}

#[tokio::test]
async fn capture_waits_for_an_image_that_only_appears_after_release() {
    for emit_object_added in [true, false] {
        let sim = SonySimConfig {
            shutter: Shutter::AfterRelease,
            stale_image: true,
            emit_object_added,
            ..body(200)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            camera.wait_live_view_ready().await.unwrap();
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            Ok(())
        })
        .await
        .unwrap();
        // Stale discard, then the real download, after both releases.
        let order = codes(&session);
        let last_control = order.iter().rposition(|c| *c == 0x9207).unwrap();
        let last_download = order.iter().rposition(|c| *c == 0x1009).unwrap();
        assert!(last_download > last_control);
        assert_closed(&session);
    }
}

/// Commands with this code, in order.
fn ext_info_requests(session: &Session<SimCamera>) -> Vec<Vec<u32>> {
    session
        .transport()
        .commands()
        .iter()
        .filter(|c| c.code == 0x9202)
        .map(|c| c.params.clone())
        .collect()
}

#[tokio::test]
async fn a_rejected_3_00_request_falls_back_to_2_00_on_the_same_session() {
    for response in [0x201D, 0x2005, 0x2002, 0x200F] {
        let sim = SonySimConfig {
            version_300: Version300::Rejects(response),
            ..body(300)
        };
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            assert_eq!(camera.protocol(), Protocol::V200);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            ext_info_requests(&session),
            [[300, 1], [200, 1]],
            "{response:#x}"
        );
        let opens = codes(&session).iter().filter(|c| **c == 0x1002).count();
        assert_eq!(opens, 1, "the session was not abandoned");
        assert_eq!(session.transport().reset_count(), 0);
        assert_closed(&session);
        assert_eq!(*codes(&session).last().unwrap(), 0x1003);
    }
}

#[tokio::test]
async fn a_stalled_3_00_request_is_recovered_and_retried_at_2_00() {
    let sim = SonySimConfig {
        version_300: Version300::Stalls,
        ..body(300)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        assert!(camera.capabilities().supports(Capability::LiveView));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(ext_info_requests(&session), [[300, 1], [200, 1]]);
    // The reset ended the session, so it was reopened and the handshake replayed.
    assert!(session.transport().reset_count() >= 1);
    let opens = codes(&session).iter().filter(|c| **c == 0x1002).count();
    assert_eq!(opens, 2);
    let phases = codes(&session).iter().filter(|c| **c == 0x9201).count();
    assert_eq!(phases, 5, "phases 1 and 2 twice, then 3");
    assert_closed(&session);
}

struct FailResetOnce {
    inner: SimCamera,
    fail_next: bool,
}

impl crate::transport::Transport for FailResetOnce {
    fn bulk_out(
        &mut self, bytes: &[u8], timeout: Duration,
    ) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.inner.bulk_out(bytes, timeout)
    }

    fn bulk_in(
        &mut self, bytes: &mut [u8], timeout: Duration,
    ) -> impl Future<Output = Result<usize, TransportError>> + Send {
        self.inner.bulk_in(bytes, timeout)
    }

    fn interrupt_in(
        &mut self, bytes: &mut [u8], timeout: Duration,
    ) -> impl Future<Output = Result<usize, TransportError>> + Send {
        self.inner.interrupt_in(bytes, timeout)
    }

    fn clear_halt(
        &mut self, endpoint: Endpoint, timeout: Duration,
    ) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.inner.clear_halt(endpoint, timeout)
    }

    async fn reset(&mut self, timeout: Duration) -> Result<(), TransportError> {
        if self.fail_next {
            self.fail_next = false;
            return Err(TransportError::Other("reset failed once".into()));
        }
        self.inner.reset(timeout).await
    }
}

#[tokio::test]
async fn stalled_or_timed_out_3_00_with_failed_settle_reset_recovers_via_close_and_open() {
    for is_timeout in [false, true] {
        let sim = if is_timeout {
            body(300)
        } else {
            SonySimConfig {
                version_300: Version300::Stalls,
                ..body(300)
            }
        };
        let mut camera = sony_camera(sim);
        if is_timeout {
            camera.inject(Endpoint::BulkIn, 7, Fault::Timeout);
        }
        let mut session = Session::new(
            FailResetOnce {
                inner: camera,
                fail_next: true,
            },
            SessionConfig::default(),
        );
        SonyCamera::run(&mut session, fast(), async |camera| {
            assert_eq!(camera.protocol(), Protocol::V200);
            assert!(camera.capabilities().supports(Capability::LiveView));
            Ok(())
        })
        .await
        .unwrap();
        let ext_reqs: Vec<Vec<u32>> = session
            .transport()
            .inner
            .commands()
            .iter()
            .filter(|c| c.code == 0x9202)
            .map(|c| c.params.clone())
            .collect();
        assert_eq!(ext_reqs, [[300, 1], [200, 1]], "is_timeout={is_timeout}");
        let cmd_codes: Vec<u16> = session
            .transport()
            .inner
            .commands()
            .iter()
            .map(|c| c.code)
            .collect();
        assert_eq!(
            cmd_codes.iter().filter(|c| **c == 0x1002).count(),
            2,
            "is_timeout={is_timeout}"
        );
        assert_eq!(
            cmd_codes.iter().filter(|c| **c == 0x9201).count(),
            5,
            "is_timeout={is_timeout}"
        );
        assert!(session.transport().inner.reset_count() >= 1);
        assert!(!session.is_open());
        assert!(!session.transport().inner.session_open());
        assert!(!session.transport().inner.is_wedged());
        assert_eq!(
            session.poll_event().await.unwrap(),
            Some(crate::ptp::session::Event {
                code: crate::sony::codes::event::PROPERTY_CHANGED,
                transaction_id: u32::MAX,
                params: vec![u32::from(crate::sony::codes::prop::PRIORITY_MODE.0)],
            })
        );
    }
}

#[tokio::test]
async fn refusing_both_generations_names_both_attempts() {
    let sim = SonySimConfig {
        version_300: Version300::RefusesAll(0x201D),
        ..body(300)
    };
    let mut session = session(sim);
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    let refusal = || {
        Box::new(SonyError::Session(SessionError::Response {
            code: 0x201D,
            params: Vec::new(),
        }))
    };
    assert_eq!(
        result,
        Err(SonyError::ProtocolRefused {
            requested: Protocol::V300,
            requested_error: refusal(),
            fallback: Protocol::V200,
            fallback_error: refusal(),
        })
    );
    assert_eq!(ext_info_requests(&session), [[300, 1], [200, 1]]);
    assert_closed(&session);
}

#[tokio::test]
async fn starting_at_2_00_makes_a_single_attempt() {
    let config = SonyConfig {
        protocol: Protocol::V200,
        ..fast()
    };
    let sim = SonySimConfig {
        version_300: Version300::Stalls,
        ..body(300)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, config.clone(), async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(ext_info_requests(&session), [[200, 1]]);
    assert_eq!(session.transport().reset_count(), 0);

    let sim = SonySimConfig {
        version_300: Version300::RefusesAll(0x201D),
        ..body(300)
    };
    let mut session = self::session(sim);
    let result = SonyCamera::run(&mut session, config, connected).await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Response {
            code: 0x201D,
            params: Vec::new()
        }))
    );
    assert_eq!(ext_info_requests(&session), [[200, 1]]);
    assert_closed(&session);
}

#[tokio::test]
async fn a_model_quirk_chooses_the_first_generation() {
    let sim = SonySimConfig {
        model: "ILCE-7M3".to_owned(),
        version_300: Version300::Stalls,
        ..body(200)
    };
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.quirks().start_protocol, Some(Protocol::V200));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(ext_info_requests(&session), [[200, 1]]);
    assert_eq!(session.transport().reset_count(), 0);
}

#[tokio::test]
async fn deadline_on_first_version_reopens_and_replays() {
    let mut camera = sony_camera(body(300)).with_idle_sink(advance);
    camera.inject(Endpoint::BulkIn, 7, Fault::Timeout);
    ELAPSED.set(Duration::ZERO);
    let session_config = SessionConfig {
        transaction_timeout: Duration::from_millis(20),
        ..SessionConfig::default()
    };
    let mut session = Session::new(camera, session_config).with_clock(fake_now);
    let config = fast();
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(ext_info_requests(&session), [[300, 1], [200, 1]]);
    assert_eq!(codes(&session).iter().filter(|c| **c == 0x1002).count(), 2);
    assert_eq!(codes(&session).iter().filter(|c| **c == 0x9201).count(), 5);
    assert_closed(&session);
}

#[tokio::test]
async fn malformed_fallback_is_not_a_refusal() {
    let sim = SonySimConfig {
        version_300: Version300::Rejects(0x201D),
        defect: Defect::BadExtInfo,
        ..body(300)
    };
    let mut session = fake_clock_session(sim);
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert!(is_codec_error(&result.unwrap_err()));
    assert_eq!(ext_info_requests(&session), [[300, 1], [200, 1]]);
    assert_eq!(session.transport().reset_count(), 0);
    assert_closed(&session);
}

#[tokio::test]
async fn disconnect_on_fallback_is_not_a_refusal() {
    let sim = SonySimConfig {
        version_300: Version300::Rejects(0x201D),
        ..body(300)
    };
    let mut camera = sony_camera(sim);
    camera.inject(Endpoint::BulkIn, 8, Fault::Disconnect);
    let mut session = Session::new(camera, SessionConfig::default()).with_clock(fake_now);
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert!(!session.is_open());
}

#[tokio::test]
async fn a_disconnect_during_negotiation_is_not_a_refusal() {
    let mut camera = sony_camera(body(300));
    camera.inject(Endpoint::BulkIn, 7, Fault::Disconnect);
    let mut session = Session::new(camera, SessionConfig::default());
    let result = SonyCamera::run(&mut session, fast(), connected).await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert_eq!(ext_info_requests(&session), [[300, 1]]);
}

#[tokio::test]
async fn a_persistently_busy_3_00_request_falls_back_too() {
    let sim = SonySimConfig {
        version_300: Version300::Rejects(0x2019),
        ..body(300)
    };
    let mut session = session(sim);
    let config = SonyConfig {
        ext_info_attempts: 3,
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(camera.protocol(), Protocol::V200);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        ext_info_requests(&session),
        [[300, 1], [300, 1], [300, 1], [200, 1]]
    );
    assert_closed(&session);
}

#[tokio::test]
async fn endless_empty_answers_for_both_generations_name_both_attempts() {
    let sim = SonySimConfig {
        ext_info_empty: u32::MAX,
        ..body(300)
    };
    let mut session = session(sim);
    let config = SonyConfig {
        ext_info_attempts: 2,
        ..fast()
    };
    let unavailable = || Box::new(SonyError::ExtInfoUnavailable { attempts: 2 });
    let result = SonyCamera::run(&mut session, config, connected).await;
    assert_eq!(
        result,
        Err(SonyError::ProtocolRefused {
            requested: Protocol::V300,
            requested_error: unavailable(),
            fallback: Protocol::V200,
            fallback_error: unavailable(),
        })
    );
    assert_closed(&session);
}

#[tokio::test(start_paused = true)]
async fn ext_info_retries_stop_at_their_deadline() {
    let sim = SonySimConfig {
        ext_info_busy: u32::MAX,
        ..body(200)
    };
    let mut session = session(sim).with_clock(|| tokio::time::Instant::now().into_std());
    let config = SonyConfig {
        protocol: Protocol::V200,
        ext_info_attempts: 100_000,
        ext_info_timeout: Duration::from_millis(20),
        poll_interval: Duration::from_millis(5),
        ..fast()
    };
    let result = SonyCamera::run(&mut session, config, connected).await;
    let attempts = unavailable_attempts(&result.unwrap_err()).unwrap();
    assert!((1..1000).contains(&attempts), "{attempts} attempts");
    assert_closed(&session);
}

#[tokio::test]
async fn capture_holds_shutter_until_autofocus_settles_and_fires() {
    for (settled, emit_object_added) in [(2, true), (3, true), (6, false)] {
        let sim = SonySimConfig {
            warmup_reads: 0,
            emit_object_added,
            autofocus: Autofocus::SettlesAfter {
                polls: 3,
                settled,
                fires_while_held: false,
            },
            ..body(200)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            assert_eq!(
                camera.properties().integer(prop::FOCUS_INDICATION),
                Some(i128::from(settled))
            );
            Ok(())
        })
        .await
        .unwrap();
        let commands = session.transport().commands();
        let control_positions: Vec<usize> = commands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.code == op::SDIO_CONTROL_DEVICE)
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(control_positions.len(), 4);
        let full_press = control_positions[1];
        let full_release = control_positions[2];
        let reads_while_held = commands[full_press + 1..full_release]
            .iter()
            .filter(|c| c.code == op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO)
            .count();
        assert!(
            reads_while_held >= 3,
            "shutter held for {reads_while_held} reads"
        );
        let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
        assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_returns_immediately_when_image_appears_during_af_hold() {
    for emit_object_added in [true, false] {
        let sim = SonySimConfig {
            warmup_reads: 0,
            emit_object_added,
            autofocus: Autofocus::SettlesAfter {
                polls: 2,
                settled: 2,
                fires_while_held: true,
            },
            ..body(200)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            Ok(())
        })
        .await
        .unwrap();
        let commands = codes(&session);
        let last_control = commands
            .iter()
            .rposition(|c| *c == op::SDIO_CONTROL_DEVICE)
            .unwrap();
        assert_eq!(
            commands.get(last_control + 1),
            Some(&op::GET_OBJECT_INFO),
            "no wait loop poll after image already appeared during AF hold"
        );
        let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
        assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_releases_shutter_when_af_hold_budget_expires() {
    // 1. Hold budget capped by capture_timeout (< 5 s), releases shutter cleanly.
    let stuck_af = || SonySimConfig {
        warmup_reads: 0,
        autofocus: Autofocus::SettlesAfter {
            polls: u32::MAX,
            settled: 2,
            fires_while_held: false,
        },
        ..body(200)
    };
    let mut session = fake_clock_session(stuck_af());
    let config = SonyConfig {
        capture_timeout: Duration::from_secs(1),
        event_poll_timeout: Duration::from_millis(100),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::from_secs(1)
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    assert!(ELAPSED.get() >= Duration::from_secs(1));
    assert!(ELAPSED.get() < Duration::from_millis(1500));
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);

    // 2. Capture budget larger than 5 s: AF hold stops at 5 s and releases before waiting.
    let mut session = fake_clock_session(stuck_af());
    let config = SonyConfig {
        capture_timeout: Duration::from_secs(8),
        event_poll_timeout: Duration::from_millis(500),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::from_secs(8)
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    assert!(ELAPSED.get() >= Duration::from_secs(8));
    assert!(ELAPSED.get() < Duration::from_millis(9500));
    let commands = codes(&session);
    let last_control = commands
        .iter()
        .rposition(|c| *c == op::SDIO_CONTROL_DEVICE)
        .unwrap();
    let waits_after_release = commands[last_control + 1..]
        .iter()
        .filter(|c| **c == op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO)
        .count();
    assert!(
        waits_after_release > 0,
        "shutter released after 5 s hold while capture wait continued"
    );
    assert_closed(&session);

    // 3. Zero capture_timeout skips the hold loop and still releases both buttons.
    let mut session = fake_clock_session(stuck_af());
    let config = SonyConfig {
        capture_timeout: Duration::ZERO,
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::ZERO
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);

    // 4. Error during AF hold still releases both buttons cleanly.
    let mut camera = sony_camera(stuck_af());
    camera.inject(Endpoint::InterruptIn, 3, Fault::Stall);
    let mut session = Session::new(camera, SessionConfig::default());
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::Session(SessionError::Transport(
                TransportError::Stall
            )))
        );
        Ok(())
    })
    .await
    .unwrap();
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);
}

#[tokio::test]
async fn capture_drains_trailing_objects_in_raw_plus_jpeg() {
    for emit_object_added in [true, false] {
        let sim = SonySimConfig {
            warmup_reads: 0,
            objects_per_shot: 2,
            emit_object_added,
            ..body(200)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let first = camera.capture_still().await.unwrap();
            assert_eq!(first.data, still);
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            let after_first = camera.driver.session.transport().commands().len();
            let second = camera.capture_still().await.unwrap();
            assert_eq!(second.data, still);
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            // Second capture pressed before any download: nothing was stranded from shot 1.
            let second_cmds = &camera.driver.session.transport().commands()[after_first..];
            let first_press = second_cmds
                .iter()
                .position(|c| c.code == op::SDIO_CONTROL_DEVICE)
                .unwrap();
            let first_download = second_cmds
                .iter()
                .position(|c| c.code == op::GET_OBJECT)
                .unwrap();
            assert!(first_press < first_download);
            Ok(())
        })
        .await
        .unwrap();
        let all = codes(&session);
        assert_eq!(all.iter().filter(|c| **c == op::GET_OBJECT).count(), 4);
        assert_eq!(all.iter().filter(|c| **c == op::GET_OBJECT_INFO).count(), 2);
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_drains_multiple_stale_objects_and_bounds_drain_loops() {
    // 1. Two stale objects (e.g. RAW+JPEG left behind) are both drained before pressing.
    let sim = SonySimConfig {
        warmup_reads: 0,
        stale_image: true,
        objects_per_shot: 2,
        ..body(200)
    };
    let still = sim.still.clone();
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        let image = camera.capture_still().await.unwrap();
        assert_eq!(image.data, still);
        assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
        Ok(())
    })
    .await
    .unwrap();
    let all = codes(&session);
    let first_press = all
        .iter()
        .position(|c| *c == op::SDIO_CONTROL_DEVICE)
        .unwrap();
    let downloads: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == op::GET_OBJECT)
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(downloads.len(), 4);
    assert!(downloads[0] < first_press && downloads[1] < first_press);
    assert!(first_press < downloads[2] && downloads[2] < downloads[3]);
    assert_closed(&session);

    // 2. More stale objects than the drain cap times out without pressing the shutter.
    let sim = SonySimConfig {
        warmup_reads: 0,
        stale_image: true,
        objects_per_shot: 6,
        ..body(200)
    };
    let mut session = self::session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: fast().capture_timeout
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    let all = codes(&session);
    assert_eq!(all.iter().filter(|c| **c == op::GET_OBJECT).count(), 4);
    assert!(!all.contains(&op::SDIO_CONTROL_DEVICE));
    assert_closed(&session);

    // 3. Post-download trailing drain also stops at the bound and returns the primary image.
    let sim = SonySimConfig {
        warmup_reads: 0,
        stale_image: false,
        objects_per_shot: 6,
        ..body(200)
    };
    let still = sim.still.clone();
    let mut session = self::session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        let image = camera.capture_still().await.unwrap();
        assert_eq!(image.data, still);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|c| **c == op::GET_OBJECT)
            .count(),
        5,
        "1 primary + 4 bounded trailing drains"
    );
    assert_closed(&session);
}

#[tokio::test]
async fn capture_waits_for_in_progress_memory_before_pressing() {
    // 1. 0xD215 starts at 1 (busy) and flips to 0x8001 (late RAW+JPEG still): wait, drain both
    //    stale objects, then press and capture the new shot.
    for emit_object_added in [true, false] {
        let sim = SonySimConfig {
            warmup_reads: 0,
            initial_busy_polls: 3,
            stale_image: true,
            objects_per_shot: 2,
            emit_object_added,
            ..body(200)
        };
        let still = sim.still.clone();
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let image = camera.capture_still().await.unwrap();
            assert_eq!(image.data, still);
            assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
            Ok(())
        })
        .await
        .unwrap();
        let all = codes(&session);
        let first_press = all
            .iter()
            .position(|c| *c == op::SDIO_CONTROL_DEVICE)
            .unwrap();
        let downloads: Vec<usize> = all
            .iter()
            .enumerate()
            .filter(|(_, c)| **c == op::GET_OBJECT)
            .map(|(idx, _)| idx)
            .collect();
        assert_eq!(downloads.len(), 4);
        assert!(downloads[0] < first_press && downloads[1] < first_press);
        assert!(first_press < downloads[2] && downloads[2] < downloads[3]);
        assert_closed(&session);
    }

    // 2. 0xD215 starts at 1 (busy) and returns to 0 (no late image): wait until idle, then press.
    let sim = SonySimConfig {
        warmup_reads: 0,
        initial_busy_polls: 3,
        stale_image: false,
        ..body(200)
    };
    let still = sim.still.clone();
    let mut session = self::session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        let image = camera.capture_still().await.unwrap();
        assert_eq!(image.data, still);
        assert_eq!(camera.properties().integer(prop::OBJECT_IN_MEMORY), Some(0));
        Ok(())
    })
    .await
    .unwrap();
    let all = codes(&session);
    let first_press = all
        .iter()
        .position(|c| *c == op::SDIO_CONTROL_DEVICE)
        .unwrap();
    let downloads: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == op::GET_OBJECT)
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(downloads.len(), 1);
    assert!(first_press < downloads[0]);
    assert_closed(&session);
}

#[tokio::test]
async fn capture_times_out_without_pressing_when_memory_stays_busy() {
    let busy_forever = || SonySimConfig {
        warmup_reads: 0,
        initial_busy_polls: u32::MAX,
        stale_image: false,
        ..body(200)
    };
    // Budget expires during event poll (sync_properties returns false).
    let mut session = fake_clock_session(busy_forever());
    let config = SonyConfig {
        capture_timeout: Duration::from_millis(200),
        event_poll_timeout: Duration::from_millis(100),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::from_millis(200)
            })
        );
        camera.refresh_properties().await.unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(!codes(&session).contains(&op::SDIO_CONTROL_DEVICE));
    assert_eq!(session.transport().reset_count(), 0);
    assert_closed(&session);

    // Budget expires at the top of the busy loop (zero capture_timeout and ticking clock).
    for (timeout, poll) in [
        (Duration::ZERO, Duration::from_millis(10)),
        (Duration::from_millis(15), Duration::ZERO),
    ] {
        ELAPSED.set(Duration::ZERO);
        let mut session = self::session(busy_forever()).with_clock(ticking_now);
        let config = SonyConfig {
            capture_timeout: timeout,
            event_poll_timeout: poll,
            ..fast()
        };
        SonyCamera::run(&mut session, config, async |camera| {
            assert_eq!(
                camera.capture_still().await,
                Err(SonyError::CaptureTimeout { timeout })
            );
            Ok(())
        })
        .await
        .unwrap();
        assert!(!codes(&session).contains(&op::SDIO_CONTROL_DEVICE));
        assert_closed(&session);
    }
}

#[tokio::test]
async fn capture_propagates_errors_during_settle_and_trailing_drain() {
    // 1. Stall during the busy pre-capture settle poll propagates without pressing the shutter.
    let mut camera = sony_camera(SonySimConfig {
        warmup_reads: 0,
        initial_busy_polls: 3,
        ..body(200)
    });
    camera.inject(Endpoint::InterruptIn, 2, Fault::Stall);
    let mut session = Session::new(camera, SessionConfig::default());
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::Session(SessionError::Transport(
                TransportError::Stall
            )))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert!(!codes(&session).contains(&op::SDIO_CONTROL_DEVICE));
    assert_closed(&session);

    // 2. Disconnect starting the trailing RAW+JPEG object download propagates cleanly.
    let mut camera = sony_camera(SonySimConfig {
        warmup_reads: 0,
        objects_per_shot: 2,
        ..body(200)
    });
    camera.inject(Endpoint::BulkOut, 22, Fault::Disconnect);
    let mut session = Session::new(camera, SessionConfig::default());
    let result = SonyCamera::run(&mut session, fast(), async |camera| {
        camera.capture_still().await.map(|_| ())
    })
    .await;
    assert_eq!(
        result,
        Err(SonyError::Session(SessionError::Transport(
            TransportError::Disconnected
        )))
    );
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|c| **c == op::GET_OBJECT)
            .count(),
        1
    );
    assert_eq!(
        codes(&session).last(),
        Some(&op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO)
    );
    assert!(!session.is_open());

    // 3. Stall draining events after the trailing RAW+JPEG object download propagates cleanly.
    let mut camera = sony_camera(SonySimConfig {
        warmup_reads: 0,
        objects_per_shot: 2,
        ..body(200)
    });
    camera.inject(Endpoint::InterruptIn, 8, Fault::Stall);
    let mut session = Session::new(camera, SessionConfig::default());
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::Session(SessionError::Transport(
                TransportError::Stall
            )))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|c| **c == op::GET_OBJECT)
            .count(),
        2
    );
    assert_closed(&session);
}

#[tokio::test]
async fn drained_late_still_events_never_satisfy_the_next_capture() {
    let sim = SonySimConfig {
        warmup_reads: 0,
        initial_busy_polls: 3,
        stale_image: true,
        objects_per_shot: 2,
        emit_object_added: true,
        shutter: Shutter::NoImage,
        ..body(200)
    };
    let mut session = fake_clock_session(sim);
    let config = SonyConfig {
        capture_timeout: Duration::from_millis(500),
        event_poll_timeout: Duration::from_millis(100),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureTimeout {
                timeout: Duration::from_millis(500)
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    let all = codes(&session);
    let first_press = all
        .iter()
        .position(|c| *c == op::SDIO_CONTROL_DEVICE)
        .unwrap();
    let downloads: Vec<usize> = all
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == op::GET_OBJECT)
        .map(|(idx, _)| idx)
        .collect();
    // Both late objects drained before pressing; zero downloads after pressing.
    assert_eq!(downloads.len(), 2);
    assert!(downloads[0] < first_press && downloads[1] < first_press);
    let writes: Vec<&Vec<u8>> = session.transport().received_data().iter().skip(1).collect();
    assert_eq!(writes, [&vec![2, 0], &vec![2, 0], &vec![1, 0], &vec![1, 0]]);
    assert_closed(&session);
}

#[tokio::test]
async fn capture_refusal_codes_map_to_capture_refused_when_release_succeeds() {
    for code in [0x200F, 0x2019, 0x2002] {
        let sim = SonySimConfig {
            warmup_reads: 0,
            shutter: Shutter::PressRefused(code),
            ..body(200)
        };
        let mut session = session(sim);
        SonyCamera::run(&mut session, fast(), async |camera| {
            let err = camera.capture_still().await.unwrap_err();
            assert_eq!(
                err,
                SonyError::CaptureRefused {
                    operation: "press_and_hold",
                    code,
                }
            );
            assert!(err.to_string().contains("press_and_hold"));
            assert!(err.to_string().contains(&format!("{code:#06x}")));
            // Session stays healthy and live view still works after a non-fatal refusal.
            assert!(camera.next_live_view_frame().await.is_ok());
            Ok(())
        })
        .await
        .unwrap();
        assert_closed(&session);
    }
}

struct SettleRefusalSession {
    inner: Session<SimCamera>,
    refuse_next_prop_read: bool,
    suspend_next_set_prop: bool,
    polled_events: Vec<(Duration, Option<u16>, usize)>,
}

impl crate::ptp::session::PtpSession for SettleRefusalSession {
    fn now(&self) -> Instant {
        self.inner.now()
    }
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }
    fn open(&mut self) -> impl Future<Output = Result<(), SessionError>> + Send {
        self.inner.open()
    }
    fn close(&mut self) -> impl Future<Output = Result<(), SessionError>> + Send {
        self.inner.close()
    }
    fn transaction(
        &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<crate::ptp::session::Outcome, SessionError>> + Send {
        let refuse =
            operation == op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO && self.refuse_next_prop_read;
        if refuse {
            self.refuse_next_prop_read = false;
        }
        let suspend = operation == op::SDIO_SET_EXT_DEVICE_PROP_VALUE && self.suspend_next_set_prop;
        if suspend {
            self.suspend_next_set_prop = false;
        }
        async move {
            if refuse {
                return Err(SessionError::Response {
                    code: 0x2019,
                    params: Vec::new(),
                });
            }
            if suspend {
                let mut yielded = false;
                std::future::poll_fn(|cx| {
                    if yielded {
                        std::task::Poll::Ready(())
                    } else {
                        yielded = true;
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    }
                })
                .await;
            }
            self.inner.transaction(operation, params, data_out).await
        }
    }
    fn transaction_within(
        &mut self, limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
    ) -> impl Future<Output = Result<crate::ptp::session::Outcome, SessionError>> + Send {
        self.inner
            .transaction_within(limit, operation, params, data_out)
    }
    fn get_device_info(&mut self) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send {
        self.inner.get_device_info()
    }
    fn poll_event(
        &mut self,
    ) -> impl Future<Output = Result<Option<crate::ptp::session::Event>, SessionError>> + Send {
        self.inner.poll_event()
    }
    fn poll_event_within(
        &mut self, timeout: Duration,
    ) -> impl Future<Output = Result<Option<crate::ptp::session::Event>, SessionError>> + Send {
        let cmds = self.inner.transport().commands().len();
        let log = &mut self.polled_events;
        let inner = &mut self.inner;
        async move {
            inner.poll_event_within(timeout).await.inspect(|event| {
                log.push((timeout, event.as_ref().map(|e| e.code), cmds));
            })
        }
    }
}

#[tokio::test]
async fn capture_refusal_preserves_fatal_session_error_when_release_fails_or_code_unlisted() {
    // 1. Both press and release refused: preserve fatal SessionError so a wedged shutter is never masked.
    let sim = SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::PressAndReleaseRefused(0x200F),
        ..body(200)
    };
    let mut sess = session(sim);
    SonyCamera::run(&mut sess, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::Session(SessionError::Response {
                code: 0x200F,
                params: Vec::new(),
            }))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&sess);

    // 2. Non-refusal PTP response code (e.g. InvalidParameter 0x201D) stays fatal SessionError.
    let sim = SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::PressRefused(0x201D),
        ..body(200)
    };
    let mut sess = session(sim);
    SonyCamera::run(&mut sess, fast(), async |camera| {
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::Session(SessionError::Response {
                code: 0x201D,
                params: Vec::new(),
            }))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&sess);
}

#[tokio::test]
async fn capture_settle_memory_refusal_maps_to_capture_refused_without_pressing() {
    use crate::ptp::session::PtpSession;

    async fn poll_ref<S: PtpSession>(
        mut s: S,
    ) -> Result<Option<crate::ptp::session::Event>, SessionError> {
        s.poll_event().await
    }

    let mut wrapped = SettleRefusalSession {
        inner: Session::new(
            sony_camera(SonySimConfig {
                warmup_reads: 0,
                ..body(200)
            }),
            SessionConfig::default(),
        ),
        refuse_next_prop_read: false,
        suspend_next_set_prop: false,
        polled_events: Vec::new(),
    };

    SonyCamera::run(&mut wrapped, fast(), async |camera| {
        assert!(PtpSession::is_open(&camera.driver.session));
        let _ = poll_ref(&mut *camera.driver.session).await.unwrap();
        let _ = camera
            .driver
            .session
            .transaction_within(
                Duration::from_secs(1),
                op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO,
                &[],
                None,
            )
            .await
            .unwrap();
        // Pump handshake events first so settle_memory issues an explicit property refresh.
        let _ = camera.pump_events().await.unwrap();
        camera.driver.session.refuse_next_prop_read = true;
        assert_eq!(
            camera.capture_still().await,
            Err(SonyError::CaptureRefused {
                operation: "settle_memory",
                code: 0x2019,
            })
        );
        Ok(())
    })
    .await
    .unwrap();
    assert!(!codes(&wrapped.inner).contains(&op::SDIO_CONTROL_DEVICE));
    assert_closed(&wrapped.inner);
}

#[tokio::test(start_paused = true)]
async fn v300_models_expose_usb_pd_silent_shooting_and_focus_header() {
    // 1. ILCE-7M4: USB-PD capable, USB bus power, controllable Silent Mode & Shutter Type,
    //    and non-empty V300 focus-frame block stripped cleanly from live-view JPEGs.
    let mut a7m4 = SonySimConfig::ilce_7m4();
    let expected_jpeg = a7m4.live_view_jpeg.clone();
    a7m4.warmup_reads = 0;
    a7m4.focus_frame_block = vec![0xAA, 0xBB, 0xCC, 0xDD];
    let mut session = session(a7m4);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.protocol(), Protocol::V300);
        assert!(camera.quirks().usb_pd_capable);
        let caps = camera.capabilities();
        assert!(caps.supports(Capability::SilentShooting));
        assert!(caps.supports(Capability::UsbPowerSupply));

        let usb = camera.usb_power_status();
        assert!(usb.usb_pd_capable);
        assert!(usb.usb_power_active);
        assert!(usb.bus_power_only);
        assert!(usb.is_usb_pd_active());
        assert_eq!(usb.usb_power_supply, Some(2));
        assert_eq!(usb.usb_power_supply_access, Some(PropertyAccess::ReadWrite));

        let initial = camera.silent_shooting().unwrap();
        assert_eq!(initial.silent_mode, Some(SilentMode::Off));
        assert_eq!(initial.shutter_type, Some(ShutterType::Auto));
        assert_eq!(initial.is_silent(), Some(false));

        camera.set_silent_shooting(true).await.unwrap();
        camera.set_silent_shooting(true).await.unwrap();
        assert_eq!(
            camera.pump_events().await.unwrap(),
            [
                SonyEvent::PropertyChanged(prop::PRIORITY_MODE),
                SonyEvent::PropertyChanged(prop::SILENT_MODE),
                SonyEvent::PropertyChanged(prop::SHUTTER_TYPE),
            ]
        );
        let updated = camera.silent_shooting().unwrap();
        assert_eq!(updated.silent_mode, Some(SilentMode::On));
        assert_eq!(updated.shutter_type, Some(ShutterType::Electronic));
        assert_eq!(updated.is_silent(), Some(true));

        let frame = camera.next_live_view_frame().await.unwrap();
        assert_eq!(frame, expected_jpeg);
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);

    // 2. ZV-E10: V300 without USB-PD, standard 5 V USB power, extra live-view wait quirk.
    let mut zve10 = SonySimConfig::zv_e10();
    zve10.warmup_reads = 0;
    zve10.live_view_denied = 5;
    let mut session = self::session(zve10).with_clock(|| tokio::time::Instant::now().into_std());
    let config = SonyConfig {
        live_view_timeout: Duration::from_millis(12),
        poll_interval: Duration::from_millis(5),
        ..fast()
    };
    SonyCamera::run(&mut session, config, async |camera| {
        assert_eq!(camera.protocol(), Protocol::V300);
        assert!(!camera.quirks().usb_pd_capable);
        let usb = camera.usb_power_status();
        assert!(!usb.usb_pd_capable);
        assert!(usb.usb_power_active);
        assert!(!usb.is_usb_pd_active());
        assert!(camera.next_live_view_frame().await.is_ok());
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);
}

#[tokio::test]
async fn v300_a6700_and_fx30_report_pd_power_and_shutter_type() {
    // 3. ILCE-6700: USB-PD + Electronic Shutter already active; disabling updates both
    //    SILENT_MODE and SHUTTER_TYPE coherently and avoids ambiguous mixed state.
    let mut a6700 = SonySimConfig::ilce_6700();
    a6700.warmup_reads = 0;
    let mut session = self::session(a6700);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(camera.usb_power_status().is_usb_pd_active());
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(true));
        camera.set_silent_shooting(false).await.unwrap();
        assert_eq!(
            camera.pump_events().await.unwrap(),
            [
                SonyEvent::PropertyChanged(prop::PRIORITY_MODE),
                SonyEvent::PropertyChanged(prop::SILENT_MODE),
                SonyEvent::PropertyChanged(prop::SHUTTER_TYPE),
            ]
        );
        let off = camera.silent_shooting().unwrap();
        assert_eq!(off.silent_mode, Some(SilentMode::Off));
        assert_eq!(off.shutter_type, Some(ShutterType::Mechanical));
        assert_eq!(off.is_silent(), Some(false));
        // Second call is an idempotent no-op with no new events.
        camera.set_silent_shooting(false).await.unwrap();
        assert_eq!(camera.pump_events().await.unwrap(), []);
        // Re-enabling updates both properties back to Silent / Electronic.
        camera.set_silent_shooting(true).await.unwrap();
        assert_eq!(
            camera.pump_events().await.unwrap(),
            [
                SonyEvent::PropertyChanged(prop::SILENT_MODE),
                SonyEvent::PropertyChanged(prop::SHUTTER_TYPE),
            ]
        );
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(true));
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);

    // 4. ILME-FX30: Cinema Line USB-PD + POWER_SOURCE + CAMERA_POWER_STATUS + DisplayOnly
    //    Electronic Shutter (idempotent `set_silent_shooting(true)` succeeds; `false` refused).
    let mut fx30 = SonySimConfig::ilme_fx30();
    fx30.warmup_reads = 0;
    let mut session = self::session(fx30);
    SonyCamera::run(&mut session, fast(), async |camera| {
        let usb = camera.usb_power_status();
        assert!(usb.is_usb_pd_active());
        assert_eq!(usb.power_source, Some(1));
        assert_eq!(usb.camera_power_status, Some(3));
        assert_eq!(
            usb.usb_power_supply_access,
            Some(PropertyAccess::DisplayOnly)
        );

        let silent = camera.silent_shooting().unwrap();
        assert_eq!(silent.shutter_type, Some(ShutterType::Electronic));
        assert!(!silent.shutter_type_writable);
        assert_eq!(silent.is_silent(), Some(true));
        camera.set_silent_shooting(true).await.unwrap();
        assert_eq!(
            camera.set_silent_shooting(false).await,
            Err(SonyError::NotWritable(prop::SHUTTER_TYPE))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);
}

#[tokio::test]
async fn silent_write_failure_invalidates_cache_and_retry_refreshes_partial_state() {
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    sim.shutter_type_write_refusal = Some(0x200F);
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        for _ in 0..2 {
            assert_eq!(
                camera.set_silent_shooting(true).await,
                Err(SonyError::Session(SessionError::Response {
                    code: 0x200F,
                    params: Vec::new(),
                }))
            );
            assert_eq!(camera.silent_shooting(), None);
            assert!(camera.capabilities().supports(Capability::SilentShooting));
            assert_eq!(
                camera
                    .properties()
                    .get(prop::SILENT_MODE)
                    .map(|p| &p.current),
                Some(&Value::UInt8(2))
            );
            assert_eq!(
                camera
                    .properties()
                    .get(prop::SHUTTER_TYPE)
                    .map(|p| &p.current),
                Some(&Value::UInt8(1))
            );
        }
        let changed = camera.refresh_properties().await.unwrap();
        assert_eq!(changed, []);
        let state = camera.silent_shooting().unwrap();
        assert_eq!(state.silent_mode, Some(SilentMode::On));
        assert_eq!(state.shutter_type, Some(ShutterType::Auto));

        // A subsequent failure again invalidates silent_shooting() while preserving the table,
        // and pump_events() restores it on a pending PropertyChanged refresh.
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::Session(SessionError::Response {
                code: 0x200F,
                params: Vec::new(),
            }))
        );
        assert_eq!(camera.silent_shooting(), None);
        let events = camera.pump_events().await.unwrap();
        assert!(events.contains(&SonyEvent::PropertyChanged(prop::SILENT_MODE)));
        let state = camera.silent_shooting().unwrap();
        assert_eq!(state.silent_mode, Some(SilentMode::On));
        assert_eq!(state.shutter_type, Some(ShutterType::Auto));
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);
}

#[tokio::test]
async fn silent_write_requires_confirmed_state() {
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    sim.silent_writes = SilentWrites::Ignore;
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::SilentStateUnconfirmed)
        );
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(false));
        assert_eq!(
            camera.set_silent_shooting(false).await,
            Err(SonyError::SilentStateUnconfirmed)
        );
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(false));
        Ok(())
    })
    .await
    .unwrap();
    // PRIORITY_MODE (1) + one ignored SILENT_MODE write + one ignored SHUTTER_TYPE write (no duplicates).
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|&&c| c == op::SDIO_SET_EXT_DEVICE_PROP_VALUE)
            .count(),
        3
    );
    assert_closed(&session);

    // A second write that leaves SILENT_MODE in conflict with SHUTTER_TYPE must not return Ok(()).
    let mut conflict = SonySimConfig::ilce_7m4();
    conflict.warmup_reads = 0;
    conflict.silent_writes = SilentWrites::ConflictOnShutterWrite;
    let mut session = self::session(conflict);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::SilentStateUnconfirmed)
        );
        let state = camera.silent_shooting().unwrap();
        assert_eq!(state.silent_mode, Some(SilentMode::Off));
        assert_eq!(state.shutter_type, Some(ShutterType::Electronic));
        assert_eq!(state.is_silent(), None);
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);
}

#[tokio::test]
async fn silent_write_refreshes_after_generic_property_write() {
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        camera
            .set_property(prop::SILENT_MODE, &Value::UInt8(2))
            .await
            .unwrap();
        camera.set_silent_shooting(false).await.unwrap();
        let state = camera.silent_shooting().unwrap();
        assert_eq!(state.silent_mode, Some(SilentMode::Off));
        assert_eq!(state.shutter_type, Some(ShutterType::Mechanical));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn v300_display_only_priority_mode_and_silent_errors() {
    // Display-only PRIORITY_MODE (enabled = 2) is skipped during connect and rejected by set_property.
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    sim.priority_enabled = 2;
    let mut session = session(sim);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert!(!camera.capabilities().supports(Capability::PriorityMode));
        assert_eq!(
            camera
                .set_property(prop::PRIORITY_MODE, &Value::Int8(1))
                .await,
            Err(SonyError::NotWritable(prop::PRIORITY_MODE))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);

    // Body without silent shooting properties returns UnknownProperty(SILENT_MODE).
    let mut v200 = body(200);
    v200.warmup_reads = 0;
    let mut session = self::session(v200);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.silent_shooting(), None);
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::UnknownProperty(prop::SILENT_MODE))
        );
        Ok(())
    })
    .await
    .unwrap();

    // Writable SILENT_MODE whose settable list rejects the requested value returns ValueNotAllowed.
    let mut restricted = SonySimConfig::ilce_7m4();
    restricted.warmup_reads = 0;
    restricted.silent_mode = Some(1);
    restricted.silent_mode_settable = Some(vec![1]);
    restricted.shutter_type = None;
    let mut session = self::session(restricted);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::ValueNotAllowed {
                code: prop::SILENT_MODE
            })
        );
        Ok(())
    })
    .await
    .unwrap();

    // Disabled SILENT_MODE (enabled = 0) with stale target value returns NotWritable, not UnknownProperty.
    let mut disabled = SonySimConfig::ilce_7m4();
    disabled.warmup_reads = 0;
    disabled.silent_mode = Some(2);
    disabled.silent_mode_access = 0;
    disabled.shutter_type = None;
    let mut session = self::session(disabled);
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::NotWritable(prop::SILENT_MODE))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&session);
}

#[tokio::test]
async fn silent_write_refresh_failures_invalidate_cache() {
    // Handshake bulk-out transfers on ILCE-7M4: OpenSession (0), GetDeviceInfo (1),
    // SDIOConnect 1/2 (2, 3), SDIOGetExtDeviceInfo (4), SDIOConnect 3 (5),
    // SDIOGetAllExtDevicePropInfo (6), SDIOSetExtDevicePropValue PRIORITY_MODE cmd+data (7, 8).

    // 1. Initial pre-plan refresh failure (bulk-out 9) invalidates cached silent state and writes nothing.
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    let mut dev = sony_camera(sim.clone());
    dev.inject(Endpoint::BulkOut, 9, Fault::Timeout);
    let mut session = Session::new(dev, SessionConfig::default());
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(false));
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::Session(SessionError::Transport(
                TransportError::Timeout
            )))
        );
        assert_eq!(camera.silent_shooting(), None);
        assert_eq!(
            camera
                .properties()
                .get(prop::SILENT_MODE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );
        assert_eq!(
            camera
                .properties()
                .get(prop::SHUTTER_TYPE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|&&c| c == op::SDIO_SET_EXT_DEVICE_PROP_VALUE)
            .count(),
        1
    );
    assert_closed(&session);

    // 2. Post-write refresh failure (bulk-out 12: after initial refresh at 9 and SILENT_MODE
    //    cmd+data at 10..=11) invalidates cached silent state and stops before SHUTTER_TYPE.
    let mut dev = sony_camera(sim);
    dev.inject(Endpoint::BulkOut, 12, Fault::Timeout);
    let mut session = Session::new(dev, SessionConfig::default());
    SonyCamera::run(&mut session, fast(), async |camera| {
        assert_eq!(
            camera.set_silent_shooting(true).await,
            Err(SonyError::Session(SessionError::Transport(
                TransportError::Timeout
            )))
        );
        assert_eq!(camera.silent_shooting(), None);
        assert_eq!(
            camera
                .properties()
                .get(prop::SILENT_MODE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );
        assert_eq!(
            camera
                .properties()
                .get(prop::SHUTTER_TYPE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        codes(&session)
            .iter()
            .filter(|&&c| c == op::SDIO_SET_EXT_DEVICE_PROP_VALUE)
            .count(),
        2
    );
    assert_closed(&session);
}

#[tokio::test]
async fn silent_write_cancellation_invalidates_cache_before_await() {
    let mut sim = SonySimConfig::ilce_7m4();
    sim.warmup_reads = 0;
    let mut wrapped = SettleRefusalSession {
        inner: Session::new(sony_camera(sim), SessionConfig::default()),
        refuse_next_prop_read: false,
        suspend_next_set_prop: false,
        polled_events: Vec::new(),
    };

    SonyCamera::run(&mut wrapped, fast(), async |camera| {
        assert_eq!(camera.silent_shooting().unwrap().is_silent(), Some(false));
        camera.driver.session.suspend_next_set_prop = true;
        {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let mut write = std::pin::pin!(camera.set_silent_shooting(true));
            assert!(write.as_mut().poll(&mut cx).is_pending());
        }
        // Dropped mid-`set_property`: silent_shooting() is invalidated immediately before `.await`,
        // while the property table remains intact.
        assert_eq!(camera.silent_shooting(), None);
        assert_eq!(
            camera
                .properties()
                .get(prop::SILENT_MODE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );
        assert_eq!(
            camera
                .properties()
                .get(prop::SHUTTER_TYPE)
                .map(|p| &p.current),
            Some(&Value::UInt8(1))
        );

        // A subsequent completed call (also suspending once inside `set_property`) restores state.
        camera.driver.session.suspend_next_set_prop = true;
        camera.set_silent_shooting(true).await.unwrap();
        let state = camera.silent_shooting().unwrap();
        assert_eq!(state.silent_mode, Some(SilentMode::On));
        assert_eq!(state.shutter_type, Some(ShutterType::Electronic));
        assert_eq!(state.is_silent(), Some(true));
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&wrapped.inner);
}

#[tokio::test]
async fn live_view_fetch_next_and_arc_cover_ok_and_errors() {
    let sim = SonySimConfig {
        live_view_denied: 1,
        warmup_reads: 0,
        ..body(200)
    };
    let expected = sim.live_view_jpeg.clone();
    let mut sess = session(sim);
    SonyCamera::run(&mut sess, fast(), async |camera| {
        assert_eq!(
            camera.fetch_live_view_frame().await,
            Err(SonyError::LiveViewNotReady)
        );
        assert_eq!(camera.fetch_live_view_frame().await.unwrap(), expected);
        let arc_frame = camera.next_live_view_arc().await.unwrap();
        assert_eq!(&*arc_frame, expected.as_slice());
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&sess);

    let mut timeout_sess = session(SonySimConfig {
        live_view_denied: 4,
        warmup_reads: 0,
        ..body(200)
    });
    let zero_lv_cfg = SonyConfig {
        live_view_timeout: Duration::ZERO,
        ..fast()
    };
    SonyCamera::run(&mut timeout_sess, zero_lv_cfg, async |camera| {
        assert_eq!(
            camera.next_live_view_arc().await,
            Err(SonyError::LiveViewNotReady)
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&timeout_sess);

    let mut bad_sess = session(SonySimConfig {
        live_view_jpeg: vec![1, 2, 3, 4],
        warmup_reads: 0,
        ..body(200)
    });
    SonyCamera::run(&mut bad_sess, fast(), async |camera| {
        assert_eq!(
            camera.next_live_view_frame().await,
            Err(SonyError::LiveView(LiveViewError::NotJpeg))
        );
        assert_eq!(
            camera.next_live_view_arc().await,
            Err(SonyError::LiveView(LiveViewError::NotJpeg))
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_closed(&bad_sess);
}

#[tokio::test]
async fn capture_still_with_zero_event_poll_timeout_still_polls_and_receives_object_added() {
    let sim = SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::AfterRelease,
        emit_object_added: true,
        ..body(200)
    };
    let expected = sim.still.clone();
    let mut wrapped = SettleRefusalSession {
        inner: Session::new(sony_camera(sim), SessionConfig::default()),
        refuse_next_prop_read: false,
        suspend_next_set_prop: false,
        polled_events: Vec::new(),
    };
    let config = SonyConfig {
        event_poll_timeout: Duration::ZERO,
        ..fast()
    };
    SonyCamera::run(&mut wrapped, config, async |camera| {
        let image = camera.capture_still().await.unwrap();
        assert_eq!(image.data, expected);
        Ok(())
    })
    .await
    .unwrap();
    let get_object_idx = wrapped
        .inner
        .transport()
        .commands()
        .iter()
        .position(|c| c.code == op::GET_OBJECT)
        .unwrap();
    assert!(
        wrapped.polled_events.iter().any(|&(timeout, code, cmds)| {
            timeout == Duration::ZERO && code == Some(event::OBJECT_ADDED) && cmds < get_object_idx
        }),
        "ObjectAdded must be polled before GET_OBJECT: {:?}",
        wrapped.polled_events
    );
    assert_closed(&wrapped.inner);
}
