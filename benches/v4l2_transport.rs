//! Benchmark for the per-frame receive, padded-stride validation, and idle-drain paths of
//! `V4l2Camera` over `SimV4l2Bus`.
//!
//! Measures validated frame delivery (`MJPG`, `NV12`, `340x340 GREY` IR, and padded-stride `YUYV`)
//! and zero-copy `KeepWarm` idle draining through the portable V4L2 camera lifecycle.
//!
//! References:
//! - [Linux V4L2 Streaming I/O](https://docs.kernel.org/userspace-api/media/v4l/mmap.html)

use std::hint::black_box;
use std::sync::Arc;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use tethercam::supervisor::{CameraSession, V4l2Session};
use tethercam::transport::v4l2::{
    FourCc, IdlePolicy, NegotiatedFormat, Quantization, SelectFilter, SimV4l2Bus, StreamKind,
    V4l2Buffer, V4l2Camera, V4l2CameraConfig, validate_frame,
};

fn mjpeg_720p_fixture() -> Arc<[u8]> {
    let mut state = 0x9E37_79B9_u32;
    let mut rgb = Vec::with_capacity(1280 * 720 * 3);
    for y in 0..720_usize {
        for x in 0..1280_usize {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = u8::try_from(state >> 29).unwrap_or(0);
            let r = u8::try_from((x / 3 + y / 5) % 200).unwrap_or(0) + noise;
            let g = u8::try_from((x / 4 + y / 2) % 180).unwrap_or(0) + noise;
            let b = u8::try_from((x + y) % 120).unwrap_or(0) + noise;
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new(&mut out, 85);
    enc.set_sampling_factor(SamplingFactor::F_2_2);
    let encoded = enc.encode(&rgb, 1280, 720, ColorType::Rgb);
    assert!(encoded.is_ok(), "synthetic 720p MJPEG fixture must encode");
    Arc::from(out)
}

fn bench_mjpg(c: &mut Criterion, runtime: &tokio::runtime::Runtime) {
    let mut group = c.benchmark_group("v4l2_transport");
    let bus = SimV4l2Bus::brio_4k_usb3();
    let fixture = mjpeg_720p_fixture();
    bus.set_mjpeg_payload(&fixture, (1280, 720));
    let mjpg_cam = V4l2Camera::open(
        bus,
        V4l2CameraConfig {
            idle_policy: IdlePolicy::KeepWarm,
            ..V4l2CameraConfig::default()
        },
    );
    assert!(mjpg_cam.is_ok(), "mjpg camera must open");
    if let Ok(mut cam) = mjpg_cam {
        group.throughput(Throughput::Elements(1));
        group.bench_function("next_frame_mjpg_720p", |b| {
            b.iter(|| {
                let frame = runtime.block_on(cam.next_frame());
                assert!(frame.is_ok(), "mjpg frame must succeed");
                black_box(frame)
            });
        });
        group.bench_function("drain_idle_keep_warm", |b| {
            b.iter(|| {
                let drained = runtime.block_on(cam.drain_idle_frame());
                assert!(drained.is_ok(), "idle drain must succeed");
                black_box(drained)
            });
        });
        let mut session = V4l2Session::new(cam);
        group.bench_function("session_fetch_mjpg_payload", |b| {
            b.iter(|| {
                let frame = runtime.block_on(session.next_frame());
                assert!(frame.is_ok(), "session frame must succeed");
                black_box(frame)
            });
        });
        let _ = session.into_camera().close();
    }
    group.finish();
}

fn bench_nv12(c: &mut Criterion, runtime: &tokio::runtime::Runtime) {
    let mut group = c.benchmark_group("v4l2_transport");
    let nv12_cam = V4l2Camera::open(
        SimV4l2Bus::brio_4k_usb3(),
        V4l2CameraConfig {
            mjpeg_enabled: false,
            ..V4l2CameraConfig::default()
        },
    );
    assert!(nv12_cam.is_ok(), "nv12 camera must open");
    if let Ok(mut cam) = nv12_cam {
        group.throughput(Throughput::Bytes(1280 * 720 * 3 / 2));
        group.bench_function("next_frame_nv12_720p", |b| {
            b.iter(|| {
                let frame = runtime.block_on(cam.next_frame());
                assert!(frame.is_ok(), "nv12 frame must succeed");
                black_box(frame)
            });
        });
        let mut session = V4l2Session::new(cam);
        group.bench_function("session_fetch_nv12_payload", |b| {
            b.iter(|| {
                let frame = runtime.block_on(session.next_frame());
                assert!(frame.is_ok(), "nv12 session frame must succeed");
                black_box(frame)
            });
        });
        let _ = session.into_camera().close();
    }
    group.finish();
}

fn bench_ir(c: &mut Criterion, runtime: &tokio::runtime::Runtime) {
    let mut group = c.benchmark_group("v4l2_transport");
    let ir_cam = V4l2Camera::open(
        SimV4l2Bus::brio_4k_usb3(),
        V4l2CameraConfig {
            filter: SelectFilter {
                stream: StreamKind::Ir,
                ..SelectFilter::default()
            },
            ..V4l2CameraConfig::default()
        },
    );
    assert!(ir_cam.is_ok(), "ir camera must open");
    if let Ok(mut cam) = ir_cam {
        group.throughput(Throughput::Bytes(340 * 340));
        group.bench_function("next_frame_grey_340x340_ir", |b| {
            b.iter(|| {
                let frame = runtime.block_on(cam.next_frame());
                assert!(frame.is_ok(), "ir frame must succeed");
                black_box(frame)
            });
        });
        let _ = cam.close();
    }
    group.finish();
}

fn bench_padded_yuyv(c: &mut Criterion) {
    const WIDTH: u32 = 1280;
    const HEIGHT: u32 = 720;
    const PADDED_STRIDE: usize = 1280 * 2 + 64;
    const PADDED_LEN: usize = PADDED_STRIDE * 720;
    const TIGHT_LEN: usize = 1280 * 720 * 2;

    let padded_bytes: Arc<[u8]> = Arc::from(
        (0..PADDED_LEN)
            .map(|i| u8::try_from(i % 256).unwrap_or(0))
            .collect::<Vec<_>>(),
    );
    let format = NegotiatedFormat {
        fourcc: FourCc::YUYV,
        width: WIDTH,
        height: HEIGHT,
        bytes_per_line: WIDTH * 2 + 64,
        size_image: (WIDTH * 2 + 64) * HEIGHT,
        quantization: Quantization::Limited,
        interval: None,
    };

    let mut group = c.benchmark_group("v4l2_transport");
    group.throughput(Throughput::Bytes(u64::from(WIDTH) * u64::from(HEIGHT) * 2));
    group.bench_function("validate_frame_yuyv_720p_padded_stride", |b| {
        b.iter(|| {
            let buffer = V4l2Buffer {
                bytes: Arc::clone(&padded_bytes),
                sequence: 0,
                timestamp_us: 0,
            };
            let frame = validate_frame(black_box(&format), buffer);
            assert!(
                frame.as_ref().is_ok_and(|f| f.bytes.len() == TIGHT_LEN),
                "padded yuyv frame must repack to tight stride"
            );
            black_box(frame)
        });
    });
    group.finish();
}

fn v4l2_receive(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    assert!(runtime.is_ok(), "benchmark runtime must build");
    let Ok(runtime) = runtime else { return };

    bench_mjpg(c, &runtime);
    bench_nv12(c, &runtime);
    bench_ir(c, &runtime);
    bench_padded_yuyv(c);
}

criterion_group!(benches, v4l2_receive);
criterion_main!(benches);
