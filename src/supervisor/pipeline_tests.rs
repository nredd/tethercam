//! Real codec processing, bounded queues, source cancellation and worker failure tests.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[test]
fn rtp_identity_uses_system_entropy_without_identifier_collisions_or_fallbacks() {
    let (configs, timestamp) = stream_configs(&mut |bytes| {
        for (byte, value) in bytes.iter_mut().zip(1_u8..) {
            *byte = value;
        }
        Ok(())
    })
    .unwrap();
    let [main, jpeg_stream, sub_stream] = configs;
    assert_eq!(main.ssrc, 0x0102_0304);
    assert_eq!(jpeg_stream.ssrc, 0x0102_0305);
    assert_eq!(sub_stream.ssrc, 0x0102_0306);
    assert_eq!(
        (
            main.initial_sequence,
            jpeg_stream.initial_sequence,
            sub_stream.initial_sequence,
        ),
        (0x0506, 0x0708, 0x090a)
    );
    assert_eq!(timestamp, 0x0b0c_0d0e);
    assert!(stream_configs(&mut |_| Err(getrandom::Error::UNSUPPORTED)).is_err());
    let (_actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let settings = PipelineSettings::from_streams(&Streams {
        frame_rate: 15,
        bitrate: 100_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    });
    let first_32 = jpeg_payload(jpeg(32, 32));
    assert!(
        Pipeline::prepare_with_streams(
            &first_32,
            &settings,
            control.clone(),
            Err(PipelineError::Random)
        )
        .is_err()
    );
    for bad_idx in 0..3 {
        let mut bad = configs;
        bad[bad_idx].mtu = 0;
        assert!(
            Pipeline::prepare_with_streams(
                &first_32,
                &settings,
                control.clone(),
                Ok((bad, timestamp))
            )
            .is_err()
        );
    }
}

fn jpeg_payload(bytes: impl Into<Arc<[u8]>>) -> FramePayload {
    jpeg_payload_from_bytes(bytes.into())
}

fn session_payload(payload: FramePayload) -> SessionFrame {
    SessionFrame {
        session_gen: 1,
        payload,
    }
}

fn session_frame(bytes: impl Into<Arc<[u8]>>) -> SessionFrame {
    session_payload(jpeg_payload(bytes))
}

#[tokio::test]
async fn input_updates_and_timer_underruns_emit_real_constant_rate_frames() {
    let (mut pipeline, [main, _, _]) = prepared(true);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        let first = main.next_packet().await.unwrap();
        let start = crate::rtp::Header::decode(first.as_bytes())
            .unwrap()
            .timestamp;
        // Updating before the next slot is due must not emit a burst or busy-spin.
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        let mut last = start;
        for _ in 0..10 {
            let packet = main.next_packet().await.unwrap();
            let timestamp = crate::rtp::Header::decode(packet.as_bytes())
                .unwrap()
                .timestamp;
            assert!(timestamp.wrapping_sub(last) <= u32::MAX / 2);
            last = timestamp;
        }
        assert!(last.wrapping_sub(start) > 0);
        control.shutdown();
    });
    result.unwrap();
    assert!(control.counters().frames_served > 0);
}

#[test]
fn stream_subscriptions_keep_demand_epochs_independent() {
    let (pipeline, [main, jpeg, sub]) = prepared(true);
    let demand = &pipeline.control.demand;
    assert_eq!(*demand.borrow(), [0, 0, 0]);
    main.on_first_subscriber();
    assert_eq!(*demand.borrow(), [1, 0, 0]);
    jpeg.on_first_subscriber();
    assert_eq!(*demand.borrow(), [1, 1, 0]);
    sub.on_first_subscriber();
    assert_eq!(*demand.borrow(), [1, 1, 1]);
    main.on_last_unsubscribe();
    assert_eq!(*demand.borrow(), [0, 1, 1]);
    main.on_first_subscriber();
    assert_eq!(*demand.borrow(), [2, 1, 1]);
    jpeg.on_last_unsubscribe();
    assert_eq!(*demand.borrow(), [2, 0, 1]);
    sub.on_last_unsubscribe();
    assert_eq!(*demand.borrow(), [2, 0, 0]);
    main.on_last_unsubscribe();
    assert_eq!(*demand.borrow(), [0, 0, 0]);
}

#[test]
fn pacer_overruns_count_as_drops_only_while_someone_streams() {
    let counters = Counters::new();
    let mut seen = 0;
    account_drops(&counters, true, 3, &mut seen);
    assert_eq!((counters.snapshot().frames_dropped, seen), (3, 3));
    account_drops(&counters, false, 5, &mut seen);
    assert_eq!((counters.snapshot().frames_dropped, seen), (3, 5));
    account_drops(&counters, true, 6, &mut seen);
    assert_eq!((counters.snapshot().frames_dropped, seen), (4, 6));
    account_drops(&counters, true, 2, &mut seen);
    assert_eq!(
        (
            counters.snapshot().frames_dropped,
            counters.snapshot().queue_drops,
            seen
        ),
        (4, 0, 2)
    );
}

fn cancelled_worker(processor: Processor, _tick: WorkTick) -> tokio::task::JoinHandle<Processed> {
    drop(processor);
    let handle = tokio::spawn(std::future::pending::<Processed>());
    handle.abort();
    handle
}

fn delayed_worker(processor: Processor, tick: WorkTick) -> tokio::task::JoinHandle<Processed> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        spawn_worker(processor, tick).await.unwrap()
    })
}

#[tokio::test]
async fn actual_worker_bad_frame_and_cancelled_join_propagate_to_the_pipeline() {
    let (mut pipeline, [main, _, _]) = prepared(true);
    let (tx, rx) = watch::channel(Some(session_frame(b"bad jpeg".as_slice())));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run_with_worker(spawn_worker), async {
        for expected in 1..=MAX_CONSECUTIVE_MALFORMED_FRAMES {
            wait_for_drops(&control, u64::from(expected)).await;
            tx.send_replace(Some(session_frame(b"bad jpeg".as_slice())));
        }
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));

    let (mut pipeline, [main, _, _]) = prepared(true);
    let (_tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    assert!(matches!(
        pipeline.run_with_worker(cancelled_worker).await,
        Err(PipelineError::Worker)
    ));
}

#[tokio::test(start_paused = true)]
async fn shutdown_joins_the_in_flight_real_codec_job() {
    let (mut pipeline, [main, _, _]) = prepared(true);
    let (_tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let started = tokio::time::Instant::now();
    let (result, ()) = tokio::join!(pipeline.run_with_worker(delayed_worker), async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        control.shutdown();
    });
    result.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(
        crate::rtp::Header::decode(main.next_packet().await.unwrap().as_bytes())
            .unwrap()
            .payload_type,
        96
    );
}

use super::*;
use crate::ptp::session::SessionConfig;
use crate::sony::SonyConfig;
use crate::supervisor::{
    Supervisor,
    testing::{Factory, jpeg},
};

fn prepare_streams(
    first: &FramePayload, settings: &Streams, control: Control,
) -> Result<(Pipeline, [Arc<RuntimeSource>; 3]), PipelineError> {
    Pipeline::prepare(first, &PipelineSettings::from_streams(settings), control)
}

fn prepared(h264: bool) -> (Pipeline, [Arc<RuntimeSource>; 3]) {
    let (_actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    prepare_streams(
        &jpeg_payload(jpeg(32, 32)),
        &Streams {
            frame_rate: 15,
            bitrate: 100_000,
            h264,
            mjpeg: true,
            ..Streams::default()
        },
        control,
    )
    .unwrap()
}

#[tokio::test]
async fn source_generations_reject_stale_packets_and_cancellation_is_safe() {
    use std::future::Future;
    let (mut pipeline, [main, jpeg_source, _sub]) = prepared(true);
    assert_eq!(main.track().codec, "H264");
    assert_eq!(jpeg_source.track().payload_type, 26);
    main.on_first_subscriber();
    jpeg_source.on_first_subscriber();
    let frame32 = session_frame(jpeg(32, 32));
    pipeline
        .processor
        .process(Some((&frame32, 0)), None, [1, 1, 0])
        .unwrap();
    main.on_last_unsubscribe();
    main.on_first_subscriber();
    pipeline
        .processor
        .process(Some((&frame32, 6000)), None, [2, 1, 0])
        .unwrap();
    let packet = main.next_packet().await.unwrap();
    assert_eq!(
        crate::rtp::Header::decode(packet.as_bytes())
            .unwrap()
            .timestamp,
        6000
    );
    jpeg_source.on_last_unsubscribe();
    main.epoch.store(u64::MAX, Ordering::Relaxed);
    main.on_first_subscriber();
    assert_eq!(main.epoch.load(Ordering::Relaxed), 1);
    assert_eq!(*main.control.demand.borrow(), [1, 0, 0]);
    main.drain_queued();
    {
        let pending = main.next_packet();
        tokio::pin!(pending);
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    drop(pipeline);
    assert_eq!(main.next_packet().await, None);
}

#[tokio::test]
async fn per_frame_paths_reject_bad_jpeg_and_size_changes_and_drop_on_full() {
    let (mut pipeline, sources) = prepared(true);
    let processor = &mut pipeline.processor;
    let frame32 = session_frame(jpeg(32, 32));
    let frame64 = session_frame(jpeg(64, 64));
    let bad = session_frame(b"bad jpeg".as_slice());
    processor
        .process(Some((&frame32, 0)), Some((&frame32, 0)), [0, 0, 0])
        .unwrap();
    processor
        .process(Some((&frame32, 0)), Some((&frame32, 0)), [1, 1, 1])
        .unwrap();
    processor
        .process(Some((&frame32, 6000)), None, [1, 1, 0])
        .unwrap();
    assert!(
        processor
            .process(Some((&bad, 12000)), None, [1, 0, 0])
            .is_err()
    );
    assert!(
        processor
            .process(Some((&frame64, 12000)), None, [1, 0, 0])
            .is_err()
    );
    assert!(
        processor
            .process(Some((&bad, 12000)), None, [0, 1, 0])
            .is_err()
    );
    assert!(
        processor
            .process(Some((&frame64, 12000)), None, [0, 1, 0])
            .is_err()
    );
    // Hundreds of real encoded frames fill the bounded queue, never an unbounded fixture list.
    for timestamp in 0..600 {
        processor
            .process(Some((&frame32, timestamp)), None, [1, 1, 0])
            .unwrap();
    }
    // Once a queue is full the rest of each frame is discarded and counted, per stream.
    let drops = processor.counters.snapshot();
    assert!(drops.queue_drops >= 1);
    assert!(drops.frames_dropped >= drops.queue_drops);
    assert_eq!(sources[0].queued_len(), 512);
    assert_eq!(sources[1].queued_len(), 512);
    drop(sources);
    processor
        .process(Some((&frame32, 0)), None, [1, 1, 0])
        .unwrap(); // closed receivers are nonblocking too
    let (mut jpeg_only, _) = prepared(false);
    jpeg_only
        .processor
        .process(Some((&frame32, 0)), None, [1, 0, 0])
        .unwrap();
}

#[tokio::test]
async fn invalid_media_and_encoder_configuration_and_worker_failure_are_typed() {
    let (_actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let mut settings = Streams {
        frame_rate: 0,
        bitrate: 100_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };
    let bad_first = jpeg_payload(b"bad".as_slice());
    let ok_32 = jpeg_payload(jpeg(32, 32));
    assert!(prepare_streams(&bad_first, &settings, control.clone()).is_err());
    settings.mjpeg = false;
    assert!(prepare_streams(&bad_first, &settings, control.clone()).is_err());
    settings.mjpeg = true;
    assert!(prepare_streams(&ok_32, &settings, control.clone()).is_err());
    settings.h264 = false;
    let (pipeline, _) = prepare_streams(&ok_32, &settings, control).unwrap();
    assert!(pipeline.run().await.is_err());
    let handle = tokio::spawn(std::future::pending::<(Processor, Result<(), PipelineError>)>());
    handle.abort();
    let result = worker_result(handle.await);
    assert_eq!(
        std::mem::discriminant(&result.err().unwrap()),
        std::mem::discriminant(&PipelineError::Worker)
    );
    let (pipeline, _) = prepared(true);
    pipeline.run().await.unwrap(); // a closed camera frame channel is EOF, not a busy loop
}

async fn wait_for_resolution_changes(control: &Control, expected: u64) {
    for _ in 0..100 {
        if control.counters().resolution_changes == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(control.counters().resolution_changes, expected);
}

#[tokio::test]
async fn valid_mid_stream_resize_reconfigures_in_place_and_invalid_dims_fail_closed() {
    use crate::supervisor::testing::LogCapture;
    use tracing::instrument::WithSubscriber;

    let (mut pipeline, [main, _, _]) = prepared(true);
    let initial_fmtp = main.track().fmtp.unwrap();
    let resizes = Arc::new(StdMutex::new(Vec::new()));
    let resizes_hook = Arc::clone(&resizes);
    pipeline = pipeline.with_reconfigure(move |w, h, sub| {
        assert!(sub.is_none());
        resizes_hook.lock().unwrap().push((w.get(), h.get()));
    });
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    let control = pipeline.control.clone();
    let logs = LogCapture::new();
    let (result, ()) = tokio::join!(pipeline.run().with_subscriber(logs.dispatch()), async {
        // Same size and unreadable header with no subscriber keep the run alive.
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        tx.send_replace(Some(session_frame(b"not a jpeg".as_slice())));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!control.stopping());
        assert_eq!(control.counters().resolution_changes, 0);

        // Valid mid-stream resize without subscribers updates format, TrackInfo and counter.
        tx.send_replace(Some(session_frame(jpeg(64, 48))));
        wait_for_resolution_changes(&control, 1).await;
        assert_eq!(control.published_format(), Some((64, 48)));
        let resized_fmtp = main.track().fmtp.unwrap();
        assert_ne!(resized_fmtp, initial_fmtp);

        // Subscribe and resize again while active: triggering frame encodes immediately as IDR.
        main.on_first_subscriber();
        let _ = main.next_packet().await.unwrap();
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        wait_for_resolution_changes(&control, 2).await;
        assert_eq!(control.published_format(), Some((32, 32)));
        assert_eq!(main.track().fmtp.unwrap(), initial_fmtp);
        let _ = main.next_packet().await.unwrap();
        control.shutdown();
    });
    result.unwrap();
    assert_eq!(*resizes.lock().unwrap(), vec![(64, 48), (32, 32)]);
    assert_eq!(logs.text().matches("stream_resolution_changed").count(), 2);

    // MJPEG-only pipeline without a reconfigure hook also resizes in place.
    let (mut mjpeg_only, [_main, mjpeg, _sub]) = prepared(false);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    mjpeg_only.frames = rx;
    mjpeg.on_first_subscriber();
    let control = mjpeg_only.control.clone();
    let (result, ()) = tokio::join!(mjpeg_only.run(), async {
        let _ = mjpeg.next_packet().await.unwrap();
        tx.send_replace(Some(session_frame(jpeg(64, 48))));
        wait_for_resolution_changes(&control, 1).await;
        assert_eq!(control.published_format(), Some((64, 48)));
        let _ = mjpeg.next_packet().await.unwrap();
        control.shutdown();
    });
    result.unwrap();

    // Invalid mid-stream dimensions (odd H.264 dims, >2040 MJPEG dims) MUST still fail closed
    // even with no subscriber and without invoking the reconfigure callback.
    for bad_frame in [jpeg(33, 33), jpeg(2048, 16)] {
        let (mut pipeline, _sources) = prepared(true);
        let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
        pipeline.frames = rx;
        let control = pipeline.control.clone();
        let (result, ()) = tokio::join!(pipeline.run(), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            tx.send_replace(Some(session_frame(bad_frame)));
        });
        assert!(result.is_err());
        assert_eq!(control.counters().resolution_changes, 0);
        assert_eq!(control.published_format(), Some((32, 32)));
    }
}

#[tokio::test]
async fn the_first_frame_check_agrees_with_prepare_for_every_stream_setting() {
    let frames = [
        jpeg(32, 32),
        jpeg(33, 33),
        b"not a jpeg".to_vec(),
        jpeg(2048, 16),
    ];
    for frame in &frames {
        for (h264, mjpeg) in [(true, true), (true, false), (false, true), (false, false)] {
            let settings = Streams {
                frame_rate: 15,
                bitrate: 100_000,
                h264,
                mjpeg,
                ..Streams::default()
            };
            let (_actor, control) = Supervisor::new(
                Factory::new(Vec::new()),
                SonyConfig::default(),
                SessionConfig::default(),
                Duration::from_millis(10),
            )
            .unwrap();
            let payload = jpeg_payload(frame.clone());
            let prepared = prepare_streams(&payload, &settings, control).map(drop);
            assert_eq!(
                check_first_frame(frame, &settings).is_ok(),
                prepared.is_ok(),
                "h264 {h264} mjpeg {mjpeg} frame {} bytes",
                frame.len()
            );
        }
    }
}

#[tokio::test]
async fn preparing_the_pipeline_publishes_and_updates_the_described_size_for_snapshots() {
    let (pipeline, _sources) = prepared(true);
    assert_eq!(pipeline.control.published_format(), Some((32, 32)));
    assert_eq!(pipeline.control.published_source_format(), Some((32, 32)));
    pipeline.control.publish_format(64, 64);
    assert_eq!(pipeline.control.published_format(), Some((64, 64)));
    assert_eq!(pipeline.control.published_source_format(), Some((64, 64)));
}

fn jpeg_444(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 80);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_1_1);
    encoder
        .encode(
            &vec![127; usize::from(width) * usize::from(height) * 3],
            width,
            height,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
    bytes
}

fn still_settings(h264: bool, mjpeg: bool) -> Streams {
    Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264,
        mjpeg,
        capture_mode: CaptureMode::Still,
        allow_shutter_stream: crate::config::ShutterStreamConsent::Allowed,
        still_interval_ms: 2_000,
        still_stream_max_width: 320,
        still_stream_max_height: 240,
        ..Streams::default()
    }
}

