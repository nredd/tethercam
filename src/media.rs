//! Live-view frame handling: pacing, JPEG/raw pixel conversion and H.264 encode.
//!
//! The camera delivers JPEG or raw pixel frames at an irregular rate. The main RTSP stream needs
//! constant frame rate H.264. The pipeline between the two, all pure Rust and all driven without
//! hardware:
//!
//! ```text
//! FramePayload --> Pacer (fixed rate) --> frame_to_i420 --> I420Frame --> Encoder --> Annex B
//! ```
//!
//! - [`frame`]: [`JpegFrame`], [`I420Frame`], [`ColorRange`], and [`FramePayload`]
//! - [`convert`]: pure-Rust raw pixel (`YUYV`, `NV12`, `GREY`, `Y16`) and unified
//!   [`frame_to_i420`] converters to limited-range BT.601 [`I420Frame`]
//! - [`clock`]: the [`Clock`] trait, [`SystemClock`] and the deterministic [`ManualClock`]
//! - [`pacer`]: [`Pacer`], irregular frames in, fixed rate out
//! - [`jpeg`]: [`JpegDecoder`], baseline JPEG (4:2:0, 4:2:2, 4:4:4, grayscale) to I420
//! - [`encoder`]: the [`Encoder`] trait, [`EncoderConfig`] and H.264 level selection
//! - [`h264`]: [`SoftwareH264Encoder`], the pure-Rust backend
//! - [`vaapi`]: [`VaapiH264Encoder`], the thread-isolated Linux VA-API hardware backend
//! - [`select`]: [`EncoderPreference`], [`ConfiguredEncoder`], and [`configure_encoder`]
//! - [`annexb`]: a total Annex B NAL splitter and SPS header reader
//! - [`scale`]: pure-Rust [`I420Frame`] bilinear downscaler ([`scale_i420`]) and baseline 4:2:0
//!   JPEG re-encoder ([`encode_i420_jpeg`])
//! - [`audio`]: pure-Rust ITU-T G.711 μ-law (`PCMU`) codec ([`encode_ulaw_sample`],
//!   [`decode_ulaw_sample`], [`encode_ulaw_into`], [`decode_ulaw_into`]) and exact rational
//!   area-averaging [`PcmResampler`] to `8_000` Hz mono
//!
//! The choice of JPEG decoder and H.264 backend, with measurements, is recorded in
//! `docs/encoder-evaluation.md`. The opt-in Linux VA-API hardware encoder (`hw-vaapi`) sits behind
//! the same [`Encoder`] trait.
//!
//! References:
//! - ITU-T H.264, Annex B (byte stream format) and Annex A (levels)
//! - ITU-T T.81 / ISO 10918-1 (JPEG) and JFIF 1.02
//! - ITU-R BT.601-7, studio encoding parameters of digital television
//! - ITU-T Recommendation G.711 (11/1988), Table 2a / Table 2b (μ-law PCM)
//! - [Linux V4L2 YUV formats](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-yuv-packed.html)
//! - [RTP Profile for Audio and Video Conferences with Minimal Control, RFC 3551](https://www.rfc-editor.org/rfc/rfc3551)
//! - [RTP payload for H.264, RFC 6184](https://www.rfc-editor.org/rfc/rfc6184), for `profile-level-id`

pub mod annexb;
pub mod audio;
pub mod clock;
pub mod convert;
pub mod encoder;
pub mod frame;
pub mod h264;
pub mod jpeg;
pub mod pacer;
pub mod scale;
pub mod select;
pub mod vaapi;

pub use audio::{
    AudioError, PCMU_FRAME_SAMPLES, PCMU_SAMPLE_RATE, PcmResampler, decode_ulaw_into,
    decode_ulaw_sample, encode_ulaw_into, encode_ulaw_sample,
};
pub use clock::{Clock, ManualClock, SystemClock};
pub use convert::{
    frame_to_i420, grey8_to_i420, i420_to_nv12, nv12_to_i420, y16_to_i420, yuyv_to_i420,
};
pub(crate) use encoder::DEFAULT_KEYFRAME_INTERVAL_SECS;
pub use encoder::{EncodeError, EncodedFrame, Encoder, EncoderConfig, Profile};
pub use frame::{ColorRange, FrameError, FramePayload, I420Frame, JpegFrame};
pub(crate) use frame::{validate_grey8, validate_nv12, validate_y16, validate_yuyv};
pub use h264::SoftwareH264Encoder;
pub(crate) use jpeg::validate_structure as validate_jpeg_structure;
pub use jpeg::{JpegDecoder, JpegError};
pub use pacer::{Paced, Pacer, PacerError, PacerStats};
pub(crate) use scale::{FP_SHIFT, STILL_MAX_PIXELS, SampleCoord, full_luma, sample_coord};
pub use scale::{encode_i420_jpeg, scale_i420, scaled_dimensions};
pub(crate) use select::preflight_videotoolbox;
pub use select::{ConfiguredEncoder, EncoderPreference, configure_encoder};
pub use vaapi::VaapiH264Encoder;
