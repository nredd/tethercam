//! Benchmarks for the per-frame media path at the live-view size, 1024x680.
//!
//! Throughput is reported in elements per second, one element being one frame, so the
//! `thrpt` column reads as frames per second. The target is 15 fps. Setup failures exit with an
//! error instead of benchmarking nothing.

use std::cell::Cell;
use std::hint::black_box;

use criterion::{Criterion, Throughput};
use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use std::time::Duration;

use tethercam::media::{
    AudioError, ColorRange, Encoder, EncoderConfig, I420Frame, JpegDecoder, ManualClock,
    PCMU_FRAME_SAMPLES, Pacer, PcmResampler, Profile, SoftwareH264Encoder, decode_ulaw_into,
    encode_i420_jpeg, encode_ulaw_into, grey8_to_i420, i420_to_nv12, nv12_to_i420, scale_i420,
    y16_to_i420, yuyv_to_i420,
};
use thiserror::Error;

const WIDTH: u16 = 1024;
const HEIGHT: u16 = 680;

/// A deterministic textured, moving synthetic scene as RGB.
fn scene_rgb(t: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_u32 ^ u32::try_from(t).unwrap_or(0);
    let mut rgb = Vec::with_capacity(usize::from(WIDTH) * usize::from(HEIGHT) * 3);
    for y in 0..usize::from(HEIGHT) {
        for x in 0..usize::from(WIDTH) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = u8::try_from(state >> 29).unwrap_or(0);
            let r = u8::try_from(((x + 3 * t) / 3 + y / 5) % 200).unwrap_or(0) + noise;
            let g = u8::try_from((x / 4 + usize::midpoint(y, t)) % 180).unwrap_or(0) + noise;
            let b = u8::try_from((x + y + 5 * t) % 120).unwrap_or(0) + noise;
            rgb.extend_from_slice(&[r, g, b]);
        }
    }
    rgb
}

