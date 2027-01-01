//! Pure-Rust software H.264 backend, built on `rusty_h264-encoder`.
//!
//! Chosen over the alternatives in `docs/encoder-evaluation.md`. Settings that matter here:
//!
//! - One access unit per frame, no lookahead, no B-frames, one reference frame: lowest latency
//!   and memory, and the output is decodable by every Baseline / Main decoder
//! - Scene-cut detection off: the keyframe interval is exactly what the caller configured
//! - Average-bit-rate control targeting [`EncoderConfig::bitrate_bps`]
//! - The encoder writes into a buffer owned by this struct, so this crate adds no per-frame allocation
//!
//! References:
//! - [`rusty_h264-encoder`](https://docs.rs/rusty_h264-encoder)
//! - ITU-T H.264

use rusty_h264_common::{Profile as RustyProfile, YuvPlanes};
use rusty_h264_encoder::{Encoder as RustyEncoder, EncoderConfig as RustyConfig, Pps, Sps};

use super::annexb::{NAL_PPS, NAL_SPS, contains_idr, nal_unit_type, nal_units};
use super::encoder::{EncodeError, EncodedFrame, Encoder, EncoderConfig, Profile};
use super::frame::I420Frame;

/// Slack on top of twice the macroblock-aligned raw 4:2:0 frame size
/// (`coded_w * coded_h * 3 + OUTPUT_SLACK`): an IDR at very low QP on high-entropy input can
/// exceed `1.5x` raw frame bytes before parameter sets and slice headers.
const OUTPUT_SLACK: usize = 65_536;

/// Output buffer size matching macroblock-aligned `2x` raw 4:2:0 bytes plus [`OUTPUT_SLACK`].
fn output_scratch_len(width: usize, height: usize) -> usize {
    let coded_w = width.div_ceil(16).saturating_mul(16);
    let coded_h = height.div_ceil(16).saturating_mul(16);
    coded_w
        .saturating_mul(coded_h)
        .saturating_mul(3)
        .saturating_add(OUTPUT_SLACK)
}

/// The pure-Rust software encoder. See the [module docs](self).
pub struct SoftwareH264Encoder {
    config: EncoderConfig,
    inner: RustyEncoder,
    sps: Vec<u8>,
    pps: Vec<u8>,
    scratch: Vec<u8>,
}

impl std::fmt::Debug for SoftwareH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoftwareH264Encoder")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Encoder for SoftwareH264Encoder {
    fn configure(config: EncoderConfig) -> Result<Self, EncodeError> {
        let level = config.level_idc()?;
        let (width, height) = (to_usize(config.width), to_usize(config.height));

        let mut cfg = RustyConfig::baseline(width, height);
        if config.profile == Profile::Main {
            cfg.profile = RustyProfile::Main;
            cfg.cabac = true;
        }
        cfg.level_idc = level;
        cfg.gop_size = config.keyframe_interval;
        cfg.bitrate = config.bitrate_bps;
        // Precision loss is irrelevant: `fps` is at most 120.
        cfg.framerate = f32::from(u16::try_from(config.fps).unwrap_or(u16::MAX));

        map_backend(RustyEncoder::new(cfg)).and_then(|inner| {
            let sps_annex_b = Sps::from_config(inner.config()).to_nal().to_annex_b();
            parameter_set(&sps_annex_b, NAL_SPS).and_then(|sps| {
                let pps_annex_b = Pps::from_config(inner.config()).to_nal().to_annex_b();
                parameter_set(&pps_annex_b, NAL_PPS).map(|pps| Self {
                    config,
                    inner,
                    sps,
                    pps,
                    scratch: vec![0; output_scratch_len(width, height)],
                })
            })
        })
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn sps(&self) -> &[u8] {
        &self.sps
    }

    fn pps(&self) -> &[u8] {
        &self.pps
    }

    fn force_keyframe(&mut self) {
        self.inner.request_keyframe();
    }

    fn encode(
        &mut self, frame: &I420Frame, out: &mut Vec<u8>,
    ) -> Result<EncodedFrame, EncodeError> {
        out.clear();
        if (frame.width(), frame.height()) != (self.config.width, self.config.height) {
            return Err(EncodeError::FrameMismatch {
                width: self.config.width,
                height: self.config.height,
                actual_width: frame.width(),
                actual_height: frame.height(),
            });
        }
        required(
            YuvPlanes::new(
                to_usize(frame.width()),
                to_usize(frame.height()),
                frame.y(),
                frame.u(),
                frame.v(),
                to_usize(frame.stride_y()),
                to_usize(frame.stride_c()),
            ),
            "frame planes rejected by backend",
        )
        .and_then(|planes| map_backend(self.inner.encode_into(&planes, &mut self.scratch)))
        .and_then(|len| {
            required(
                self.scratch.get(..len).filter(|au| !au.is_empty()),
                "backend produced no access unit",
            )
        })
        .map(|access_unit| {
            out.extend_from_slice(access_unit);
            EncodedFrame {
                keyframe: contains_idr(out),
            }
        })
    }
}

