//! Benchmark the Nikon live-view header scan and JPEG extraction.
//!
//! The synthetic marker-delimited preview is 46 KiB, comparable to the Sony and Canon
//! live-view benchmarks; it is not an encoded image. A 384-byte Nikon metadata header
//! precedes the padded JPEG payload.
//!
//! References:
//! - `docs/architecture.md`, "Nikon PTP driver contract"

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tethercam::nikon::decode_live_view_frame;

const HEADER_LEN: usize = 384;
const JPEG_LEN: usize = 46 * 1024;

fn live_view_decode(c: &mut Criterion) {
    let mut response = vec![0x33; HEADER_LEN];
    response.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xDB]);
    response.resize(response.len() + JPEG_LEN - 6, 0xA5);
    response.extend_from_slice(&[0xFF, 0xD9, 0, 0, 0, 0]);

    assert!(decode_live_view_frame(&response).is_ok());
    let mut group = c.benchmark_group("nikon_live_view");
    group.throughput(Throughput::Bytes(JPEG_LEN as u64));
    group.bench_function("decode_header_384_46k", |b| {
        b.iter(|| black_box(decode_live_view_frame(black_box(&response))));
    });
    group.finish();
}

criterion_group!(benches, live_view_decode);
criterion_main!(benches);