#[tokio::test]
async fn still_mode_downscales_caches_decodes_reencodes_mjpeg_and_publishes_samples() {
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let (actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let _actor = actor.with_sampling(samples_tx, Duration::ZERO);
    control.sample_slot().unwrap().begin_session(1);

    let settings = still_settings(true, true);
    let still_640 = session_frame(jpeg(640, 480));
    let (mut pipeline, [main, mjpeg, _sub]) =
        prepare_streams(&still_640.payload, &settings, control.clone()).unwrap();
    assert_eq!((pipeline.width, pipeline.height), (320, 240));
    assert_eq!(control.published_format(), Some((320, 240)));
    assert_eq!(control.published_source_format(), Some((640, 480)));
    main.on_first_subscriber();
    mjpeg.on_first_subscriber();

    // Duplicate pacer ticks with the same Arc skip both 24 MP decode/downscale and JPEG re-encode.
    for i in 0..5_u32 {
        pipeline
            .processor
            .process(Some((&still_640, i * 6000)), None, [1, 1, 0])
            .unwrap();
    }
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);
    let sampled = samples_rx.borrow_and_update().clone().unwrap();
    assert_eq!(sampled.meta.frame_seq, 1);
    assert_eq!(
        JpegDecoder::dimensions(sampled.payload.bytes()),
        Ok((320, 240))
    );

    // A fresh Arc triggers one new decode/downscale, one JPEG re-encode, and one sample publish.
    let still_640_b = session_frame(jpeg(640, 480));
    pipeline
        .processor
        .process(Some((&still_640_b, 30_000)), None, [1, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 2);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 2);
    assert_eq!(
        samples_rx
            .borrow_and_update()
            .as_ref()
            .unwrap()
            .meta
            .frame_seq,
        2
    );

    // An already-fitting RFC 2435 JPEG (320x240) passes through MJPEG/samples without re-encode.
    let fit_320 = session_frame(jpeg(320, 240));
    pipeline
        .processor
        .process(Some((&fit_320, 36_000)), None, [1, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 3);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 2);

    // A fitting non-RFC-2435 JPEG (4:4:4) is re-encoded once into baseline 4:2:0 for MJPEG.
    let fit_444 = session_frame(jpeg_444(320, 240));
    pipeline
        .processor
        .process(Some((&fit_444, 42_000)), None, [1, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 4);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 3);

    // Bad JPEG on MJPEG-only tick and idle Still detection-sample tick propagate errors cleanly.
    let bad = session_frame(b"not a jpeg".as_slice());
    assert!(
        pipeline
            .processor
            .process(Some((&bad, 48_000)), None, [0, 1, 0])
            .is_err()
    );
    assert!(
        pipeline
            .processor
            .process(Some((&bad, 54_000)), None, [0, 0, 0])
            .is_err()
    );

    // H.264-only without detection samples never re-encodes JPEGs.
    let (_actor2, control2) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let (mut h264_only, _) =
        prepare_streams(&still_640.payload, &still_settings(true, false), control2).unwrap();
    h264_only
        .processor
        .process(Some((&still_640, 0)), None, [1, 0, 0])
        .unwrap();
    assert_eq!(h264_only.processor.cache.decode_count, 1);
    assert_eq!(h264_only.processor.cache.jpeg_reencode_count, 0);
}

#[tokio::test]
async fn still_mode_reconfigure_tracks_source_and_output_dims_and_handles_disconnect() {
    let (_actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let settings = still_settings(true, true);
    let (mut pipeline, [main, _, _]) =
        prepare_streams(&jpeg_payload(jpeg(640, 480)), &settings, control.clone()).unwrap();
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(640, 480))));
    pipeline.frames = rx;
    let (result, ()) = tokio::join!(pipeline.run(), async {
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(control.published_source_format(), Some((640, 480)));
        assert_eq!(control.published_format(), Some((320, 240)));

        // Unreadable header is ignored by maybe_reconfigure.
        tx.send_replace(Some(session_frame(b"not a jpeg".as_slice())));
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(control.counters().resolution_changes, 0);

        // 480x360 also scales to 320x240: updates source_dims without tearing down RTSP.
        tx.send_replace(Some(session_frame(jpeg(480, 360))));
        for _ in 0..50 {
            if control.published_source_format() == Some((480, 360)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(control.published_source_format(), Some((480, 360)));
        assert_eq!(control.published_format(), Some((320, 240)));
        assert_eq!(control.counters().resolution_changes, 0);

        // Live-view fallback (64x48) changes output_dims -> seamless #166 reconfigure.
        tx.send_replace(Some(session_frame(jpeg(64, 48))));
        wait_for_resolution_changes(&control, 1).await;
        assert_eq!(control.published_source_format(), Some((64, 48)));
        assert_eq!(control.published_format(), Some((64, 48)));

        // Camera unplug clears cached frame state cleanly.
        main.on_first_subscriber();
        tx.send_replace(None);
        tokio::time::sleep(Duration::from_millis(15)).await;
        control.shutdown();
    });
    result.unwrap();

    // Out-of-range source dimension returns None from expected_output_dims.
    assert_eq!(
        expected_output_dims(
            Some((320, 240)),
            true,
            true,
            (crate::media::frame::MAX_DIMENSION + 1, 1)
        ),
        None
    );

    // Invalid scale bounds fail validate_first cleanly.
    let mut bad_scale = still_settings(true, false);
    bad_scale.still_stream_max_width = 4;
    assert!(check_first_frame(&jpeg(64, 48), &bad_scale).is_err());
    assert!(check_first_frame(b"bad", &still_settings(true, false)).is_err());
}

/// Build a real decodable Logitech Brio 4K-style MJPEG: 4:2:2 subsampling, DRI restart markers,
/// and 3 distinct DQT tables (`Y = 0`, `Cb = 1`, `Cr = 2` with distinct bytes so `JpegInfo::parse`
/// returns `UnsupportedTableLayout`).
fn brio_3dqt_dri_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 80);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_1);
    encoder.set_restart_interval(4);
    encoder
        .encode(
            &vec![140_u8; usize::from(width) * usize::from(height) * 3],
            width,
            height,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();

    // Locate DQT table 1 bytes (from any DQT segment before SOS) and SOF0.
    let mut pos = 2_usize;
    let mut table1 = None;
    let mut sof_pos = None;
    while pos + 4 <= bytes.len() {
        assert_eq!(bytes[pos], 0xFF);
        let marker = bytes[pos + 1];
        if marker == 0xDA {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]));
        if marker == 0xDB {
            let mut inner = pos + 4;
            let seg_end = pos + 2 + seg_len;
            while inner < seg_end {
                let id = bytes[inner] & 0x0F;
                if id == 1 {
                    table1 = Some(bytes[inner + 1..inner + 65].to_vec());
                }
                inner += 65;
            }
        } else if marker == 0xC0 {
            sof_pos = Some(pos);
        }
        pos += 2 + seg_len;
    }
    let mut table2 = table1.expect("chroma DQT table 1");
    table2[63] = table2[63].wrapping_add(1).max(1);
    let sof = sof_pos.expect("SOF0 marker");
    // Component 3 (Cr) quantization table selector sits at SOF0 + 18.
    assert_eq!(bytes[sof + 18], 1);
    bytes[sof + 18] = 2;

    // Insert third DQT segment (table id = 2) right before SOF0.
    let mut dqt2 = Vec::with_capacity(69);
    dqt2.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x02]);
    dqt2.extend_from_slice(&table2);
    bytes.splice(sof..sof, dqt2);
    bytes
}

fn progressive_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, 80);
    encoder.set_progressive(true);
    encoder
        .encode(
            &vec![100_u8; usize::from(width) * usize::from(height) * 3],
            width,
            height,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
    bytes
}

fn new_control() -> Control {
    Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap()
    .1
}

