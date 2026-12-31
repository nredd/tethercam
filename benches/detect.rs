//! Benchmarks for the local object detection core hot paths at live-view size (1024x680).
//!
//! Measures warm reusable JPEG-to-RGB decode + letterbox packing (`NanoDet-Plus` 320x320 CHW,
//! `YOLOX` 416x416 CHW, and HWC), class-wise NMS across realistic candidate counts, and steady-
//! state lifecycle state-machine transitions. Setup or timed failures exit non-zero instead of
//! benchmarking an error path.

use std::cell::Cell;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{Criterion, Throughput};
use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use thiserror::Error;

#[cfg(feature = "detect-onnx")]
use tethercam::detect::{DecodeOptions, ModelFormat, onnx};
use tethercam::detect::{
    Detection, LetterboxSpec, LifecycleConfig, LifecycleError, LifecycleTracker, MqttEvent,
    NormalizedBox, ObjectClass, PixelLayout, PreprocessError, Preprocessor, Qos, RgbFrame,
    SampledFrameMeta, TypeError, mqtt, nms,
};
use tethercam::media::{ColorRange, FrameError, FramePayload};

const WIDTH: u16 = 1024;
const HEIGHT: u16 = 680;

/// Deterministic textured synthetic live-view scene as RGB.
fn scene_rgb() -> Vec<u8> {
    let mut state = 0x9E37_79B9_u32;
    let mut rgb = Vec::with_capacity(usize::from(WIDTH) * usize::from(HEIGHT) * 3);
    for y in 0..usize::from(HEIGHT) {
        for x in 0..usize::from(WIDTH) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = u8::try_from(state >> 29).unwrap_or(0);
            let r = u8::try_from((x / 3 + y / 5) % 200).unwrap_or(0) + noise;
            let g = u8::try_from((x / 4 + y / 2) % 180).unwrap_or(0) + noise;
            let b = u8::try_from((x + y) % 120).unwrap_or(0) + noise;
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    rgb
}

#[derive(Debug, Error)]
enum BenchError {
    #[error("synthetic JPEG: {0}")]
    Jpeg(#[from] jpeg_encoder::EncodingError),
    #[error("preprocess: {0}")]
    Preprocess(#[from] PreprocessError),
    #[error("type validation: {0}")]
    Type(#[from] TypeError),
    #[error("frame validation: {0}")]
    Frame(#[from] FrameError),
    #[error("lifecycle: {0}")]
    Lifecycle(#[from] LifecycleError),
    #[error("lifecycle tracker emitted no event during setup")]
    MissingLifecycleEvent,
    #[error("'{0}' timed iterations failed: the numbers above measure an error path")]
    TimedFailures(u64),
}

type Failures = Cell<u64>;

fn check(failures: &Failures, ok: bool) {
    if !ok {
        failures.set(failures.get().saturating_add(1));
    }
}

fn encode_jpeg(rgb: &[u8], sampling: SamplingFactor) -> Result<Vec<u8>, BenchError> {
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new(&mut out, 85);
    enc.set_sampling_factor(sampling);
    enc.encode(rgb, WIDTH, HEIGHT, ColorType::Rgb)?;
    Ok(out)
}

fn bench_preprocess(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_preprocess_1024x680");
    group.throughput(Throughput::Elements(1));
    let rgb = scene_rgb();
    let jpeg_420 = encode_jpeg(&rgb, SamplingFactor::F_2_2)?;
    let jpeg_422 = encode_jpeg(&rgb, SamplingFactor::F_2_1)?;

    let specs = [
        (
            "nanodet_320_chw_420",
            LetterboxSpec::nanodet_plus(320, 320)?,
            &jpeg_420,
        ),
        (
            "yolox_416_chw_420",
            LetterboxSpec::yolox(416, 416)?,
            &jpeg_420,
        ),
        (
            "nanodet_320_chw_422",
            LetterboxSpec::nanodet_plus(320, 320)?,
            &jpeg_422,
        ),
        (
            "hwc_320_420",
            LetterboxSpec::new(
                320,
                320,
                PixelLayout::Hwc,
                [0.0, 0.0, 0.0],
                [1.0, 1.0, 1.0],
                114.0,
            )?,
            &jpeg_420,
        ),
    ];

    for (name, spec, jpeg) in specs {
        let mut pre = Preprocessor::new();
        let mut frame = RgbFrame::default();
        let mut tensor = Vec::new();
        // Warm up buffers and verify outside the timed loop.
        pre.decode_and_letterbox(jpeg, &spec, &mut frame, &mut tensor)?;
        group.bench_function(name, |b| {
            b.iter(|| {
                let ok = pre
                    .decode_and_letterbox(black_box(jpeg), &spec, &mut frame, &mut tensor)
                    .is_ok();
                check(failures, ok);
            });
        });
    }
    group.finish();
    Ok(())
}

fn synthetic_candidates(count: usize) -> Result<Vec<Detection>, BenchError> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let class = if i % 2 == 0 {
            ObjectClass::Person
        } else {
            ObjectClass::Vehicle
        };
        let slot = u16::try_from(i % 16).unwrap_or(0);
        let jitter = u16::try_from((i / 16) % 16).unwrap_or(0);
        let x_min = (f32::from(slot) * 0.05 + f32::from(jitter) * 0.002).min(0.8);
        let y_min = (f32::from((slot * 3) % 16) * 0.05 + f32::from(jitter) * 0.002).min(0.8);
        let bbox = NormalizedBox::new(
            x_min,
            y_min,
            (x_min + 0.18).min(1.0),
            (y_min + 0.18).min(1.0),
        )?;
        let conf = 0.25 + f32::from(u16::try_from(i % 70).unwrap_or(0)) * 0.01;
        out.push(Detection::new(class, conf, bbox)?);
    }
    Ok(out)
}

fn bench_nms(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_nms");
    group.throughput(Throughput::Elements(1));
    for count in [32_usize, 256] {
        let candidates = synthetic_candidates(count)?;
        group.bench_function(format!("candidates_{count}"), |b| {
            b.iter(|| {
                let kept = nms(black_box(candidates.clone()), 0.45, 32);
                check(failures, !kept.is_empty());
            });
        });
    }
    group.finish();
    Ok(())
}

fn bench_lifecycle(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_lifecycle");
    group.throughput(Throughput::Elements(1));
    let person = Detection::new(
        ObjectClass::Person,
        0.85,
        NormalizedBox::new(0.1, 0.2, 0.4, 0.8)?,
    )?;
    let vehicle = Detection::new(
        ObjectClass::Vehicle,
        0.78,
        NormalizedBox::new(0.5, 0.3, 0.9, 0.85)?,
    )?;
    let dets = [person, vehicle];
    let mut tracker = LifecycleTracker::new("bench-run", LifecycleConfig::default())?;
    let mut now = Instant::now();
    let mut utc_ms = 1_700_000_000_000_i64;
    let mut seq = 0_u64;
    let step = Duration::from_secs(1);

    group.bench_function("steady_state_1fps", |b| {
        b.iter(|| {
            seq = seq.saturating_add(1);
            now += step;
            utc_ms = utc_ms.saturating_add(1_000);
            let meta = SampledFrameMeta {
                session_gen: 1,
                frame_seq: seq,
                captured_mono: now,
                captured_utc_ms: utc_ms,
            };
            let events = tracker.on_detections(meta, black_box(&dets));
            check(failures, events.len() <= 2);
        });
    });
    group.finish();
    Ok(())
}

fn bench_mqtt_encode(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_mqtt_encode");
    group.throughput(Throughput::Elements(1));
    let mut cfg = LifecycleConfig::default();
    cfg.min_consecutive_hits = 1;
    let mut tracker = LifecycleTracker::new("bench-run", cfg)?;
    let person = Detection::new(
        ObjectClass::Person,
        0.88,
        NormalizedBox::new(0.1, 0.2, 0.4, 0.8)?,
    )?;
    let meta = SampledFrameMeta {
        session_gen: 1,
        frame_seq: 42,
        captured_mono: Instant::now(),
        captured_utc_ms: 1_700_000_000_000,
    };
    let detection_event = tracker
        .on_detections(meta, &[person])
        .into_iter()
        .next()
        .ok_or(BenchError::MissingLifecycleEvent)?;
    let event = MqttEvent::from_detection(detection_event, 12_345);
    let topic = mqtt::event_topic("tethercam", ObjectClass::Person);
    group.bench_function("ha_event_qos1_publish", |b| {
        b.iter(|| {
            let payload = mqtt::build_event_payload("bench-run", black_box(&event));
            let pkt =
                mqtt::encode_publish(&topic, payload.as_bytes(), Qos::AtLeastOnce, Some(1), false);
            check(failures, pkt.is_ok());
        });
    });
    group.finish();
    Ok(())
}

#[cfg(feature = "detect-onnx")]
fn bench_onnx_postprocess(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_onnx_postprocess");
    group.throughput(Throughput::Elements(1));

    let frame = RgbFrame::new(u32::from(WIDTH), u32::from(HEIGHT), scene_rgb())?;
    let mut pre = Preprocessor::new();
    let mut buf = Vec::new();

    let nano_t = pre.letterbox_into(
        &frame,
        &ModelFormat::NanoDetPlus320.letterbox_spec(),
        &mut buf,
    );
    let mut nano_out = vec![0.0_f32; 2125 * 112];
    for cell in [100_usize, 820, 1500] {
        if let Some(row) = nano_out.as_chunks_mut::<112>().0.get_mut(cell) {
            if let Some(slot) = row.first_mut() {
                *slot = 0.85;
            }
            for side in 0..4 {
                if let Some(slot) = row.get_mut(80 + side * 8 + 3) {
                    *slot = 8.0;
                }
            }
        }
    }
    let opts = DecodeOptions::default();
    group.bench_function("nanodet_plus_320", |b| {
        b.iter(|| {
            let res = onnx::decode_model_output(
                ModelFormat::NanoDetPlus320,
                [1, 2125, 112],
                black_box(&nano_out),
                &nano_t,
                opts,
            );
            check(failures, res.is_ok());
        });
    });

    let yolox_t = pre.letterbox_into(
        &frame,
        &ModelFormat::YoloxNano416.letterbox_spec(),
        &mut buf,
    );
    let mut yolox_out = vec![0.0_f32; 3549 * 85];
    for cell in [200_usize, 1378, 2900] {
        if let Some(row) = yolox_out.as_chunks_mut::<85>().0.get_mut(cell)
            && let Some(head) = row.get_mut(2..6)
        {
            head.copy_from_slice(&[2.5, 2.5, 0.90, 0.85]);
        }
    }
    group.bench_function("yolox_nano_416", |b| {
        b.iter(|| {
            let res = onnx::decode_model_output(
                ModelFormat::YoloxNano416,
                [1, 3549, 85],
                black_box(&yolox_out),
                &yolox_t,
                opts,
            );
            check(failures, res.is_ok());
        });
    });

    group.finish();
    Ok(())
}

fn bench_decode_raw_frame(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("detect_decode_frame_into");
    group.throughput(Throughput::Elements(1));

    let yuyv_bytes: Vec<u8> = (0..1280 * 720 * 2)
        .map(|i| u8::try_from(16 + (i % 220)).unwrap_or(16))
        .collect();
    let yuyv = FramePayload::yuyv(Arc::from(yuyv_bytes), 1280, 720, ColorRange::Limited)?;
    let mut pre = Preprocessor::new();
    let mut rgb = RgbFrame::default();
    pre.decode_frame_into(&yuyv, &mut rgb)?;
    group.bench_function("yuyv_1280x720", |b| {
        b.iter(|| {
            check(
                failures,
                pre.decode_frame_into(black_box(&yuyv), &mut rgb).is_ok(),
            );
        });
    });

    let nv12_bytes: Vec<u8> = (0..1280 * 720 * 3 / 2)
        .map(|i| u8::try_from(16 + (i % 220)).unwrap_or(16))
        .collect();
    let nv12 = FramePayload::nv12(Arc::from(nv12_bytes), 1280, 720, ColorRange::Limited)?;
    let mut nv12_rgb = RgbFrame::default();
    pre.decode_frame_into(&nv12, &mut nv12_rgb)?;
    group.bench_function("nv12_1280x720", |b| {
        b.iter(|| {
            check(
                failures,
                pre.decode_frame_into(black_box(&nv12), &mut nv12_rgb)
                    .is_ok(),
            );
        });
    });

    let grey_bytes: Vec<u8> = (0..340 * 340)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let grey = FramePayload::grey8(Arc::from(grey_bytes), 340, 340, ColorRange::Full)?;
    let mut ir_rgb = RgbFrame::default();
    pre.decode_frame_into(&grey, &mut ir_rgb)?;
    group.bench_function("grey8_340x340", |b| {
        b.iter(|| {
            check(
                failures,
                pre.decode_frame_into(black_box(&grey), &mut ir_rgb).is_ok(),
            );
        });
    });

    let y16_bytes: Vec<u8> = (0..340 * 340 * 2)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let y16 = FramePayload::y16(Arc::from(y16_bytes), 340, 340, ColorRange::Full)?;
    let mut y16_rgb = RgbFrame::default();
    pre.decode_frame_into(&y16, &mut y16_rgb)?;
    group.bench_function("y16_340x340", |b| {
        b.iter(|| {
            check(
                failures,
                pre.decode_frame_into(black_box(&y16), &mut y16_rgb).is_ok(),
            );
        });
    });

    group.finish();
    Ok(())
}

fn main() -> Result<(), BenchError> {
    let mut criterion = Criterion::default().configure_from_args();
    let failures = Failures::new(0);
    bench_preprocess(&mut criterion, &failures)?;
    bench_decode_raw_frame(&mut criterion, &failures)?;
    bench_nms(&mut criterion, &failures)?;
    bench_lifecycle(&mut criterion, &failures)?;
    bench_mqtt_encode(&mut criterion, &failures)?;
    #[cfg(feature = "detect-onnx")]
    bench_onnx_postprocess(&mut criterion, &failures)?;
    criterion.final_summary();
    match failures.get() {
        0 => Ok(()),
        n => Err(BenchError::TimedFailures(n)),
    }
}
