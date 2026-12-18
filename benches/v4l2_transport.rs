//! Benchmark for the per-frame receive and idle-drain paths of `V4l2Camera` over `SimV4l2Bus`.
//!
//! Measures validated frame delivery (`MJPG`, `NV12`, and `340x340 GREY` IR) and zero-copy
//! `KeepWarm` idle draining through the portable V4L2 camera lifecycle.
//!
//! References:
//! - [Linux V4L2 Streaming I/O](https://docs.kernel.org/userspace-api/media/v4l/mmap.html)

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tethercam::supervisor::{CameraSession, V4l2Session};
use tethercam::transport::v4l2::{
    IdlePolicy, SelectFilter, SimV4l2Bus, StreamKind, V4l2Camera, V4l2CameraConfig,
};

fn v4l2_receive(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    assert!(runtime.is_ok(), "benchmark runtime must build");
    let Ok(runtime) = runtime else { return };

    let mut group = c.benchmark_group("v4l2_transport");

    // 1280x720 MJPG on Logitech Brio 4K USB 3.0.
    let bus = SimV4l2Bus::brio_4k_usb3();
    let fixture = std::sync::Arc::from(&[0xff, 0xd8, 0xff, 0xd9][..]);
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

    // 1280x720 NV12 on Logitech Brio 4K USB 3.0 (mjpeg_enabled = false selects NV12).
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

    // 340x340 GREY IR on Logitech Brio 4K.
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

criterion_group!(benches, v4l2_receive);
criterion_main!(benches);
