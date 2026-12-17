//! Benchmark the Canon live-view segmented response decoder and JPEG copy.
//!
//! The synthetic marker-delimited preview is 46 KiB, comparable to the Sony live-view
//! benchmark; it is not an encoded image. Metadata segments precede the padded preview.
//!
//! References:
//! - `docs/architecture.md`, "Canon EOS driver contract"

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tethercam::canon::decode_live_view_frame;

const JPEG_LEN: usize = 46 * 1024;

fn live_view_decode(c: &mut Criterion) {
    let mut response = Vec::new();
    response.extend_from_slice(&264u32.to_le_bytes());
    response.extend_from_slice(&17u32.to_le_bytes());
    response.extend_from_slice(&[0x55; 256]);
    response.extend_from_slice(&40u32.to_le_bytes());
    response.extend_from_slice(&9u32.to_le_bytes());
    response.extend_from_slice(&[0x33; 32]);
    response.extend_from_slice(&(46u32 * 1024 + 12).to_le_bytes());
    response.extend_from_slice(&1u32.to_le_bytes());
    response.extend_from_slice(&[0xFF, 0xD8]);
    response.resize(response.len() + JPEG_LEN - 4, 0xA5);
    response.extend_from_slice(&[0xFF, 0xD9, 0, 0, 0, 0]);

    assert!(decode_live_view_frame(&response).is_ok());
    let mut group = c.benchmark_group("canon_live_view");
    group.throughput(Throughput::Bytes(JPEG_LEN as u64));
    group.bench_function("decode_segmented_46k", |b| {
        b.iter(|| black_box(decode_live_view_frame(black_box(&response))));
    });
    group.finish();
}

criterion_group!(benches, live_view_decode);
criterion_main!(benches);
