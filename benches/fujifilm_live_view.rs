//! Benchmark the Fujifilm live-view JPEG validator/decoder on a 46 KiB synthetic frame.
//!
//! The synthetic marker-delimited preview is 46 KiB, comparable to the Sony and Canon live-view
//! benchmarks; it is not an encoded image. Trailing zero padding exercises the NUL-trimming path.
//!
//! References:
//! - `docs/architecture.md`, "Fujifilm PTP driver contract"

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tethercam::fujifilm::{decode_live_view_frame, validate_live_view_jpeg};

const JPEG_LEN: usize = 46 * 1024;

fn live_view_decode(c: &mut Criterion) {
    let mut response = Vec::with_capacity(JPEG_LEN + 8);
    response.extend_from_slice(&[0xFF, 0xD8]);
    response.resize(JPEG_LEN - 2, 0xA5);
    response.extend_from_slice(&[0xFF, 0xD9, 0, 0, 0, 0]);

    assert!(decode_live_view_frame(&response).is_ok());
    let mut group = c.benchmark_group("fujifilm_live_view");
    group.throughput(Throughput::Bytes(JPEG_LEN as u64));
    group.bench_function("decode_46k", |b| {
        b.iter(|| black_box(decode_live_view_frame(black_box(&response))));
    });
    group.bench_function("validate_owned_46k", |b| {
        b.iter(|| black_box(validate_live_view_jpeg(black_box(response.clone()))));
    });
    group.finish();
}

criterion_group!(benches, live_view_decode);
criterion_main!(benches);