// Every supported Rust target has a usize at least 32 bits wide.
fn to_usize(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn map_backend<T>(result: Result<T, rusty_h264_encoder::EncodeError>) -> Result<T, EncodeError> {
    result.map_err(|error| EncodeError::Backend(error.to_string()))
}

fn required<T>(value: Option<T>, message: &str) -> Result<T, EncodeError> {
    value.ok_or_else(|| EncodeError::Backend(message.into()))
}

/// The single NAL unit of type `expected` in an Annex B serialization of one parameter set.
fn parameter_set(annex_b: &[u8], expected: u8) -> Result<Vec<u8>, EncodeError> {
    nal_units(annex_b)
        .find(|nal| nal_unit_type(nal) == Some(expected))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| EncodeError::Backend(format!("backend emitted no NAL of type '{expected}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_and_debug_are_exposed() {
        let config = EncoderConfig {
            width: 16,
            height: 16,
            fps: 15,
            bitrate_bps: 100_000,
            keyframe_interval: 2,
            profile: Profile::Baseline,
        };
        let encoder = SoftwareH264Encoder::configure(config).unwrap();
        assert_eq!(encoder.config(), &config);
        assert!(format!("{encoder:?}").contains("SoftwareH264Encoder"));
    }

    #[test]
    fn output_scratch_len_sizes_macroblock_aligned_buffer_and_encodes_noise() {
        assert_eq!(output_scratch_len(1024, 680), 2_179_072);
        assert_eq!(output_scratch_len(usize::MAX, 16), usize::MAX);

        let config = EncoderConfig {
            width: 1024,
            height: 680,
            fps: 1,
            bitrate_bps: 20_000_000,
            keyframe_interval: 1,
            profile: Profile::Baseline,
        };
        let mut encoder = SoftwareH264Encoder::configure(config).unwrap();
        assert_eq!(encoder.scratch.len(), 2_179_072);

        let mut frame = I420Frame::new(1024, 680).unwrap();
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let (y, u, v) = frame.planes_mut();
        for plane in [y, u, v] {
            for px in plane {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *px = state.to_be_bytes()[0];
            }
        }

        let mut out = Vec::new();
        let frame_info = encoder.encode(&frame, &mut out).unwrap();
        assert!(frame_info.keyframe);
        assert_ne!(out, [] as [u8; 0]);
    }

    #[test]
    fn missing_parameter_set_is_an_error() {
        assert_eq!(
            parameter_set(&[0, 0, 1, 0x68], NAL_SPS),
            Err(EncodeError::Backend(
                "backend emitted no NAL of type '7'".into()
            ))
        );
        assert_eq!(
            required::<&[u8]>(None, "missing"),
            Err(EncodeError::Backend("missing".into()))
        );
        assert_eq!(
            required::<YuvPlanes<'_>>(None, "missing").err(),
            Some(EncodeError::Backend("missing".into()))
        );
        let err = rusty_h264_encoder::EncodeError::FrameMismatch;
        assert_eq!(
            map_backend::<usize>(Err(err.clone())),
            Err(EncodeError::Backend(err.to_string()))
        );
        assert_eq!(
            map_backend::<RustyEncoder>(Err(err.clone())).err(),
            Some(EncodeError::Backend(err.to_string()))
        );
    }
}