/// Why benchmark setup failed. Reported from `main` with a non-zero exit, never a silent skip.
#[derive(Debug, Error)]
enum BenchError {
    #[error("synthetic JPEG: {0}")]
    Jpeg(#[from] jpeg_encoder::EncodingError),
    #[error("decode: {0}")]
    Decode(#[from] tethercam::media::JpegError),
    #[error("frame: {0}")]
    Frame(#[from] tethercam::media::FrameError),
    #[error("encoder: {0}")]
    Encode(#[from] tethercam::media::EncodeError),
    #[error("pacer: {0}")]
    Pacer(#[from] tethercam::media::PacerError),
    #[error("audio: {0}")]
    Audio(#[from] AudioError),
    /// Criterion discards the result of a timed closure, so failures are counted inside it.
    #[error("'{0}' timed iterations failed: the numbers above measure an error path")]
    TimedFailures(u64),
}

/// Failed iterations seen inside timed closures.
type Failures = Cell<u64>;

/// Count one failed timed iteration unless `ok`.
fn check(failures: &Failures, ok: bool) {
    if !ok {
        failures.set(failures.get().saturating_add(1));
    }
}

fn jpeg(rgb: &[u8], sampling: SamplingFactor) -> Result<Vec<u8>, BenchError> {
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new(&mut out, 85);
    enc.set_sampling_factor(sampling);
    enc.encode(rgb, WIDTH, HEIGHT, ColorType::Rgb)?;
    Ok(out)
}

fn jpeg_decode(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("jpeg_decode_1024x680");
    group.throughput(Throughput::Elements(1));
    let rgb = scene_rgb(0);
    for (name, sampling) in [
        ("4:2:0", SamplingFactor::F_2_2),
        ("4:2:2", SamplingFactor::F_2_1),
    ] {
        let data = jpeg(&rgb, sampling)?;
        let mut decoder = JpegDecoder::new();
        let mut frame = I420Frame::new(u32::from(WIDTH), u32::from(HEIGHT))?;
        decoder.decode_into(&data, &mut frame)?;
        group.bench_function(name, |b| {
            b.iter(|| {
                check(
                    failures,
                    decoder.decode_into(black_box(&data), &mut frame).is_ok(),
                );
            });
        });
    }
    group.finish();

    let header_jpeg = jpeg(&rgb, SamplingFactor::F_2_2)?;
    let expected_dims = (u32::from(WIDTH), u32::from(HEIGHT));
    let _ = JpegDecoder::dimensions(&header_jpeg)?;
    let mut dims_group = c.benchmark_group("jpeg_dimensions_1024x680");
    dims_group.throughput(Throughput::Elements(1));
    dims_group.bench_function("4:2:0", |b| {
        b.iter(|| {
            check(
                failures,
                JpegDecoder::dimensions(black_box(&header_jpeg)).ok() == Some(expected_dims),
            );
        });
    });
    dims_group.finish();
    Ok(())
}

fn h264_encode(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("h264_encode_1024x680");
    group.throughput(Throughput::Elements(1));
    let mut decoder = JpegDecoder::new();
    let frames = (0..8)
        .map(|t| {
            let mut frame = I420Frame::new(2, 2)?;
            decoder.decode_into(&jpeg(&scene_rgb(t), SamplingFactor::F_2_2)?, &mut frame)?;
            Ok(frame)
        })
        .collect::<Result<Vec<_>, BenchError>>()?;
    for (name, profile) in [("baseline", Profile::Baseline), ("main", Profile::Main)] {
        let config = EncoderConfig {
            profile,
            ..EncoderConfig::live_view()
        };
        let mut encoder = SoftwareH264Encoder::configure(config)?;
        let mut out = Vec::new();
        // Warm up and validate outside the timed loop.
        for frame in &frames {
            encoder.encode(frame, &mut out)?;
        }
        let mut next = frames.iter().cycle();
        group.bench_function(name, |b| {
            b.iter(|| {
                let ok = next
                    .next()
                    .is_some_and(|frame| encoder.encode(black_box(frame), &mut out).is_ok());
                check(failures, ok);
            });
        });
    }
    group.finish();
    Ok(())
}

/// One 15 fps slot of pacing: fresh (frame in, frame out), duplicate (no frame in) and
/// replacement (two frames in, one out), with the clock stepping one slot per iteration.
fn pacing(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("pacer_15fps");
    group.throughput(Throughput::Elements(1));
    let period = Duration::from_nanos(1_000_000_000 / 15 + 1);
    for (name, pushes) in [("duplicate", 0_u32), ("fresh", 1), ("replacement", 2)] {
        let clock = ManualClock::new();
        let mut pacer = Pacer::new(15, clock.clone())?;
        pacer.push(0_u32);
        group.bench_function(name, |b| {
            b.iter(|| {
                clock.advance(period);
                for i in 0..pushes {
                    black_box(pacer.push(i));
                }
                check(
                    failures,
                    black_box(pacer.poll().map(|paced| paced.slot)).is_some(),
                );
            });
        });
    }
    group.finish();
    Ok(())
}

fn synthetic_i420(width: u32, height: u32) -> Result<I420Frame, BenchError> {
    let mut frame = I420Frame::new(width, height)?;
    let (y, u, v) = frame.planes_mut();
    for (i, px) in y.iter_mut().enumerate() {
        *px = u8::try_from(16 + (i % 220)).unwrap_or(16);
    }
    u.fill(112);
    v.fill(144);
    Ok(frame)
}

/// Bilinear downscale of a 24 MP (`6000x4000`) full-resolution I420 still to `1616x1080`, plus
/// the aligned pass-through copy (`1024x680`) and substream (`1024x680` -> `640x424`) paths.
fn scale_still_24mp(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("scale_i420_6000x4000_to_1616x1080");
    group.throughput(Throughput::Elements(1));
    let src = synthetic_i420(6000, 4000)?;
    let mut dst = I420Frame::new(1616, 1080)?;
    scale_i420(&src, &mut dst, 1920, 1080)?;
    group.bench_function("bilinear", |b| {
        b.iter(|| {
            check(
                failures,
                scale_i420(black_box(&src), &mut dst, 1920, 1080).is_ok(),
            );
        });
    });
    let pass_src = synthetic_i420(1024, 680)?;
    let mut pass_dst = I420Frame::new(1024, 680)?;
    scale_i420(&pass_src, &mut pass_dst, 1920, 1080)?;
    group.bench_function("passthrough_1024x680", |b| {
        b.iter(|| {
            check(
                failures,
                scale_i420(black_box(&pass_src), &mut pass_dst, 1920, 1080).is_ok(),
            );
        });
    });
    let mut sub_dst = I420Frame::new(640, 424)?;
    scale_i420(&pass_src, &mut sub_dst, 640, 480)?;
    group.bench_function("substream_1024x680_to_640x424", |b| {
        b.iter(|| {
            check(
                failures,
                scale_i420(black_box(&pass_src), &mut sub_dst, 640, 480).is_ok(),
            );
        });
    });
    group.finish();
    Ok(())
}

/// RFC 2435 baseline `4:2:0` JPEG re-encode of a downscaled `1616x1080` I420 still.
fn encode_still_jpeg(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("encode_i420_jpeg_1616x1080");
    group.throughput(Throughput::Elements(1));
    let frame = synthetic_i420(1616, 1080)?;
    let mut out = Vec::new();
    encode_i420_jpeg(&frame, 85, &mut out)?;
    group.bench_function("q85", |b| {
        b.iter(|| {
            check(
                failures,
                encode_i420_jpeg(black_box(&frame), 85, &mut out).is_ok(),
            );
            black_box(out.len());
        });
    });
    group.finish();
    Ok(())
}

/// Pure-Rust raw V4L2/UVC pixel-to-I420 converters (`YUYV` 720p, `NV12` 720p, `GREY`/`Y16` 340x340 IR).
fn raw_pixel_to_i420(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("raw_pixel_to_i420");
    group.throughput(Throughput::Elements(1));

    let yuyv_bytes: Vec<u8> = (0..1280 * 720 * 2)
        .map(|i| u8::try_from(16 + (i % 220)).unwrap_or(16))
        .collect();
    let mut yuyv_dst = I420Frame::new(1280, 720)?;
    for (name, range) in [
        ("yuyv_1280x720", ColorRange::Limited),
        ("yuyv_1280x720_full", ColorRange::Full),
    ] {
        yuyv_to_i420(&yuyv_bytes, 1280, 720, range, &mut yuyv_dst)?;
        group.bench_function(name, |b| {
            b.iter(|| {
                check(
                    failures,
                    yuyv_to_i420(black_box(&yuyv_bytes), 1280, 720, range, &mut yuyv_dst).is_ok(),
                );
            });
        });
    }

    let nv12_bytes: Vec<u8> = (0..1280 * 720 * 3 / 2)
        .map(|i| u8::try_from(16 + (i % 220)).unwrap_or(16))
        .collect();
    let mut nv12_dst = I420Frame::new(1280, 720)?;
    for (name, range) in [
        ("nv12_1280x720", ColorRange::Limited),
        ("nv12_1280x720_full", ColorRange::Full),
    ] {
        nv12_to_i420(&nv12_bytes, 1280, 720, range, &mut nv12_dst)?;
        group.bench_function(name, |b| {
            b.iter(|| {
                check(
                    failures,
                    nv12_to_i420(black_box(&nv12_bytes), 1280, 720, range, &mut nv12_dst).is_ok(),
                );
            });
        });
    }

    let grey_bytes: Vec<u8> = (0..340 * 340)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let mut grey_dst = I420Frame::new(340, 340)?;
    grey8_to_i420(&grey_bytes, 340, 340, ColorRange::Full, &mut grey_dst)?;
    group.bench_function("grey8_340x340", |b| {
        b.iter(|| {
            check(
                failures,
                grey8_to_i420(
                    black_box(&grey_bytes),
                    340,
                    340,
                    ColorRange::Full,
                    &mut grey_dst,
                )
                .is_ok(),
            );
        });
    });
    grey8_to_i420(&grey_bytes, 340, 340, ColorRange::Limited, &mut grey_dst)?;
    group.bench_function("grey8_340x340_limited", |b| {
        b.iter(|| {
            check(
                failures,
                grey8_to_i420(
                    black_box(&grey_bytes),
                    340,
                    340,
                    ColorRange::Limited,
                    &mut grey_dst,
                )
                .is_ok(),
            );
        });
    });

    let y16_bytes: Vec<u8> = (0..340 * 340 * 2)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let mut y16_dst = I420Frame::new(340, 340)?;
    y16_to_i420(&y16_bytes, 340, 340, ColorRange::Full, &mut y16_dst)?;
    group.bench_function("y16_340x340", |b| {
        b.iter(|| {
            check(
                failures,
                y16_to_i420(
                    black_box(&y16_bytes),
                    340,
                    340,
                    ColorRange::Full,
                    &mut y16_dst,
                )
                .is_ok(),
            );
        });
    });

    group.finish();
    Ok(())
}

/// Semi-planar `I420` -> `NV12` packing benchmarks at 720p and 1080p.
fn pack_i420_to_nv12(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("raw_pixel_to_i420");
    group.throughput(Throughput::Elements(1));

    let i420_src = synthetic_i420(1280, 720)?;
    let mut nv12_out = Vec::new();
    i420_to_nv12(&i420_src, &mut nv12_out);
    group.bench_function("i420_to_nv12_1280x720", |b| {
        b.iter(|| {
            i420_to_nv12(black_box(&i420_src), &mut nv12_out);
            check(failures, black_box(nv12_out.len()) == 1280 * 720 * 3 / 2);
        });
    });

    let i420_1080 = synthetic_i420(1920, 1080)?;
    let mut nv12_1080 = Vec::new();
    i420_to_nv12(&i420_1080, &mut nv12_1080);
    group.bench_function("i420_to_nv12_1920x1080", |b| {
        b.iter(|| {
            i420_to_nv12(black_box(&i420_1080), &mut nv12_1080);
            check(failures, black_box(nv12_1080.len()) == 1920 * 1080 * 3 / 2);
        });
    });

    group.finish();
    Ok(())
}

/// Pure-Rust 48 kHz stereo -> 8 kHz mono 20 ms resampling and G.711 μ-law (`PCMU`) encoding.
fn audio_pcmu(c: &mut Criterion, failures: &Failures) -> Result<(), BenchError> {
    let mut group = c.benchmark_group("audio_pcmu");
    group.throughput(Throughput::Elements(1));

    // 20 ms at 48 kHz stereo = 960 stereo frames = 1,920 interleaved i16 samples.
    let stereo_48k: Vec<i16> = (0..960 * 2_usize)
        .map(|i| {
            let phase = i32::try_from(i % 96).unwrap_or(0) - 48;
            i16::try_from(phase * 300).unwrap_or(0)
        })
        .collect();
    let mut resampler = PcmResampler::new(48_000, 2)?;
    let mut mono_8k = Vec::with_capacity(PCMU_FRAME_SAMPLES);
    resampler.resample_into(&stereo_48k, &mut mono_8k)?;
    group.bench_function("resample_48k_stereo_to_8k_mono_20ms", |b| {
        b.iter(|| {
            let ok = resampler
                .resample_into(black_box(&stereo_48k), &mut mono_8k)
                .is_ok()
                && mono_8k.len() == PCMU_FRAME_SAMPLES;
            check(failures, ok);
        });
    });

    // 20 ms at 44.1 kHz stereo = 882 stereo frames = 1,764 interleaved i16 samples (den = 80).
    let stereo_44_1k: Vec<i16> = (0..882 * 2_usize)
        .map(|i| {
            let phase = i32::try_from(i % 88).unwrap_or(0) - 44;
            i16::try_from(phase * 300).unwrap_or(0)
        })
        .collect();
    let mut fractional = PcmResampler::new(44_100, 2)?;
    let mut pcm_out = Vec::with_capacity(PCMU_FRAME_SAMPLES);
    fractional.resample_into(&stereo_44_1k, &mut pcm_out)?;
    group.bench_function("resample_44_1k_stereo_to_8k_mono_20ms", |b| {
        b.iter(|| {
            let ok = fractional
                .resample_into(black_box(&stereo_44_1k), &mut pcm_out)
                .is_ok()
                && pcm_out.len() == PCMU_FRAME_SAMPLES;
            check(failures, ok);
        });
    });

    let mut pcmu = Vec::with_capacity(PCMU_FRAME_SAMPLES);
    encode_ulaw_into(&mono_8k, &mut pcmu);
    group.bench_function("encode_pcmu_160_samples", |b| {
        b.iter(|| {
            encode_ulaw_into(black_box(&mono_8k), &mut pcmu);
            check(failures, black_box(pcmu.len()) == PCMU_FRAME_SAMPLES);
        });
    });

    let mut decoded = Vec::with_capacity(PCMU_FRAME_SAMPLES);
    decode_ulaw_into(&pcmu, &mut decoded);
    group.bench_function("decode_ulaw_20ms", |b| {
        b.iter(|| {
            decode_ulaw_into(black_box(&pcmu), &mut decoded);
            check(failures, black_box(decoded.len()) == PCMU_FRAME_SAMPLES);
        });
    });

    group.finish();
    Ok(())
}

fn main() -> Result<(), BenchError> {
    let mut criterion = Criterion::default().configure_from_args();
    let failures = Failures::new(0);
    pacing(&mut criterion, &failures)?;
    jpeg_decode(&mut criterion, &failures)?;
    h264_encode(&mut criterion, &failures)?;
    scale_still_24mp(&mut criterion, &failures)?;
    encode_still_jpeg(&mut criterion, &failures)?;
    raw_pixel_to_i420(&mut criterion, &failures)?;
    pack_i420_to_nv12(&mut criterion, &failures)?;
    audio_pcmu(&mut criterion, &failures)?;
    criterion.final_summary();
    match failures.get() {
        0 => Ok(()),
        n => Err(BenchError::TimedFailures(n)),
    }
}