#[tokio::test]
async fn brio_3dqt_dri_mjpeg_streams_via_cached_rfc2435_reencode_and_preserves_fail_closed() {
    let brio_720p = brio_3dqt_dri_jpeg(1280, 720);
    assert_eq!(
        crate::rtp::jpeg::JpegInfo::parse(&brio_720p),
        Err(crate::rtp::jpeg::JpegError::UnsupportedTableLayout)
    );
    let brio_frame = session_frame(brio_720p);
    let settings = Streams {
        frame_rate: 15,
        bitrate: 500_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };
    let control = new_control();
    let (mut pipeline, [main, mjpeg, _]) =
        prepare_streams(&brio_frame.payload, &settings, control.clone()).unwrap();
    assert_eq!((pipeline.width, pipeline.height), (1280, 720));
    assert_eq!(control.published_format(), Some((1280, 720)));
    assert_eq!(control.published_source_format(), Some((1280, 720)));

    // H.264-only tick decodes once and performs ZERO JPEG re-encoding.
    main.on_first_subscriber();
    pipeline
        .processor
        .process(Some((&brio_frame, 0)), None, [1, 0, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 0);

    // Enabling MJPEG reuses cached I420 (decode_count stays 1) and encodes baseline 4:2:0 once.
    mjpeg.on_first_subscriber();
    pipeline
        .processor
        .process(Some((&brio_frame, 6_000)), None, [1, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);

    // Duplicate pacer ticks on the unchanged Arc skip BOTH decode and JPEG re-encode!
    for i in 2..=5_u32 {
        pipeline
            .processor
            .process(Some((&brio_frame, i * 6_000)), None, [1, 1, 0])
            .unwrap();
    }
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);
    let pkt = mjpeg.next_packet().await.unwrap();
    assert_eq!(
        crate::rtp::Header::decode(pkt.as_bytes())
            .unwrap()
            .payload_type,
        26
    );

    // A fresh Brio frame of wrong dimensions on [0, 1, 0] fails with FrameMismatch.
    let brio_small = session_frame(brio_3dqt_dri_jpeg(64, 48));
    assert!(
        pipeline
            .processor
            .process(Some((&brio_small, 36_000)), None, [0, 1, 0])
            .is_err()
    );

    // Oversized progressive JPEG (2048x16) still fails closed without output_max_dims!
    let prog_oversized = jpeg_payload(progressive_jpeg(2048, 16));
    assert!(
        check_first_payload(&prog_oversized, &PipelineSettings::from_streams(&settings)).is_err()
    );
    assert!(!is_rfc2435_dimensions(4, 32));
    assert!(!is_rfc2435_dimensions(340, 340));
    assert!(is_rfc2435_dimensions(1280, 720));
}

#[tokio::test]
async fn raw_grey8_ir_auto_aligns_for_mjpeg_and_keeps_native_dims_for_h264_only() {
    use crate::media::ColorRange;

    let grey_340 = FramePayload::grey8(
        Arc::from(vec![180_u8; 340 * 340]),
        340,
        340,
        ColorRange::Full,
    )
    .unwrap();

    // Grey8 340x340 with mjpeg = true auto-aligns to 336x336 (source_dims = 340x340).
    let both = Streams {
        frame_rate: 15,
        bitrate: 300_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };
    let control_ir_mjpeg = new_control();
    let (mut pipe_ir_mjpeg, [main_ir, mjpeg_ir, _]) =
        prepare_streams(&grey_340, &both, control_ir_mjpeg.clone()).unwrap();
    assert_eq!((pipe_ir_mjpeg.width, pipe_ir_mjpeg.height), (336, 336));
    assert_eq!(control_ir_mjpeg.published_source_format(), Some((340, 340)));
    assert_eq!(control_ir_mjpeg.published_format(), Some((336, 336)));
    let ir_session = session_payload(grey_340.clone());
    main_ir.on_first_subscriber();
    pipe_ir_mjpeg
        .processor
        .process(Some((&ir_session, 0)), None, [1, 0, 0])
        .unwrap();
    assert_eq!(pipe_ir_mjpeg.processor.cache.decode_count, 1);
    assert_eq!(pipe_ir_mjpeg.processor.cache.jpeg_reencode_count, 0);
    mjpeg_ir.on_first_subscriber();
    for i in 1..=4_u32 {
        pipe_ir_mjpeg
            .processor
            .process(Some((&ir_session, i * 6_000)), None, [1, 1, 0])
            .unwrap();
    }
    assert_eq!(pipe_ir_mjpeg.processor.cache.decode_count, 1);
    assert_eq!(pipe_ir_mjpeg.processor.cache.jpeg_reencode_count, 1);
    let mjpeg_pkt = mjpeg_ir.next_packet().await.unwrap();
    assert_eq!(
        crate::rtp::Header::decode(mjpeg_pkt.as_bytes())
            .unwrap()
            .payload_type,
        26
    );
    // RFC 2435 main header width/height units are 336/8 = 42.
    assert_eq!(mjpeg_pkt.as_bytes()[18], 42);
    assert_eq!(mjpeg_pkt.as_bytes()[19], 42);

    // Grey8 340x340 with mjpeg = false keeps native 340x340 without scaling or JPEG encode.
    let h264_only = Streams {
        frame_rate: 15,
        bitrate: 300_000,
        h264: true,
        mjpeg: false,
        ..Streams::default()
    };
    let control_ir_h264 = new_control();
    let (mut pipe_ir_h264, [main_h264, _, _]) =
        prepare_streams(&grey_340, &h264_only, control_ir_h264.clone()).unwrap();
    assert_eq!((pipe_ir_h264.width, pipe_ir_h264.height), (340, 340));
    assert_eq!(control_ir_h264.published_source_format(), Some((340, 340)));
    assert_eq!(control_ir_h264.published_format(), Some((340, 340)));
    main_h264.on_first_subscriber();
    pipe_ir_h264
        .processor
        .process(Some((&ir_session, 0)), None, [1, 0, 0])
        .unwrap();
    pipe_ir_h264
        .processor
        .process(Some((&ir_session, 6_000)), None, [1, 0, 0])
        .unwrap();
    assert_eq!(pipe_ir_h264.processor.cache.decode_count, 1);
    assert_eq!(pipe_ir_h264.processor.cache.jpeg_reencode_count, 0);
}

#[tokio::test]
async fn raw_yuyv_nv12_y16_and_parameterized_output_max_dims_stream_cleanly() {
    use crate::media::ColorRange;

    let yuyv_64 = FramePayload::yuyv(
        Arc::from([160_u8, 100, 160, 150].repeat(32 * 48)),
        64,
        48,
        ColorRange::Limited,
    )
    .unwrap();
    let nv12_64 = FramePayload::nv12(
        Arc::from(vec![128_u8; 64 * 48 * 3 / 2]),
        64,
        48,
        ColorRange::Full,
    )
    .unwrap();
    let y16_64 = FramePayload::y16(
        Arc::from(vec![0x80_u8; 64 * 48 * 2]),
        64,
        48,
        ColorRange::Full,
    )
    .unwrap();
    let both = Streams {
        frame_rate: 15,
        bitrate: 300_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };

    // YUYV, NV12, and Y16 all process seamlessly through the same 64x48 pipeline.
    let (mut pipe_raw, [main_raw, mjpeg_raw, _]) =
        prepare_streams(&yuyv_64, &both, new_control()).unwrap();
    main_raw.on_first_subscriber();
    mjpeg_raw.on_first_subscriber();
    for (idx, payload) in [yuyv_64.clone(), nv12_64, y16_64].into_iter().enumerate() {
        let ts = u32::try_from(idx).unwrap() * 6_000;
        pipe_raw
            .processor
            .process(Some((&session_payload(payload), ts)), None, [1, 1, 0])
            .unwrap();
    }
    assert_eq!(pipe_raw.processor.cache.decode_count, 3);
    assert_eq!(pipe_raw.processor.cache.jpeg_reencode_count, 3);
    assert!(main_raw.next_packet().await.is_some());
    assert!(mjpeg_raw.next_packet().await.is_some());

    // Parameterized `PipelineSettings.output_max_dims` caps >2040 to 2040 when mjpeg=true,
    // keeps >2040 when mjpeg=false, and rejects >MAX_DIMENSION bounds cleanly.
    assert_eq!(cap_rfc2435_bound(1920), 1920);
    assert_eq!(cap_rfc2435_bound(2560), 2040);
    assert_eq!(cap_rfc2435_bound(MAX_DIMENSION + 1), MAX_DIMENSION + 1);
    let capped_settings = PipelineSettings {
        frame_rate: 15,
        bitrate: 300_000,
        h264: true,
        mjpeg: true,
        encoder: crate::media::EncoderPreference::Software,
        vaapi_device: None,
        output_max_dims: Some((2560, 1440)),
        max_pixels: DEFAULT_MAX_PIXELS,
        publish_downscaled_samples: false,
        sub: None,
    };
    assert_eq!(
        expected_output_dims(
            capped_settings.output_max_dims,
            capped_settings.mjpeg,
            false,
            (3840, 2160)
        ),
        Some((2040, 1144))
    );
    let (capped_pipe, _) = Pipeline::prepare(
        &yuyv_64,
        &PipelineSettings {
            output_max_dims: Some((32, 32)),
            ..capped_settings.clone()
        },
        new_control(),
    )
    .unwrap();
    assert_eq!((capped_pipe.width, capped_pipe.height), (32, 24));
    let invalid_max = PipelineSettings {
        output_max_dims: Some((MAX_DIMENSION + 1, 1080)),
        ..capped_settings
    };
    assert!(check_first_payload(&yuyv_64, &invalid_max).is_err());
}

#[tokio::test]
async fn live_mid_stream_reconfigure_across_raw_and_jpeg_frame_payloads() {
    use crate::media::ColorRange;

    let yuyv_64 = FramePayload::yuyv(
        Arc::from([160_u8, 100, 160, 150].repeat(32 * 48)),
        64,
        48,
        ColorRange::Limited,
    )
    .unwrap();
    let grey_340 = FramePayload::grey8(
        Arc::from(vec![180_u8; 340 * 340]),
        340,
        340,
        ColorRange::Full,
    )
    .unwrap();
    let jpeg_32 = jpeg_payload(jpeg(32, 32));

    let settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };
    let control = new_control();
    let (mut pipeline, [main, mjpeg, _]) =
        prepare_streams(&yuyv_64, &settings, control.clone()).unwrap();
    let (tx, rx) = watch::channel(Some(session_payload(yuyv_64)));
    pipeline.frames = rx;
    main.on_first_subscriber();
    mjpeg.on_first_subscriber();

    let (result, ()) = tokio::join!(pipeline.run(), async {
        let _ = main.next_packet().await.unwrap();
        let _ = mjpeg.next_packet().await.unwrap();

        // Transition Yuyv 64x48 -> Grey8 340x340 (output 336x336 with mjpeg = true).
        tx.send_replace(Some(session_payload(grey_340)));
        wait_for_resolution_changes(&control, 1).await;
        assert_eq!(control.published_source_format(), Some((340, 340)));
        assert_eq!(control.published_format(), Some((336, 336)));
        let _ = main.next_packet().await.unwrap();
        let _ = mjpeg.next_packet().await.unwrap();

        // Transition Grey8 340x340 -> Jpeg 32x32.
        tx.send_replace(Some(session_payload(jpeg_32)));
        wait_for_resolution_changes(&control, 2).await;
        assert_eq!(control.published_source_format(), Some((32, 32)));
        assert_eq!(control.published_format(), Some((32, 32)));
        let _ = main.next_packet().await.unwrap();
        let _ = mjpeg.next_packet().await.unwrap();

        control.shutdown();
    });
    result.unwrap();
}

#[tokio::test]
async fn sub_stream_is_demand_gated_caches_scales_and_validates_errors() {
    use crate::config::SubStreamConfig;

    let sub_streams = Streams {
        frame_rate: 15,
        bitrate: 400_000,
        h264: true,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 200_000,
            frame_rate: 10,
        },
        ..Streams::default()
    };

    // Invalid sub scale bounds or invalid sub encoder settings fail validate_first cleanly.
    let mut bad_scale = sub_streams.clone();
    bad_scale.sub.max_width = 4;
    assert!(prepare_streams(&jpeg_payload(jpeg(640, 480)), &bad_scale, new_control()).is_err());

    let mut bad_bitrate = sub_streams.clone();
    bad_bitrate.sub.bitrate = 0;
    assert!(prepare_streams(&jpeg_payload(jpeg(640, 480)), &bad_bitrate, new_control()).is_err());

    // Direct processor tests: demand gating, scale caching, sub-only decode, and error paths.
    let frame640 = session_frame(jpeg(640, 480));
    let (mut pipeline, [main, _, sub]) =
        prepare_streams(&frame640.payload, &sub_streams, new_control()).unwrap();
    assert_eq!((pipeline.width, pipeline.height), (640, 480));
    assert_eq!(pipeline.sub_dims, Some((320, 240)));

    // Main subscribed while sub is unsubscribed -> ZERO scale_i420 calls and ZERO sub packets.
    main.on_first_subscriber();
    pipeline
        .processor
        .process(Some((&frame640, 0)), None, [1, 0, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.sub_scale_count, 0);
    assert_eq!(sub.queued_len(), 0);

    // Calling Processor::sub directly with epoch=0 also performs zero work.
    pipeline
        .processor
        .process(None, Some((&frame640, 0)), [1, 0, 0])
        .unwrap();
    assert_eq!(pipeline.processor.sub_scale_count, 0);

    // Passing (None, None) resets idle epochs cleanly without publishing a still sample.
    pipeline.processor.process(None, None, [0, 0, 0]).unwrap();
    pipeline.processor.process(None, None, [0, 1, 0]).unwrap();
    assert_eq!(pipeline.processor.epochs, [0; 3]);

    // Deterministic coverage of sub_work == None with sub_epoch != 0.
    pipeline
        .processor
        .process(Some((&frame640, 3_000)), None, [1, 0, 1])
        .unwrap();
    assert_eq!(pipeline.processor.sub_scale_count, 0);
    assert_eq!(sub.queued_len(), 0);

    // Subscribing sub scales once and caches across duplicate pacer ticks.
    sub.on_first_subscriber();
    pipeline
        .processor
        .process(
            Some((&frame640, 6_000)),
            Some((&frame640, 6_000)),
            [1, 0, 1],
        )
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 1);
    assert_eq!(pipeline.processor.sub_scale_count, 1);
    assert!(sub.next_packet().await.is_some());

    pipeline
        .processor
        .process(None, Some((&frame640, 15_000)), [1, 1, 1])
        .unwrap();
    assert_eq!(pipeline.processor.sub_scale_count, 1);

    // Subscribing ONLY sub (main=0, mjpeg=0) decodes via sub and still emits scaled H.264.
    main.on_last_unsubscribe();
    let frame640_b = session_frame(jpeg(640, 480));
    pipeline
        .processor
        .process(None, Some((&frame640_b, 24_000)), [0, 0, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 2);
    assert_eq!(pipeline.processor.sub_scale_count, 2);

    // Disabled sub ignores epoch=1 cleanly.
    let (mut no_sub, _) = prepared(true);
    no_sub
        .processor
        .process(None, Some((&frame640, 0)), [0, 0, 1])
        .unwrap();
    assert_sub_processor_errors(&mut pipeline);
}

fn assert_sub_processor_errors(pipeline: &mut Pipeline) {
    let bad = session_frame(b"bad jpeg".as_slice());
    assert!(
        pipeline
            .processor
            .process(None, Some((&bad, 30_000)), [0, 0, 1])
            .is_err()
    );
    let frame640_360 = session_frame(jpeg(640, 360));
    assert!(
        pipeline
            .processor
            .process(None, Some((&frame640_360, 36_000)), [0, 0, 1])
            .is_err()
    );
    pipeline.processor.sub_max_dims = Some((4, 4));
    let frame640_c = session_frame(jpeg(640, 480));
    assert!(
        pipeline
            .processor
            .process(None, Some((&frame640_c, 42_000)), [0, 0, 1])
            .is_err()
    );
}

#[tokio::test]
async fn sub_stream_paces_independently_and_reconfigures_on_mid_stream_resize() {
    use crate::config::SubStreamConfig;

    let frame640 = session_frame(jpeg(640, 480));
    let async_streams = Streams {
        frame_rate: 15,
        bitrate: 400_000,
        h264: true,
        mjpeg: false,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 200_000,
            frame_rate: 20,
        },
        ..Streams::default()
    };

    // Invalid sub_pacer frame_rate fails run_with_worker cleanly.
    let (mut bad_fps_pipe, _) =
        prepare_streams(&frame640.payload, &async_streams, new_control()).unwrap();
    bad_fps_pipe.settings.sub.as_mut().unwrap().frame_rate = 0;
    assert!(bad_fps_pipe.run().await.is_err());

    let (mut live_pipe, [live_main, _, live_sub]) =
        prepare_streams(&frame640.payload, &async_streams, new_control()).unwrap();
    let initial_sub_fmtp = live_sub.track().fmtp.unwrap();
    let hooks = Arc::new(StdMutex::new(Vec::new()));
    let hooks_ref = Arc::clone(&hooks);
    live_pipe = live_pipe.with_reconfigure(move |w, h, sub_dims| {
        hooks_ref.lock().unwrap().push((
            w.get(),
            h.get(),
            sub_dims.map(|(sw, sh)| (sw.get(), sh.get())),
        ));
    });
    let (tx, rx) = watch::channel(None);
    live_pipe.frames = rx;
    let control = live_pipe.control.clone();
    live_sub.on_first_subscriber();
    let mut run = Box::pin(live_pipe.run());
    // Step synchronously through the initial `None` frame (`pacer`/`sub_pacer` clear) before sending.
    assert!(
        std::future::Future::poll(
            run.as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        )
        .is_pending()
    );
    let (result, ()) = tokio::join!(run, async {
        tx.send_replace(Some(frame640));
        let _ = live_sub.next_packet().await.unwrap();
        // Now subscribe main too so both timers & wait.min(...) are exercised.
        live_main.on_first_subscriber();
        let _ = live_main.next_packet().await.unwrap();
        // Mid-stream resize to 640x360 -> sub resizes to 320x176.
        tx.send_replace(Some(session_frame(jpeg(640, 360))));
        wait_for_resolution_changes(&control, 1).await;
        assert_ne!(live_sub.track().fmtp.unwrap(), initial_sub_fmtp);
        live_sub.on_first_subscriber();
        let _ = live_sub.next_packet().await.unwrap();
        // Unplug clears both pacers cleanly.
        tx.send_replace(None);
        tokio::time::sleep(Duration::from_millis(15)).await;
        control.shutdown();
    });
    result.unwrap();
    assert_eq!(*hooks.lock().unwrap(), vec![(640, 360, Some((320, 176)))]);
}

#[test]
fn streams_max_dims_wires_into_pipeline_settings_and_downscales_live_view() {
    use crate::supervisor::testing::yuyv_payload;

    // LiveView with unset max dims leaves output_max_dims = None.
    let unset = PipelineSettings::from_streams(&Streams::default());
    assert_eq!(unset.output_max_dims, None);
    assert_eq!(unset.encoder, crate::media::EncoderPreference::Software);
    assert_eq!(unset.vaapi_device, None);

    // Every VideoEncoder variant maps cleanly into EncoderPreference.
    for (cfg_enc, media_enc) in [
        (
            crate::config::VideoEncoder::Software,
            crate::media::EncoderPreference::Software,
        ),
        (
            crate::config::VideoEncoder::Auto,
            crate::media::EncoderPreference::Auto,
        ),
        (
            crate::config::VideoEncoder::Vaapi,
            crate::media::EncoderPreference::Vaapi,
        ),
        (
            crate::config::VideoEncoder::VideoToolbox,
            crate::media::EncoderPreference::VideoToolbox,
        ),
    ] {
        let mapped = PipelineSettings::from_streams(&Streams {
            encoder: cfg_enc,
            vaapi_device: Some(std::path::PathBuf::from("/dev/dri/renderD128")),
            ..Streams::default()
        });
        assert_eq!(mapped.encoder, media_enc);
        assert_eq!(
            mapped.vaapi_device,
            Some(std::path::PathBuf::from("/dev/dri/renderD128"))
        );
    }

    // LiveView with max_width/max_height wires into output_max_dims.
    let capped_streams = Streams {
        frame_rate: 15,
        bitrate: 1_000_000,
        h264: true,
        mjpeg: true,
        max_width: Some(1_280),
        max_height: Some(720),
        ..Streams::default()
    };
    let capped = PipelineSettings::from_streams(&capped_streams);
    assert_eq!(capped.output_max_dims, Some((1_280, 720)));
    assert!(!capped.publish_downscaled_samples);

    // CaptureMode::Still keeps precedence for still_stream_max_width/height even if max_* is set.
    let still_streams = Streams {
        capture_mode: CaptureMode::Still,
        still_stream_max_width: 1_920,
        still_stream_max_height: 1_080,
        max_width: Some(1_280),
        max_height: Some(720),
        ..Streams::default()
    };
    let still = PipelineSettings::from_streams(&still_streams);
    assert_eq!(still.output_max_dims, Some((1_920, 1_080)));
    assert!(still.publish_downscaled_samples);

    // Downscale 1920x1080 and 3840x2160 live-view frames to 1280x720 via Streams::max_width/height.
    for (src_w, src_h) in [(1_920_u32, 1_080_u32), (3_840, 2_160)] {
        let frame = yuyv_payload(src_w, src_h);
        let control = new_control();
        let (pipeline, _) = prepare_streams(&frame, &capped_streams, control.clone()).unwrap();
        assert_eq!((pipeline.width, pipeline.height), (1_280, 720));
        assert_eq!(control.published_source_format(), Some((src_w, src_h)));
        assert_eq!(control.published_format(), Some((1_280, 720)));
    }
}

#[tokio::test]
async fn auto_encoder_pins_resolved_backend_across_reconfigure() {
    use crate::config::SubStreamConfig;
    use crate::media::EncoderPreference;

    // `/dev/null` is never a valid DRM render node, so `Auto` deterministically falls back to
    // software at open time on every host (with or without a GPU).
    let streams = Streams {
        frame_rate: 15,
        bitrate: 400_000,
        h264: true,
        mjpeg: false,
        encoder: crate::config::VideoEncoder::Auto,
        vaapi_device: Some(std::path::PathBuf::from("/dev/null")),
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 200_000,
            frame_rate: 15,
        },
        ..Streams::default()
    };
    let initial = session_frame(jpeg(320, 240)).payload;
    let (mut pipeline, _) = prepare_streams(&initial, &streams, new_control()).unwrap();
    assert_eq!(pipeline.settings.encoder, EncoderPreference::Auto);
    assert_eq!(pipeline.main_encoder, EncoderPreference::Software);
    assert_eq!(pipeline.sub_encoder, EncoderPreference::Software);
    assert_eq!(pipeline.main_profile, Profile::Baseline);
    assert_eq!(pipeline.sub_profile, Profile::Baseline);

    let clock = ManualClock::new();
    let mut pacers = StreamPacers::new(15, Some(15), &clock).unwrap();
    let resized = session_frame(jpeg(640, 480)).payload;
    let decoded = decode_and_validate_frame(&resized, &pipeline.settings).unwrap();
    pipeline
        .reconfigure_decoded(decoded, resized.bytes_arc(), &mut pacers)
        .await
        .unwrap();
    assert_eq!(pipeline.settings.encoder, EncoderPreference::Auto);
    assert_eq!(pipeline.main_encoder, EncoderPreference::Software);
    assert_eq!(pipeline.sub_encoder, EncoderPreference::Software);
    assert_eq!(
        pipeline.processor.encoder.as_ref().unwrap().backend_name(),
        "software"
    );
    assert_eq!(
        pipeline
            .processor
            .sub_encoder
            .as_ref()
            .unwrap()
            .backend_name(),
        "software"
    );
}

#[test]
fn pipeline_error_reason_maps_every_variant_without_leaking_payloads() {
    let cases = [
        (
            PipelineError::Jpeg(crate::media::JpegError::Malformed(
                "sentinel-untrusted-jpeg".into(),
            )),
            "pipeline_jpeg",
        ),
        (
            PipelineError::Encode(crate::media::EncodeError::InvalidBitrate(0)),
            "pipeline_encode",
        ),
        (
            PipelineError::Pacer(crate::media::PacerError::InvalidFrameRate(0)),
            "pipeline_pacer",
        ),
        (
            PipelineError::H264(crate::rtp::h264::H264Error::NoNalUnits),
            "pipeline_h264",
        ),
        (
            PipelineError::RtpJpeg(crate::rtp::jpeg::JpegError::NotJpeg),
            "pipeline_rtp_jpeg",
        ),
        (PipelineError::Random, "pipeline_random"),
        (PipelineError::Worker, "pipeline_worker"),
    ];
    for (error, expected) in cases {
        let reason = error.reason();
        assert_eq!(reason, expected);
        assert!(!reason.contains("sentinel"), "{reason}");
    }
}

#[tokio::test]
async fn packet_sender_try_send_batch_handles_empty_partial_full_and_closed() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    fn is_ready<F: Future + Unpin>(fut: &mut F) -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        matches!(std::pin::Pin::new(fut).poll(&mut cx), Poll::Ready(_))
    }

    let queue = PacketQueue::new();
    let tx = PacketSender(Arc::clone(&queue));
    let counters = Counters::new();

    // Empty pool succeeds without notifying or counting a drop.
    let empty = PacketPool::new();
    let notified = queue.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    assert!(tx.try_send_batch(1, &empty));
    assert!(!is_ready(&mut notified));
    assert_eq!(queue.lock().packets.len(), 0);
    let snap = counters.snapshot();
    assert_eq!((snap.frames_dropped, snap.queue_drops), (0, 0));

    // Multi-packet batch preserves (epoch, bytes) and emits a single wakeup permit.
    let mut two = PacketPool::new();
    let cfg = StreamConfig {
        payload_type: 96,
        ssrc: 1,
        mtu: 1200,
        initial_sequence: 0,
    };
    let mut pkt = H264Packetizer::new(cfg).unwrap();
    let mut idr = vec![0, 0, 0, 1, 0x65];
    idr.resize(1500, 1);
    pkt.packetize(&idr, 90_000, &mut two).unwrap();
    assert_eq!(two.len(), 2);
    publish(&tx, 7, &two, &counters);
    assert!(is_ready(&mut notified));
    let stored: Vec<(u64, Vec<u8>)> = queue
        .lock()
        .packets
        .iter()
        .map(|(epoch, packet)| (*epoch, packet.as_bytes().to_vec()))
        .collect();
    let expected: Vec<(u64, Vec<u8>)> = two.iter().map(|bytes| (7, bytes.to_vec())).collect();
    assert_eq!(stored, expected);
    let snap = counters.snapshot();
    assert_eq!((snap.frames_dropped, snap.queue_drops), (0, 0));

    // No second permit remains after the single batch wakeup is consumed.
    let after_one = queue.notify.notified();
    tokio::pin!(after_one);
    after_one.as_mut().enable();
    assert!(!is_ready(&mut after_one));

    // Partial overflow pushes only remaining capacity, wakes once, and counts one dropped frame.
    {
        let mut state = queue.lock();
        state
            .packets
            .resize(QUEUE_CAPACITY - 1, (7, Packet::new(b"x".as_slice())));
    }
    publish(&tx, 7, &two, &counters);
    assert!(is_ready(&mut after_one));
    assert_eq!(queue.lock().packets.len(), QUEUE_CAPACITY);
    let snap = counters.snapshot();
    assert_eq!((snap.frames_dropped, snap.queue_drops), (1, 1));

    // Full queue pushes nothing, does not notify, and counts another dropped frame.
    let full_wait = queue.notify.notified();
    tokio::pin!(full_wait);
    full_wait.as_mut().enable();
    publish(&tx, 7, &two, &counters);
    assert!(!is_ready(&mut full_wait));
    assert_eq!(queue.lock().packets.len(), QUEUE_CAPACITY);
    let snap = counters.snapshot();
    assert_eq!((snap.frames_dropped, snap.queue_drops), (2, 2));

    // Closed receiver rejects non-empty batches without notifying and accepts empty pools.
    queue.lock().receiver_closed = true;
    queue.drain();
    assert!(tx.try_send_batch(7, &empty));
    publish(&tx, 7, &two, &counters);
    assert!(!is_ready(&mut full_wait));
    assert_eq!(queue.lock().packets.len(), 0);
    let snap = counters.snapshot();
    assert_eq!((snap.frames_dropped, snap.queue_drops), (3, 3));
}

#[tokio::test]
async fn pipeline_publishes_encoder_backend_and_clears_when_h264_disabled() {
    use crate::config::SubStreamConfig;
    use crate::onvif::service::StatusSource;

    let first = session_frame(jpeg(32, 32)).payload;
    let h264_on = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    };
    let control_on = new_control();
    let (mut pipeline_on, _) = prepare_streams(&first, &h264_on, control_on.clone()).unwrap();
    assert_eq!(pipeline_on.encoder_backend(), Some("software"));
    assert_eq!(pipeline_on.sub_encoder_backend(), None);
    let status_on: serde_json::Value = serde_json::from_str(&control_on.status_json()).unwrap();
    assert_eq!(status_on["encoder"], "software");
    assert!(status_on.get("sub_encoder").is_none(), "{status_on}");
    assert_eq!(status_on["output_width"], 32);
    assert_eq!(status_on["output_height"], 32);

    // Reconfigure preserves active encoder backend and updates output dimensions.
    let clock = ManualClock::new();
    let mut pacers = StreamPacers::new(15, None, &clock).unwrap();
    let resized = session_frame(jpeg(64, 48)).payload;
    let decoded = decode_and_validate_frame(&resized, &pipeline_on.settings).unwrap();
    pipeline_on
        .reconfigure_decoded(decoded, resized.bytes_arc(), &mut pacers)
        .await
        .unwrap();
    assert_eq!(pipeline_on.sub_encoder_backend(), None);
    let status_resized: serde_json::Value =
        serde_json::from_str(&control_on.status_json()).unwrap();
    assert_eq!(status_resized["encoder"], "software");
    assert!(
        status_resized.get("sub_encoder").is_none(),
        "{status_resized}"
    );
    assert_eq!(status_resized["output_width"], 64);
    assert_eq!(status_resized["output_height"], 48);

    // MJPEG main + H.264 sub-stream still reports the active H.264 sub-stream encoder.
    let sub_only = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 200_000,
            frame_rate: 15,
        },
        ..Streams::default()
    };
    let control_sub = new_control();
    let (pipeline_sub, _) = prepare_streams(&first, &sub_only, control_sub.clone()).unwrap();
    assert_eq!(pipeline_sub.encoder_backend(), Some("software"));
    assert_eq!(pipeline_sub.sub_encoder_backend(), Some("software"));
    let status_sub: serde_json::Value = serde_json::from_str(&control_sub.status_json()).unwrap();
    assert_eq!(status_sub["encoder"], "software");
    assert_eq!(status_sub["sub_encoder"], "software");
    assert_eq!(status_sub["output_width"], 32);
    assert_eq!(status_sub["output_height"], 32);

    // With H.264 disabled on both main and sub, encoder fields are omitted while dimensions remain.
    let h264_off = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: false,
        mjpeg: true,
        ..Streams::default()
    };
    let control_off = new_control();
    let (pipeline_off, _) = prepare_streams(&first, &h264_off, control_off.clone()).unwrap();
    assert_eq!(pipeline_off.encoder_backend(), None);
    assert_eq!(pipeline_off.sub_encoder_backend(), None);
    let status_off: serde_json::Value = serde_json::from_str(&control_off.status_json()).unwrap();
    assert!(status_off.get("encoder").is_none(), "{status_off}");
    assert!(status_off.get("sub_encoder").is_none(), "{status_off}");
    assert_eq!(status_off["output_width"], 32);
    assert_eq!(status_off["output_height"], 32);
}

#[tokio::test]
async fn pipeline_publishes_sub_encoder_and_preserves_across_reconfigure() {
    use crate::config::SubStreamConfig;
    use crate::onvif::service::StatusSource;

    let first = session_frame(jpeg(32, 32)).payload;
    let dual_on = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: false,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 200_000,
            frame_rate: 15,
        },
        ..Streams::default()
    };
    let control_dual = new_control();
    let (mut pipeline_dual, _) = prepare_streams(&first, &dual_on, control_dual.clone()).unwrap();
    assert_eq!(pipeline_dual.encoder_backend(), Some("software"));
    assert_eq!(pipeline_dual.sub_encoder_backend(), Some("software"));
    let dual_json = control_dual.status_json();
    let dual_expected = concat!(
        r#""encoder":"software","sub_encoder":"software","#,
        r#""output_width":32,"output_height":32,"run_id":""#,
    );
    assert!(dual_json.contains(dual_expected), "{dual_json}");

    let dual_clock = ManualClock::new();
    let mut dual_pacers = StreamPacers::new(15, Some(15), &dual_clock).unwrap();
    let resized = session_frame(jpeg(64, 48)).payload;
    let dual_decoded = decode_and_validate_frame(&resized, &pipeline_dual.settings).unwrap();
    pipeline_dual
        .reconfigure_decoded(dual_decoded, resized.bytes_arc(), &mut dual_pacers)
        .await
        .unwrap();
    assert_eq!(pipeline_dual.sub_encoder_backend(), Some("software"));
    let dual_resized_json = control_dual.status_json();
    let resized_expected = concat!(
        r#""encoder":"software","sub_encoder":"software","#,
        r#""output_width":64,"output_height":48,"run_id":""#,
    );
    assert!(
        dual_resized_json.contains(resized_expected),
        "{dual_resized_json}"
    );

    control_dual.publish_stream_format((64, 48), (64, 48), Some("vaapi"), Some("software"));
    let split_json = control_dual.status_json();
    let split_expected = concat!(
        r#""encoder":"vaapi","sub_encoder":"software","#,
        r#""output_width":64,"output_height":48,"run_id":""#,
    );
    assert!(split_json.contains(split_expected), "{split_json}");
}

async fn wait_until(check: &mut dyn FnMut() -> bool) {
    for _ in 0..400 {
        if check() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_for_drops(control: &Control, expected: u64) {
    wait_until(&mut || control.counters().frames_dropped >= expected).await;
    assert_eq!(control.counters().frames_dropped, expected);
}

async fn wait_for_served_gt(control: &Control, previous: u64) {
    wait_until(&mut || control.counters().frames_served > previous).await;
    assert!(control.counters().frames_served > previous);
}

async fn send_malformed_burst(
    tx: &watch::Sender<Option<SessionFrame>>, control: &Control, start_drops: u64,
    make_frame: &mut dyn FnMut(u64) -> SessionFrame,
) {
    for offset in 1..=u64::from(MAX_CONSECUTIVE_MALFORMED_FRAMES) {
        tx.send_replace(Some(make_frame(offset)));
        wait_for_drops(control, start_drops + offset).await;
    }
}

fn scan_too_large_jpeg(width: u16, height: u16) -> Vec<u8> {
    let base = jpeg(width, height);
    let pad = (1_usize << 24) + 1;
    let mut oversized = Vec::with_capacity(base.len() + pad);
    oversized.extend_from_slice(&base[..base.len() - 2]);
    oversized.resize(oversized.len() + pad, 0);
    oversized.extend_from_slice(&base[base.len() - 2..]);
    oversized
}

fn session_frame_with_gen(bytes: impl Into<Arc<[u8]>>, session_gen: u64) -> SessionFrame {
    SessionFrame {
        session_gen,
        payload: jpeg_payload(bytes),
    }
}

fn corrupt_entropy_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = jpeg(width, height);
    let sos = bytes.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    let sos_len = usize::from(u16::from_be_bytes([bytes[sos + 2], bytes[sos + 3]]));
    let scan_start = sos + 2 + sos_len;
    let end = bytes.len() - 2;
    bytes[scan_start..end].fill(0xFF);
    for byte in bytes[scan_start..end].iter_mut().skip(1).step_by(2) {
        *byte = 0x00;
    }
    bytes
}

fn bad_trailer_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = jpeg(width, height);
    let insert_at = bytes.len() - 2;
    bytes.splice(insert_at..insert_at, [0xFF, 0xDD, 0x00, 0x04, 0x00, 0x00]);
    bytes
}

fn truncated_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = jpeg(width, height);
    bytes.truncate(bytes.len().saturating_sub(4));
    bytes
}

fn jpeg_checker(width: u16, height: u16) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
    for y in 0..height {
        for x in 0..width {
            let value = if ((x / 4) + (y / 4)).is_multiple_of(2) {
                16_u8
            } else {
                235_u8
            };
            pixels.extend_from_slice(&[value, value, value]);
        }
    }
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 80)
        .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    bytes
}

fn encode_error_worker(
    processor: Processor, _tick: WorkTick,
) -> tokio::task::JoinHandle<Processed> {
    tokio::spawn(async move {
        (
            processor,
            Err(PipelineError::Encode(
                crate::media::EncodeError::InvalidBitrate(0),
            )),
        )
    })
}

fn pipeline_with_fps_and_sub(
    h264: bool, fps: u32, with_sub: bool,
) -> (Pipeline, [Arc<RuntimeSource>; 3]) {
    use crate::config::SubStreamConfig;
    let sub = if with_sub {
        SubStreamConfig {
            enabled: true,
            max_width: 32,
            max_height: 32,
            bitrate: 100_000,
            frame_rate: fps,
        }
    } else {
        SubStreamConfig::default()
    };
    let settings = Streams {
        frame_rate: fps,
        bitrate: 100_000,
        h264,
        mjpeg: true,
        sub,
        ..Streams::default()
    };
    prepare_streams(&jpeg_payload(jpeg(32, 32)), &settings, new_control()).unwrap()
}

#[test]
fn transient_malformed_frame_classifier_is_exhaustive() {
    use crate::media::{EncodeError, FrameError, JpegError, PacerError};
    use crate::rtp::ConfigError;
    use crate::rtp::h264::H264Error;
    use crate::rtp::jpeg::JpegError as RtpJpegError;

    let transient = [
        PipelineError::Jpeg(JpegError::Malformed("truncated".into())),
        PipelineError::RtpJpeg(RtpJpegError::NotJpeg),
        PipelineError::RtpJpeg(RtpJpegError::Malformed),
        PipelineError::RtpJpeg(RtpJpegError::BadMarker),
        PipelineError::RtpJpeg(RtpJpegError::DuplicateFrame),
        PipelineError::RtpJpeg(RtpJpegError::MissingFrame),
        PipelineError::RtpJpeg(RtpJpegError::MissingTable(0)),
        PipelineError::RtpJpeg(RtpJpegError::BadTableId(4)),
        PipelineError::RtpJpeg(RtpJpegError::MissingScan),
        PipelineError::RtpJpeg(RtpJpegError::MissingEoi),
        PipelineError::RtpJpeg(RtpJpegError::EmptyScan),
    ];
    for err in &transient {
        assert!(
            is_transient_malformed_frame(err),
            "expected transient: {err}"
        );
    }

    let fatal = [
        PipelineError::Jpeg(JpegError::TooLarge {
            width: 5000,
            height: 5000,
            max_pixels: 1024,
        }),
        PipelineError::Jpeg(JpegError::Frame(FrameError::EmptyPayload)),
        PipelineError::RtpJpeg(RtpJpegError::Config(ConfigError::PayloadType(200))),
        PipelineError::RtpJpeg(RtpJpegError::Progressive),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedFrameType(1)),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedPrecision),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedComponents),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedSampling),
        PipelineError::RtpJpeg(RtpJpegError::ZeroDimension),
        PipelineError::RtpJpeg(RtpJpegError::DimensionTooLarge(2048)),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedHuffman),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedScan),
        PipelineError::RtpJpeg(RtpJpegError::UnalignedDimension(33)),
        PipelineError::RtpJpeg(RtpJpegError::UnsupportedTableLayout),
        PipelineError::RtpJpeg(RtpJpegError::MultipleScans),
        PipelineError::RtpJpeg(RtpJpegError::ScanTooLarge(usize::MAX)),
        PipelineError::Encode(EncodeError::InvalidBitrate(0)),
        PipelineError::Pacer(PacerError::InvalidFrameRate(0)),
        PipelineError::H264(H264Error::NoNalUnits),
        PipelineError::Random,
        PipelineError::Worker,
    ];
    for err in &fatal {
        assert!(!is_transient_malformed_frame(err), "expected fatal: {err}");
    }
}

#[tokio::test]
async fn transient_malformed_jpeg_skips_up_to_cap_resets_on_new_good_and_fails_on_ninth() {
    use crate::supervisor::testing::LogCapture;
    use tracing::Instrument;
    use tracing::instrument::WithSubscriber;

    let (mut pipeline, [main, mjpeg, sub]) = pipeline_with_fps_and_sub(true, 60, true);
    let good1 = jpeg(32, 32);
    let good2 = jpeg_checker(32, 32);
    let (tx, rx) = watch::channel(Some(session_frame(good1)));
    pipeline.frames = rx;
    main.on_first_subscriber();
    mjpeg.on_first_subscriber();
    sub.on_first_subscriber();
    let control = pipeline.control.clone();
    let logs = LogCapture::new();
    let dispatch = logs.dispatch();
    let span = tracing::dispatcher::with_default(&dispatch, || {
        tracing::info_span!("camera", slot = "cam-a")
    });
    let run_pipeline = pipeline.run().instrument(span).with_subscriber(dispatch);
    let (result, ()) = tokio::join!(run_pipeline, async {
        let good1_pkt = mjpeg.next_packet().await.unwrap().as_bytes().to_vec();
        let _ = main.next_packet().await.unwrap();
        let _ = sub.next_packet().await.unwrap();

        // Eight consecutive truncated frames skip cleanly without ending the run.
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        assert!(!control.stopping());
        assert_eq!(control.counters().frames_dropped, 8);

        // Drain queued packets, verify a `good1` holdover, then wait for `good2`.
        mjpeg.drain_queued();
        main.drain_queued();
        sub.drain_queued();
        let mut pkt = mjpeg.next_packet().await.unwrap();
        assert_eq!(pkt.as_bytes()[20..], good1_pkt[20..]);
        tx.send_replace(Some(session_frame(good2)));
        while pkt.as_bytes()[20..] == good1_pkt[20..] {
            pkt = mjpeg.next_packet().await.unwrap();
        }

        // Another 8 consecutive bad frames still stay alive after the fresh good frame.
        send_malformed_burst(&tx, &control, 8, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        assert!(!control.stopping());

        // Repeating last_good across multiple pacer ticks must NOT reset consecutive_malformed.
        let served_before_holdover = control.counters().frames_served;
        wait_for_served_gt(&control, served_before_holdover).await;
        mjpeg.drain_queued();
        main.drain_queued();
        sub.drain_queued();
        wait_for_served_gt(&control, served_before_holdover + 1).await;

        // The 9th consecutive bad camera frame fails closed.
        tx.send_replace(Some(session_frame(truncated_jpeg(32, 32))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    let log_text = logs.text();
    let skipped_lines: Vec<_> = log_text
        .lines()
        .filter(|line| line.contains("frame_decode_skipped"))
        .collect();
    assert_eq!(skipped_lines.len(), 16, "{log_text}");
    assert!(
        skipped_lines
            .iter()
            .all(|line| line.contains(r#"camera{slot="cam-a"}"#)),
        "{log_text}"
    );
    assert!(log_text.contains("reason=\"pipeline_jpeg\""), "{log_text}");
    assert_eq!(control.counters().frames_dropped, 16);
}

#[tokio::test]
async fn transient_malformed_before_first_good_clears_and_resets() {
    // Frame #1 corrupt with last_good == None clears both main and sub pacers without retrying.
    let (mut pipeline, [main, _, sub]) = pipeline_with_fps_and_sub(true, 60, true);
    let (tx, rx) = watch::channel(Some(session_frame(truncated_jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    sub.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_drops(&control, 1).await;
        assert_eq!(control.counters().frames_served, 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(control.counters().frames_dropped, 1);
        assert_eq!(control.counters().frames_served, 0);
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        wait_for_served_gt(&control, 0).await;
        control.shutdown();
    });
    result.unwrap();

    // Camera unplug (`None`) resets consecutive_malformed and last_good.
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    let ingested = Arc::clone(&pipeline.frames_ingested);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        let before_unplug = ingested.load(Ordering::Relaxed);
        tx.send_replace(None);
        wait_until(&mut || ingested.load(Ordering::Relaxed) > before_unplug).await;
        assert!(ingested.load(Ordering::Relaxed) > before_unplug);
        let served_after_unplug = control.counters().frames_served;
        send_malformed_burst(&tx, &control, 8, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        assert_eq!(control.counters().frames_served, served_after_unplug);
        tx.send_replace(Some(session_frame(truncated_jpeg(32, 32))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));

    // Mid-stream reconfigure resets consecutive_malformed and last_good.
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    let ingested = Arc::clone(&pipeline.frames_ingested);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        main.on_last_unsubscribe();
        tx.send_replace(Some(session_frame(jpeg(64, 48))));
        wait_for_resolution_changes(&control, 1).await;
        let served_after_reconfig = control.counters().frames_served;
        let before_bad = ingested.load(Ordering::Relaxed);
        tx.send_replace(Some(session_frame(truncated_jpeg(64, 48))));
        wait_until(&mut || ingested.load(Ordering::Relaxed) > before_bad).await;
        assert!(ingested.load(Ordering::Relaxed) > before_bad);
        main.on_first_subscriber();
        wait_for_drops(&control, 9).await;
        for offset in 2..=8_u64 {
            tx.send_replace(Some(session_frame(truncated_jpeg(64, 48))));
            wait_for_drops(&control, 8 + offset).await;
        }
        assert_eq!(control.counters().frames_served, served_after_reconfig);
        tx.send_replace(Some(session_frame(truncated_jpeg(64, 48))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
}

#[tokio::test]
async fn mjpeg_only_skips_eight_and_non_transient_fails_immediately() {
    use crate::supervisor::testing::LogCapture;
    use tracing::instrument::WithSubscriber;

    let (mut pipeline, [_main, mjpeg, _sub]) = pipeline_with_fps_and_sub(false, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    mjpeg.on_first_subscriber();
    let control = pipeline.control.clone();
    let logs = LogCapture::new();
    let (result, ()) = tokio::join!(pipeline.run().with_subscriber(logs.dispatch()), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        tx.send_replace(Some(session_frame(truncated_jpeg(32, 32))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::MissingEoi
        ))
    ));
    let log_text = logs.text();
    assert_eq!(log_text.matches("frame_decode_skipped").count(), 8);
    assert!(
        log_text.contains("reason=\"pipeline_rtp_jpeg\""),
        "{log_text}"
    );
    assert_eq!(control.counters().frames_dropped, 8);

    // UnalignedDimension fails closed on the very first bad frame.
    let (mut pipeline, [_main, mjpeg, _sub]) = pipeline_with_fps_and_sub(false, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    mjpeg.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        tx.send_replace(Some(session_frame(jpeg(33, 33))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::UnalignedDimension(33)
        ))
    ));
    assert_eq!(control.counters().frames_dropped, 0);

    // TooLarge fails closed on the very first bad frame.
    let (mut pipeline, [main, _mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    pipeline.processor.cache.decoder = JpegDecoder::with_max_pixels(16 * 16);
    let (_tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    assert!(matches!(
        pipeline.run().await,
        Err(PipelineError::Jpeg(
            crate::media::JpegError::TooLarge { .. }
        ))
    ));
    assert_eq!(control.counters().frames_dropped, 0);

    // Encode errors fail closed on the very first bad frame.
    let (mut pipeline, [main, _mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    let (_tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    assert!(matches!(
        pipeline.run_with_worker(encode_error_worker).await,
        Err(PipelineError::Encode(
            crate::media::EncodeError::InvalidBitrate(0)
        ))
    ));
    assert_eq!(control.counters().frames_dropped, 0);
}

#[tokio::test]
async fn transient_malformed_resize_and_source_change_keep_encoders_and_share_cap() {
    // Malformed resize frames skip within the cap without dropping active encoders or `last_good`.
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(64, 48))
        })
        .await;
        assert_eq!(control.counters().resolution_changes, 0);
        assert_eq!(control.published_format(), Some((32, 32)));
        let served_before = control.counters().frames_served;
        wait_for_served_gt(&control, served_before).await;
        tx.send_replace(Some(session_frame(truncated_jpeg(64, 48))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    assert_eq!(control.counters().resolution_changes, 0);
    assert_eq!(control.counters().frames_dropped, 8);

    // Interleaved malformed steady-state and resize frames share the same 8-frame budget.
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |offset| {
            let (w, h) = if offset.is_multiple_of(2) {
                (64, 48)
            } else {
                (32, 32)
            };
            session_frame(truncated_jpeg(w, h))
        })
        .await;
        assert_eq!(control.counters().resolution_changes, 0);
        tx.send_replace(Some(session_frame(truncated_jpeg(64, 48))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    assert_eq!(control.counters().frames_dropped, 8);
}

#[tokio::test]
async fn downscaled_source_change_skips_corrupt_input_and_reuses_decoded_cache() {
    // Downscaled source_dims change skips corrupt input without updating published_source_format.
    let capped_settings = PipelineSettings {
        output_max_dims: Some((32, 32)),
        frame_rate: 60,
        ..PipelineSettings::from_streams(&Streams {
            frame_rate: 60,
            bitrate: 100_000,
            h264: true,
            mjpeg: true,
            ..Streams::default()
        })
    };
    let control = new_control();
    let (mut pipeline, [main, _, _]) = Pipeline::prepare(
        &jpeg_payload(jpeg(32, 32)),
        &capped_settings,
        control.clone(),
    )
    .unwrap();
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        assert_eq!(control.published_source_format(), Some((32, 32)));
        tx.send_replace(Some(session_frame(truncated_jpeg(64, 64))));
        wait_for_drops(&control, 1).await;
        assert_eq!(control.published_source_format(), Some((32, 32)));
        assert_eq!(control.published_format(), Some((32, 32)));
        tx.send_replace(Some(session_frame(jpeg(64, 64))));
        wait_until(&mut || control.published_source_format() == Some((64, 64))).await;
        assert_eq!(control.published_source_format(), Some((64, 64)));
        assert_eq!(control.published_format(), Some((32, 32)));
        control.shutdown();
    });
    result.unwrap();

    // Source-dims-only update installs the decoded frame so the worker reuses both caches.
    let capped_sub_settings = PipelineSettings {
        sub: Some(SubStreamSettings {
            max_width: 32,
            max_height: 32,
            bitrate: 100_000,
            frame_rate: 60,
        }),
        ..capped_settings
    };
    let control = new_control();
    let (mut pipeline, _) = Pipeline::prepare(
        &jpeg_payload(jpeg(32, 32)),
        &capped_sub_settings,
        control.clone(),
    )
    .unwrap();
    let clock = ManualClock::new();
    let mut pacers = StreamPacers::new(60, Some(60), &clock).unwrap();
    let mut health = FrameHealth::default();
    let frame_64 = session_frame(jpeg(64, 64));
    let decision = pipeline
        .maybe_reconfigure(&frame_64.payload, &mut pacers, &mut health)
        .await
        .unwrap();
    assert!(matches!(decision, IngestDecision::Push));
    assert_eq!(control.published_source_format(), Some((64, 64)));
    pipeline
        .processor
        .process(Some((&frame_64, 0)), Some((&frame_64, 0)), [1, 0, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.decode_count, 0);
    assert_eq!(pipeline.processor.sub_scale_count, 0);
}

#[test]
fn atomic_pre_publish_validation_rejects_mixed_validity_frames_without_partial_publish() {
    let corrupt_bytes = corrupt_entropy_jpeg(32, 32);
    assert!(crate::rtp::jpeg::JpegInfo::parse(&corrupt_bytes).is_ok());
    assert!(
        frame_to_i420(
            &jpeg_payload(corrupt_bytes.clone()),
            &mut JpegDecoder::new(),
            &mut I420Frame::default(),
        )
        .is_err()
    );
    let corrupt_frame = session_frame(corrupt_bytes);
    let (mut mjpeg_sub, [_main, mjpeg, sub]) = pipeline_with_fps_and_sub(false, 60, true);
    let good = session_frame(jpeg(32, 32));
    mjpeg_sub
        .processor
        .process(Some((&good, 0)), Some((&good, 0)), [0, 1, 1])
        .unwrap();
    mjpeg.drain_queued();
    sub.drain_queued();
    assert!(matches!(
        mjpeg_sub.processor.process(
            Some((&corrupt_frame, 6_000)),
            Some((&corrupt_frame, 6_000)),
            [0, 2, 2],
        ),
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);
    assert_eq!(mjpeg_sub.processor.epochs, [0, 1, 1]);

    let trailer_bytes = bad_trailer_jpeg(32, 32);
    assert!(
        frame_to_i420(
            &jpeg_payload(trailer_bytes.clone()),
            &mut JpegDecoder::new(),
            &mut I420Frame::default(),
        )
        .is_ok()
    );
    assert_eq!(
        crate::rtp::jpeg::JpegInfo::parse(&trailer_bytes),
        Err(crate::rtp::jpeg::JpegError::BadMarker)
    );
    let trailer_frame = session_frame(trailer_bytes);
    let (mut both, [main, mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    assert!(matches!(
        both.processor
            .process(Some((&trailer_frame, 0)), None, [1, 1, 0]),
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::BadMarker
        ))
    ));
    assert_eq!(main.queued_len(), 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(both.processor.epochs, [0, 0, 0]);

    // Idle call ([0, 0, 0]) and mjpeg-disabled H.264 pipeline remain unaffected.
    both.processor
        .process(Some((&trailer_frame, 12_000)), None, [0, 0, 0])
        .unwrap();
    let h264_only = Streams {
        frame_rate: 60,
        bitrate: 100_000,
        h264: true,
        mjpeg: false,
        ..Streams::default()
    };
    let (mut no_mjpeg, _) =
        prepare_streams(&jpeg_payload(jpeg(32, 32)), &h264_only, new_control()).unwrap();
    no_mjpeg
        .processor
        .process(Some((&trailer_frame, 0)), None, [1, 0, 0])
        .unwrap();
}

#[tokio::test]
async fn cross_capability_join_clears_self_poisoned_last_good_once() {
    // MJPEG-only -> H.264 joins on corrupt_entropy_jpeg clears self-poisoned last_good once.
    let (mut pipeline, [main, mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(corrupt_entropy_jpeg(32, 32))));
    pipeline.frames = rx;
    mjpeg.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        main.on_first_subscriber();
        wait_for_drops(&control, 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(control.counters().frames_dropped, 1);
        main.drain_queued();
        mjpeg.drain_queued();
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        assert!(main.next_packet().await.is_some());
        assert!(mjpeg.next_packet().await.is_some());
        control.shutdown();
    });
    result.unwrap();

    // H.264-only -> MJPEG joins on bad_trailer_jpeg clears self-poisoned last_good once.
    let (mut pipeline, [main, mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    let (tx, rx) = watch::channel(Some(session_frame(bad_trailer_jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        mjpeg.on_first_subscriber();
        wait_for_drops(&control, 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(control.counters().frames_dropped, 1);
        main.drain_queued();
        mjpeg.drain_queued();
        tx.send_replace(Some(session_frame(jpeg(32, 32))));
        assert!(main.next_packet().await.is_some());
        assert!(mjpeg.next_packet().await.is_some());
        control.shutdown();
    });
    result.unwrap();
}

#[tokio::test]
async fn coalesced_session_gen_change_resets_malformed_state() {
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    let ingested = Arc::clone(&pipeline.frames_ingested);
    let (tx, rx) = watch::channel(Some(session_frame_with_gen(jpeg(32, 32), 1)));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame_with_gen(truncated_jpeg(32, 32), 1)
        })
        .await;
        main.on_last_unsubscribe();
        let before_gen2 = ingested.load(Ordering::Relaxed);
        tx.send_replace(Some(session_frame_with_gen(truncated_jpeg(32, 32), 2)));
        wait_until(&mut || ingested.load(Ordering::Relaxed) > before_gen2).await;
        assert!(ingested.load(Ordering::Relaxed) > before_gen2);
        let served_after_gen_change = control.counters().frames_served;
        main.on_first_subscriber();
        wait_for_drops(&control, 9).await;
        for offset in 2..=8_u64 {
            tx.send_replace(Some(session_frame_with_gen(truncated_jpeg(32, 32), 2)));
            wait_for_drops(&control, 8 + offset).await;
        }
        assert_eq!(control.counters().frames_served, served_after_gen_change);
        tx.send_replace(Some(session_frame_with_gen(truncated_jpeg(32, 32), 2)));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    assert_eq!(control.counters().frames_dropped, 16);
}

#[tokio::test]
async fn source_dims_only_valid_frame_resets_malformed_streak_while_idle() {
    let capped_settings = PipelineSettings {
        output_max_dims: Some((32, 32)),
        frame_rate: 60,
        ..PipelineSettings::from_streams(&Streams {
            frame_rate: 60,
            bitrate: 100_000,
            h264: true,
            mjpeg: true,
            ..Streams::default()
        })
    };
    let control = new_control();
    let (mut pipeline, [main, _, _]) = Pipeline::prepare(
        &jpeg_payload(jpeg(32, 32)),
        &capped_settings,
        control.clone(),
    )
    .unwrap();
    let ingested = Arc::clone(&pipeline.frames_ingested);
    let (tx, rx) = watch::channel(Some(session_frame(jpeg(32, 32))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let (result, ()) = tokio::join!(pipeline.run(), async {
        wait_for_served_gt(&control, 0).await;
        send_malformed_burst(&tx, &control, 0, &mut |_| {
            session_frame(truncated_jpeg(64, 64))
        })
        .await;
        main.on_last_unsubscribe();
        let before = ingested.load(Ordering::Relaxed);
        tx.send_replace(Some(session_frame(jpeg(64, 64))));
        wait_until(&mut || {
            ingested.load(Ordering::Relaxed) > before
                && control.published_source_format() == Some((64, 64))
        })
        .await;
        assert_eq!(control.published_source_format(), Some((64, 64)));
        // Keep `main` unsubscribed so the worker never polls `jpeg(64, 64)` and resets the streak.
        send_malformed_burst(&tx, &control, 8, &mut |_| {
            session_frame(truncated_jpeg(32, 32))
        })
        .await;
        assert_eq!(control.counters().frames_dropped, 16);
        tx.send_replace(Some(session_frame(truncated_jpeg(32, 32))));
    });
    assert!(matches!(
        result,
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
}

#[test]
fn mixed_fps_streams_reject_mixed_validity_frame_before_partial_publish() {
    use crate::config::SubStreamConfig;

    let make = |main_fps, sub_fps| {
        let settings = Streams {
            frame_rate: main_fps,
            bitrate: 100_000,
            h264: false,
            mjpeg: true,
            sub: SubStreamConfig {
                enabled: true,
                max_width: 32,
                max_height: 32,
                bitrate: 100_000,
                frame_rate: sub_fps,
            },
            ..Streams::default()
        };
        prepare_streams(&jpeg_payload(jpeg(32, 32)), &settings, new_control()).unwrap()
    };

    let (mut fast_mjpeg, [_main, mjpeg, sub]) = make(60, 15);
    let corrupt = session_frame(corrupt_entropy_jpeg(32, 32));
    assert!(matches!(
        fast_mjpeg
            .processor
            .process(Some((&corrupt, 0)), None, [0, 1, 1]),
        Err(PipelineError::Jpeg(crate::media::JpegError::Malformed(_)))
    ));
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);
    assert_eq!(fast_mjpeg.processor.epochs, [0, 0, 0]);

    let (mut fast_sub, [_main, mjpeg, sub]) = make(15, 60);
    let trailer = session_frame(bad_trailer_jpeg(32, 32));
    assert!(matches!(
        fast_sub
            .processor
            .process(None, Some((&trailer, 0)), [0, 1, 1]),
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::BadMarker
        ))
    ));
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);
    assert_eq!(fast_sub.processor.epochs, [0, 0, 0]);
}

#[tokio::test]
async fn commit_batch_covers_happy_mid_race_and_epoch_paths() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    fn is_ready<F: Future + Unpin>(fut: &mut F) -> bool {
        let mut cx = Context::from_waker(Waker::noop());
        matches!(std::pin::Pin::new(fut).poll(&mut cx), Poll::Ready(_))
    }

    fn pkt(bytes: &[u8]) -> Packet {
        Packet::new(bytes)
    }

    let queue = PacketQueue::new();
    let tx = PacketSender(Arc::clone(&queue));

    // Happy path: pushes full batch with epoch, notifies once, and returns the pushed count.
    let notified = queue.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    assert_eq!(tx.commit_batch(7, vec![pkt(b"a"), pkt(b"b")]), 2);
    assert!(is_ready(&mut notified));
    {
        let state = queue.lock();
        assert_eq!(state.packets.len(), 2);
        assert_eq!(state.packets[0].0, 7);
        assert_eq!(state.packets[1].0, 7);
    }

    // Single-packet batch pushes its packet, notifies once, and returns `1`.
    let notified = queue.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    assert_eq!(tx.commit_batch(8, vec![pkt(b"c")]), 1);
    assert!(is_ready(&mut notified));
    assert_eq!(queue.lock().packets.len(), 3);
    assert_eq!(queue.lock().packets[2].0, 8);

    // Mid-race: receiver closed between lock 1 and lock 2 pushes nothing and suppresses notify.
    let notified = queue.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    queue.lock().receiver_closed = true;
    assert_eq!(tx.commit_batch(9, vec![pkt(b"d")]), 0);
    assert!(!is_ready(&mut notified));
    assert_eq!(queue.lock().packets.len(), 3);

    // Mid-race: queue filled between lock 1 and lock 2 pushes nothing and suppresses notify.
    {
        let mut state = queue.lock();
        state.receiver_closed = false;
        state.packets.resize(QUEUE_CAPACITY, (7, pkt(b"x")));
    }
    assert_eq!(tx.commit_batch(9, vec![pkt(b"e")]), 0);
    assert!(!is_ready(&mut notified));
    assert_eq!(queue.lock().packets.len(), QUEUE_CAPACITY);

    // Mid-race: queue partially filled between lock 1 and lock 2 pushes remaining slots and notifies.
    queue.lock().packets.truncate(QUEUE_CAPACITY - 1);
    assert_eq!(tx.commit_batch(10, vec![pkt(b"f"), pkt(b"g")]), 1);
    assert!(is_ready(&mut notified));
    assert_eq!(queue.lock().packets.len(), QUEUE_CAPACITY);
    assert_eq!(queue.lock().packets.back().unwrap().0, 10);

    // Stale-epoch packets queued via `commit_batch` are skipped by `RuntimeSource::next_packet`.
    let (_pipeline, [main, _, _]) = prepared(true);
    main.on_first_subscriber();
    let sender = PacketSender(Arc::clone(&main.queue));
    assert_eq!(sender.commit_batch(999, vec![pkt(b"stale")]), 1);
    assert_eq!(sender.commit_batch(1, vec![pkt(b"fresh")]), 1);
    assert_eq!(main.next_packet().await.unwrap().as_bytes(), b"fresh");
}

#[test]
fn h264_fmtp_emits_profile_level_id_from_sps_and_omits_when_short() {
    let sps = [0x67, 0x42, 0xc0, 0x1f, 0xda];
    let pps = [0x68, 0xce, 0x3c, 0x80];
    assert_eq!(
        format_h264_fmtp(&sps, &pps),
        "packetization-mode=1;profile-level-id=42c01f;sprop-parameter-sets=Z0LAH9o=,aM48gA=="
    );
    assert_eq!(
        format_h264_fmtp(&sps[..3], &pps),
        "packetization-mode=1;sprop-parameter-sets=Z0LA,aM48gA=="
    );
    assert_eq!(h264_fmtp(None), None);

    let (pipeline, [main, _, _]) = prepared(true);
    let encoder = pipeline.processor.encoder.as_ref().unwrap();
    let [_, a, b, c] = *encoder.sps().first_chunk::<4>().unwrap();
    let expected_prefix = format!(
        "packetization-mode=1;profile-level-id={a:02x}{b:02x}{c:02x};sprop-parameter-sets="
    );
    let fmtp = main.track().fmtp.unwrap();
    assert!(fmtp.starts_with(&expected_prefix), "{fmtp}");
}

fn noop_worker(processor: Processor, _tick: WorkTick) -> tokio::task::JoinHandle<Processed> {
    tokio::spawn(async move { (processor, Ok(())) })
}

struct DualPacerOverrunHarness {
    pipeline: Pipeline,
    sources: [Arc<RuntimeSource>; 3],
    ingested: Arc<AtomicU64>,
    tx: watch::Sender<Option<SessionFrame>>,
    control: Control,
    frame: SessionFrame,
}

fn prepare_dual_pacer_overrun_harness() -> DualPacerOverrunHarness {
    use crate::config::SubStreamConfig;

    let frame = session_frame(jpeg(32, 32));
    let settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 32,
            max_height: 32,
            bitrate: 200_000,
            frame_rate: 10,
        },
        ..Streams::default()
    };
    let (mut pipeline, sources) =
        prepare_streams(&frame.payload, &settings, new_control()).unwrap();
    let ingested = Arc::clone(&pipeline.frames_ingested);
    let (tx, rx) = watch::channel(Some(frame.clone()));
    pipeline.frames = rx;
    let control = pipeline.control.clone();
    DualPacerOverrunHarness {
        pipeline,
        sources,
        ingested,
        tx,
        control,
        frame,
    }
}

#[tokio::test(start_paused = true)]
async fn sub_pacer_overruns_count_only_while_sub_active() {
    let DualPacerOverrunHarness {
        pipeline,
        sources: [_main, _mjpeg, sub],
        ingested,
        tx,
        control,
        frame,
    } = prepare_dual_pacer_overrun_harness();
    sub.on_first_subscriber();
    let (result, ()) = tokio::join!(pipeline.run_with_worker(noop_worker), async {
        // Slot 0 emits immediately for the first frame; main stays unsubscribed throughout.
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 1);
        assert_eq!(control.counters().frames_dropped, 0);

        // First push in slot 1 marks `sub` fresh; second overruns while `sub` is active.
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 2);
        assert_eq!(control.counters().frames_dropped, 0);

        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 3);
        assert_eq!(control.counters().frames_dropped, 1);

        // Unsubscribing suppresses drop accounting while still advancing `seen_drops.sub`.
        sub.on_last_unsubscribe();
        tokio::time::sleep(Duration::from_millis(1)).await;
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 4);
        assert_eq!(control.counters().frames_dropped, 1);

        // Re-subscribing before slot 1 is due counts only subsequent overruns.
        sub.on_first_subscriber();
        tokio::time::sleep(Duration::from_millis(1)).await;
        tx.send_replace(Some(frame));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 5);
        assert_eq!(control.counters().frames_dropped, 2);

        control.shutdown();
    });
    result.unwrap();
}

#[tokio::test(start_paused = true)]
async fn simultaneous_and_divergent_pacer_overruns_account_independently() {
    let DualPacerOverrunHarness {
        pipeline,
        sources: [_main, mjpeg, sub],
        ingested,
        tx,
        control,
        frame,
    } = prepare_dual_pacer_overrun_harness();
    mjpeg.on_first_subscriber();
    sub.on_first_subscriber();
    let (result, ()) = tokio::join!(pipeline.run_with_worker(noop_worker), async {
        // Step 1: t=0 -> t=1ms. Slot 0 emits immediately on both pacers (`frames_dropped == 0`).
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 1);
        assert_eq!(control.counters().frames_dropped, 0);

        // Step 2: t=1ms -> t=3ms (within main slot 1 [0, 66.67ms) and sub slot 1 [0, 100ms)).
        // First push fills slot 1 on both; second push overruns both simultaneously (+2).
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 2);
        assert_eq!(control.counters().frames_dropped, 0);

        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 3);
        assert_eq!(control.counters().frames_dropped, 2);

        // Step 3: t=3ms -> t=70ms. Main emits slot 1 at 66.666666ms (next due 133.333333ms);
        // sub has not reached slot 1 (due 100ms). Pushing one frame fills main slot 2 (0 drop)
        // while overrunning sub slot 1 (+1 -> `frames_dropped == 3`).
        tokio::time::sleep(Duration::from_millis(67)).await;
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 4);
        assert_eq!(control.counters().frames_dropped, 3);

        // Step 4: unsubscribe `sub` at t=71ms and advance to t=136ms so main emits slot 2 at
        // 133.333333ms (next due 200ms) while unsubscribed `sub` stays unpolled past 100ms.
        // First push fills main slot 3 (+0); second overruns main slot 3 (+1 -> 4).
        sub.on_last_unsubscribe();
        tokio::time::sleep(Duration::from_millis(65)).await;
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 5);
        assert_eq!(control.counters().frames_dropped, 3);

        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 6);
        assert_eq!(control.counters().frames_dropped, 4);

        // Step 5: unsubscribe `mjpeg` at t=138ms; two more pushes before t=200ms count 0 drops.
        mjpeg.on_last_unsubscribe();
        tokio::time::sleep(Duration::from_millis(1)).await;
        tx.send_replace(Some(frame.clone()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 7);
        assert_eq!(control.counters().frames_dropped, 4);

        tx.send_replace(Some(frame));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(ingested.load(Ordering::Relaxed), 8);
        assert_eq!(control.counters().frames_dropped, 4);
        assert_eq!(control.counters().queue_drops, 0);

        control.shutdown();
    });
    result.unwrap();
}

#[test]
fn mjpeg_disabled_main_and_sub_encode_reject_frame_mismatch() {
    use crate::config::SubStreamConfig;
    use crate::media::EncodeError;

    let settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: false,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 320,
            max_height: 240,
            bitrate: 100_000,
            frame_rate: 15,
        },
        ..Streams::default()
    };
    let (mut pipeline, _) =
        prepare_streams(&jpeg_payload(jpeg(640, 480)), &settings, new_control()).unwrap();
    let frame320 = session_frame(jpeg(320, 240));
    assert!(matches!(
        pipeline
            .processor
            .process(Some((&frame320, 0)), None, [1, 0, 0]),
        Err(PipelineError::Encode(EncodeError::FrameMismatch { .. }))
    ));
    let frame640_360 = session_frame(jpeg(640, 360));
    assert!(matches!(
        pipeline
            .processor
            .process(None, Some((&frame640_360, 0)), [0, 0, 1]),
        Err(PipelineError::Encode(EncodeError::FrameMismatch { .. }))
    ));
}

#[tokio::test]
async fn mjpeg_packetize_scan_too_large_propagates_without_publishing() {
    let (mut pipeline, [main, mjpeg, sub]) = pipeline_with_fps_and_sub(true, 60, true);
    let frame = session_frame(scan_too_large_jpeg(32, 32));
    assert!(matches!(
        pipeline
            .processor
            .process(Some((&frame, 0)), Some((&frame, 0)), [1, 1, 1]),
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::ScanTooLarge(_)
        ))
    ));
    assert_eq!(main.queued_len(), 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);
    assert_eq!(pipeline.processor.epochs, [0, 0, 0]);

    // Resize path also rejects ScanTooLarge immediately without counting drops or resizing.
    let (mut pipeline, [main, _mjpeg, _sub]) = pipeline_with_fps_and_sub(true, 60, false);
    let (_tx, rx) = watch::channel(Some(session_frame(scan_too_large_jpeg(64, 48))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    let control = pipeline.control.clone();
    assert!(matches!(
        pipeline.run().await,
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::ScanTooLarge(_)
        ))
    ));
    assert_eq!(control.counters().resolution_changes, 0);
    assert_eq!(control.counters().frames_dropped, 0);
}

#[tokio::test]
async fn reconfigure_encoder_open_failure_propagates() {
    let (mut pipeline, [main, _, _]) = pipeline_with_fps_and_sub(true, 60, false);
    pipeline.settings.bitrate = 0;
    let (_tx, rx) = watch::channel(Some(session_frame(jpeg(64, 48))));
    pipeline.frames = rx;
    main.on_first_subscriber();
    assert!(matches!(
        pipeline.run().await,
        Err(PipelineError::Encode(
            crate::media::EncodeError::InvalidBitrate(0)
        ))
    ));
}

#[tokio::test]
async fn subscribe_and_unsubscribe_drain_stale_queue_preserving_fresh_idr() {
    let (mut pipeline, [main, _, _]) = prepared(true);
    let frame32 = session_frame(jpeg(32, 32));
    main.on_first_subscriber();
    {
        let mut state = main.queue.lock();
        state
            .packets
            .resize(QUEUE_CAPACITY, (1, Packet::new(b"stale".as_slice())));
    }
    assert_eq!(main.queued_len(), QUEUE_CAPACITY);
    main.on_last_unsubscribe();
    assert_eq!(main.queued_len(), 0);
    {
        let mut state = main.queue.lock();
        state
            .packets
            .resize(QUEUE_CAPACITY, (1, Packet::new(b"stale".as_slice())));
    }
    assert_eq!(main.queued_len(), QUEUE_CAPACITY);
    main.on_first_subscriber();
    assert_eq!(main.queued_len(), 0);
    pipeline
        .processor
        .process(Some((&frame32, 9_000)), None, [2, 0, 0])
        .unwrap();
    assert_eq!(pipeline.control.counters().queue_drops, 0);
    let first = main.next_packet().await.unwrap();
    assert_eq!(
        crate::rtp::Header::decode(first.as_bytes())
            .unwrap()
            .timestamp,
        9_000
    );
}

#[test]
fn downscaled_jpeg_skips_rfc2435_parse_and_sub_only_tick_skips_mjpeg_reencode() {
    use crate::config::SubStreamConfig;

    let settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        max_width: Some(320),
        max_height: Some(240),
        sub: SubStreamConfig {
            enabled: true,
            max_width: 160,
            max_height: 120,
            bitrate: 100_000,
            frame_rate: 30,
        },
        ..Streams::default()
    };
    let still_640 = session_frame(jpeg(640, 480));
    let (mut pipeline, [_main, mjpeg, sub]) =
        prepare_streams(&still_640.payload, &settings, new_control()).unwrap();
    assert_eq!((pipeline.width, pipeline.height), (320, 240));

    // Sub-only tick with `jpeg_epoch != 0` skips MJPEG validation and re-encoding entirely.
    pipeline
        .processor
        .process(None, Some((&still_640, 0)), [0, 1, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_parse_count, 0);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert!(sub.queued_len() > 0);

    // Main tick on the 640x480 frame skips `ParsedJpeg::parse` and re-encodes once from I420.
    pipeline
        .processor
        .process(Some((&still_640, 6_000)), None, [0, 1, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_parse_count, 0);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);
    assert!(mjpeg.queued_len() > 0);

    // An already-fitting 320x240 JPEG still runs `ParsedJpeg::parse` for zero-copy passthrough.
    let fit_320 = session_frame(jpeg(320, 240));
    pipeline
        .processor
        .process(Some((&fit_320, 12_000)), None, [0, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_parse_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);

    // Unknown `(0, 0)` declared dims still invoke `ParsedJpeg::parse` and fall through to
    // downscale + re-encode when parsed dimensions exceed `format`.
    let unknown_dims_640 = session_payload(FramePayload::Jpeg {
        bytes: Arc::from(jpeg(640, 480)),
        width: 0,
        height: 0,
    });
    pipeline
        .processor
        .process(Some((&unknown_dims_640, 18_000)), None, [0, 1, 0])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_parse_count, 2);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 2);

    // `still_sample` remains gated on `main_work.or(sub_work)` for sub-only Still ticks.
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let (actor, control) = Supervisor::new(
        Factory::new(Vec::new()),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let _actor = actor.with_sampling(samples_tx, Duration::ZERO);
    control.sample_slot().unwrap().begin_session(1);
    let mut still_sub = still_settings(false, true);
    still_sub.sub = SubStreamConfig {
        enabled: true,
        max_width: 160,
        max_height: 120,
        bitrate: 100_000,
        frame_rate: 15,
    };
    let (mut still_pipe, _) = prepare_streams(&still_640.payload, &still_sub, control).unwrap();
    still_pipe
        .processor
        .process(None, Some((&still_640, 0)), [0, 0, 1])
        .unwrap();
    assert_eq!(still_pipe.processor.cache.jpeg_parse_count, 0);
    assert_eq!(still_pipe.processor.cache.jpeg_reencode_count, 1);
    assert_eq!(
        samples_rx
            .borrow_and_update()
            .as_ref()
            .unwrap()
            .meta
            .frame_seq,
        1
    );
}

#[test]
fn unscaled_raw_sub_only_tick_skips_mjpeg_reencode() {
    use crate::config::SubStreamConfig;

    // Unscaled (`output_max_dims == None`) raw YUYV frame on a sub-only tick also skips wasted
    // MJPEG re-encoding because `ensure_i420` already validated it for `sub_work`.
    let raw_settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 32,
            max_height: 24,
            bitrate: 100_000,
            frame_rate: 30,
        },
        ..Streams::default()
    };
    let yuyv_frame = session_payload(crate::supervisor::testing::yuyv_payload(64, 48));
    let (mut raw_pipe, [_raw_main, raw_mjpeg, raw_sub]) =
        prepare_streams(&yuyv_frame.payload, &raw_settings, new_control()).unwrap();
    assert_eq!(raw_pipe.processor.cache.output_max_dims, None);
    raw_pipe
        .processor
        .process(None, Some((&yuyv_frame, 0)), [0, 1, 1])
        .unwrap();
    assert_eq!(raw_pipe.processor.cache.jpeg_parse_count, 0);
    assert_eq!(raw_pipe.processor.cache.jpeg_reencode_count, 0);
    assert_eq!(raw_mjpeg.queued_len(), 0);
    assert!(raw_sub.queued_len() > 0);
    raw_pipe
        .processor
        .process(Some((&yuyv_frame, 6_000)), None, [0, 1, 1])
        .unwrap();
    assert_eq!(raw_pipe.processor.cache.jpeg_parse_count, 0);
    assert_eq!(raw_pipe.processor.cache.jpeg_reencode_count, 1);
    assert!(raw_mjpeg.queued_len() > 0);
}

#[test]
fn unscaled_non_rfc2435_jpeg_sub_only_tick_validates_without_reencoding() {
    use crate::config::SubStreamConfig;
    use crate::media::EncodeError;

    let settings = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 32,
            max_height: 24,
            bitrate: 100_000,
            frame_rate: 30,
        },
        ..Streams::default()
    };
    let brio_64 = session_frame(brio_3dqt_dri_jpeg(64, 48));
    let (mut pipeline, [_main, mjpeg, sub]) =
        prepare_streams(&brio_64.payload, &settings, new_control()).unwrap();
    assert_eq!(pipeline.processor.cache.output_max_dims, None);

    // Sub-only tick with `jpeg_epoch != 0` validates the unscaled non-RFC-2435 JPEG via I420
    // decode and dimension check without running `encode_i420_jpeg`.
    pipeline
        .processor
        .process(None, Some((&brio_64, 0)), [0, 1, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_parse_count, 1);
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert!(sub.queued_len() > 0);

    // Wrong-dimension unscaled non-RFC-2435 JPEG on a sub-only tick is rejected cleanly without
    // re-encoding or publishing.
    sub.drain_queued();
    let brio_32 = session_frame(brio_3dqt_dri_jpeg(32, 32));
    assert!(matches!(
        pipeline
            .processor
            .process(None, Some((&brio_32, 6_000)), [0, 1, 1]),
        Err(PipelineError::Encode(EncodeError::FrameMismatch { .. }))
    ));
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);

    // Malformed unscaled JPEG on a sub-only tick is still rejected before publishing.
    let bad = session_frame(bad_trailer_jpeg(64, 48));
    assert!(matches!(
        pipeline
            .processor
            .process(None, Some((&bad, 12_000)), [0, 1, 1]),
        Err(PipelineError::RtpJpeg(
            crate::rtp::jpeg::JpegError::BadMarker
        ))
    ));
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 0);
    assert_eq!(mjpeg.queued_len(), 0);
    assert_eq!(sub.queued_len(), 0);

    // Main tick re-encodes once and publishes MJPEG packets.
    pipeline
        .processor
        .process(Some((&brio_64, 18_000)), None, [0, 1, 1])
        .unwrap();
    assert_eq!(pipeline.processor.cache.jpeg_reencode_count, 1);
    assert!(mjpeg.queued_len() > 0);
}

#[tokio::test(flavor = "current_thread")]
async fn maybe_reconfigure_keeps_steady_state_inline_and_offloads_source_resize() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    // Cover `finish_blocking` on success, inner error, and aborted worker join error.
    assert!(finish_blocking::<()>(Ok(Ok(()))).is_ok());
    assert!(matches!(
        finish_blocking::<()>(Ok(Err(PipelineError::Random))),
        Err(PipelineError::Random)
    ));
    let aborted = tokio::spawn(std::future::pending::<Result<(), PipelineError>>());
    aborted.abort();
    assert!(matches!(
        finish_blocking(aborted.await),
        Err(PipelineError::Worker)
    ));

    let capped_settings = PipelineSettings {
        output_max_dims: Some((32, 32)),
        frame_rate: 30,
        sub: Some(SubStreamSettings {
            max_width: 32,
            max_height: 32,
            bitrate: 100_000,
            frame_rate: 30,
        }),
        ..PipelineSettings::from_streams(&Streams {
            frame_rate: 30,
            bitrate: 100_000,
            h264: true,
            mjpeg: true,
            ..Streams::default()
        })
    };
    let control = new_control();
    let frame_32 = session_frame(jpeg(32, 32));
    let (mut pipeline, _) =
        Pipeline::prepare(&frame_32.payload, &capped_settings, control.clone()).unwrap();
    let clock = ManualClock::new();
    let mut pacers = StreamPacers::new(30, Some(30), &clock).unwrap();
    let mut health = FrameHealth::default();

    // Steady-state frame resolves immediately on the first poll without spawning blocking work.
    {
        let mut fut =
            std::pin::pin!(pipeline.maybe_reconfigure(&frame_32.payload, &mut pacers, &mut health));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            Poll::Ready(Ok(IngestDecision::Push))
        ));
    }

    // Transient malformed resize skips cleanly without touching active encoders.
    let bad_64 = session_frame(truncated_jpeg(64, 64));
    let skipped = pipeline
        .maybe_reconfigure(&bad_64.payload, &mut pacers, &mut health)
        .await
        .unwrap();
    assert!(matches!(skipped, IngestDecision::Skip));
    assert!(pipeline.processor.encoder.is_some());
    assert!(pipeline.processor.sub_encoder.is_some());
    assert_eq!(control.counters().frames_dropped, 1);
    assert_eq!(control.counters().resolution_changes, 0);
    assert_eq!(control.published_source_format(), Some((32, 32)));

    // Source-only resize offloads decode, updates source_dims, and resets malformed streak.
    let good_64 = session_frame(jpeg(64, 64));
    let pushed = pipeline
        .maybe_reconfigure(&good_64.payload, &mut pacers, &mut health)
        .await
        .unwrap();
    assert!(matches!(pushed, IngestDecision::Push));
    assert_eq!(control.published_source_format(), Some((64, 64)));
    assert_eq!(control.published_format(), Some((32, 32)));
    assert_eq!(control.counters().resolution_changes, 0);
    assert_eq!(health.consecutive_malformed, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn maybe_reconfigure_offloads_full_encoder_reconfigure_and_invokes_hook() {
    use crate::config::SubStreamConfig;

    let unscaled = Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            max_width: 32,
            max_height: 24,
            bitrate: 100_000,
            frame_rate: 15,
        },
        ..Streams::default()
    };
    let control = new_control();
    let frame_32 = session_frame(jpeg(32, 32));
    let (mut pipeline, _) = prepare_streams(&frame_32.payload, &unscaled, control.clone()).unwrap();
    let seen_resizes = Arc::new(StdMutex::new(Vec::new()));
    let hook_resizes = Arc::clone(&seen_resizes);
    pipeline = pipeline.with_reconfigure(move |w, h, sub| {
        hook_resizes.lock().unwrap().push((
            w.get(),
            h.get(),
            sub.map(|(sw, sh)| (sw.get(), sh.get())),
        ));
    });
    let clock = ManualClock::new();
    let mut pacers = StreamPacers::new(15, Some(15), &clock).unwrap();
    let mut health = FrameHealth::default();
    let frame_64_48 = session_frame(jpeg(64, 48));
    let reconfigured = pipeline
        .maybe_reconfigure(&frame_64_48.payload, &mut pacers, &mut health)
        .await
        .unwrap();
    assert!(matches!(reconfigured, IngestDecision::Push));
    assert_eq!((pipeline.width, pipeline.height), (64, 48));
    assert_eq!(pipeline.sub_dims, Some((32, 24)));
    assert!(pipeline.processor.encoder.is_some());
    assert!(pipeline.processor.sub_encoder.is_some());
    assert_eq!(control.counters().resolution_changes, 1);
    assert_eq!(
        *seen_resizes.lock().unwrap(),
        vec![(64, 48, Some((32, 24)))]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn prepare_async_and_drop_processor_async_offload_and_propagate_errors() {
    let settings = PipelineSettings::from_streams(&Streams {
        frame_rate: 15,
        bitrate: 100_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    });
    let control = new_control();
    let (pipeline, [main, _, _]) =
        Pipeline::prepare_async(jpeg_payload(jpeg(32, 32)), settings.clone(), control)
            .await
            .unwrap();
    assert_eq!((pipeline.width, pipeline.height), (32, 32));
    assert_eq!(pipeline.encoder_backend(), Some("software"));

    // Async teardown drops the processor (including PacketSenders) off-executor cleanly.
    pipeline.drop_processor_async().await;
    assert_eq!(main.next_packet().await, None);

    // Invalid first frame propagates the typed PipelineError from the blocking worker.
    let err = Pipeline::prepare_async(
        jpeg_payload(b"not a jpeg".as_slice()),
        settings,
        new_control(),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(
        err,
        PipelineError::Jpeg(crate::media::JpegError::Malformed(_))
    ));
}

#[test]
fn ensure_i420_preserves_cached_jpeg_for_same_arc_and_clears_for_new_arc() {
    let (mut pipeline, _) = prepared(true);
    let frame_a = session_frame(jpeg(32, 32));
    let frame_b = session_frame(jpeg(32, 32));
    let cache = &mut pipeline.processor.cache;

    let _ = cache
        .ensure_rfc2435_jpeg(&frame_a.payload, (32, 32))
        .unwrap();
    assert_eq!(cache.jpeg_parse_count, 1);
    assert!(cache.cached_jpeg.is_some());

    cache.ensure_i420(&frame_a.payload).unwrap();
    assert_eq!(cache.decode_count, 1);
    assert!(cache.cached_jpeg.is_some());

    let _ = cache
        .ensure_rfc2435_jpeg(&frame_a.payload, (32, 32))
        .unwrap();
    assert_eq!(cache.jpeg_parse_count, 1);

    cache.ensure_i420(&frame_b.payload).unwrap();
    assert_eq!(cache.decode_count, 2);
    assert!(cache.cached_jpeg.is_none());
}

#[test]
fn decode_and_scale_bypasses_copy_for_aligned_raw_and_jpeg_and_downscales_otherwise() {
    let base = PipelineSettings::from_streams(&Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        ..Streams::default()
    });

    // Aligned raw YUYV (1280x720) with mjpeg = true converts directly into `frame`.
    let raw_1280 = crate::supervisor::testing::yuyv_payload(1280, 720);
    let decoded_raw = decode_and_validate_frame(&raw_1280, &base).unwrap();
    assert_eq!(decoded_raw.source_dims, (1280, 720));
    assert_eq!(
        (decoded_raw.frame.width(), decoded_raw.frame.height()),
        (1280, 720)
    );
    assert_eq!(decoded_raw.decode_buf.width(), I420Frame::default().width());

    let raw_64 = crate::supervisor::testing::yuyv_payload(64, 48);
    let (mut raw_pipe, _) = Pipeline::prepare(&raw_64, &base, new_control()).unwrap();
    raw_pipe.processor.cache.ensure_i420(&raw_1280).unwrap();
    assert_eq!(
        raw_pipe.processor.cache.decode_buf.width(),
        I420Frame::default().width()
    );
    assert_eq!(
        (
            raw_pipe.processor.cache.frame.width(),
            raw_pipe.processor.cache.frame.height()
        ),
        (1280, 720)
    );

    // Unaligned raw YUYV (340x340) with mjpeg = true still uses `decode_buf` to downscale.
    let raw_340 = crate::supervisor::testing::yuyv_payload(340, 340);
    let decoded_raw_scaled = decode_and_validate_frame(&raw_340, &base).unwrap();
    assert_eq!(decoded_raw_scaled.source_dims, (340, 340));
    assert_eq!(
        (
            decoded_raw_scaled.frame.width(),
            decoded_raw_scaled.frame.height()
        ),
        (336, 336)
    );
    assert_eq!(decoded_raw_scaled.decode_buf.width(), 340);

    // Already-fitting JPEG (1024x680) within (1920, 1080) swaps buffers without scaling.
    let fit_settings = PipelineSettings {
        output_max_dims: Some((1920, 1080)),
        ..base.clone()
    };
    let jpeg_1024 = jpeg_payload(jpeg(1024, 680));
    let decoded_jpeg = decode_and_validate_frame(&jpeg_1024, &fit_settings).unwrap();
    assert_eq!(decoded_jpeg.source_dims, (1024, 680));
    assert_eq!(
        (decoded_jpeg.frame.width(), decoded_jpeg.frame.height()),
        (1024, 680)
    );
    assert_eq!(
        decoded_jpeg.decode_buf.width(),
        I420Frame::default().width()
    );

    // Oversized JPEG (640x480) against (320, 240) downscales via `decode_buf`.
    let downscale_settings = PipelineSettings {
        output_max_dims: Some((320, 240)),
        ..base
    };
    let jpeg_640 = jpeg_payload(jpeg(640, 480));
    let decoded_jpeg_scaled = decode_and_validate_frame(&jpeg_640, &downscale_settings).unwrap();
    assert_eq!(decoded_jpeg_scaled.source_dims, (640, 480));
    assert_eq!(
        (
            decoded_jpeg_scaled.frame.width(),
            decoded_jpeg_scaled.frame.height()
        ),
        (320, 240)
    );
    assert_eq!(decoded_jpeg_scaled.decode_buf.width(), 640);
}
