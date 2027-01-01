//! Pure-Rust CPU ONNX object detector backed by `rten`.
//!
//! This module sits behind the off-by-default `detect-onnx` cargo feature so default builds stay
//! lean. It loads explicitly installed local `.onnx` files with bounded, no-follow reads and
//! constant-time `SHA-256` integrity verification before handing model bytes to `rten::Model::load`.
//!
//! Supported model heads:
//! - [`ModelFormat::NanoDetPlus320`] and [`ModelFormat::NanoDetPlus416`]: `[1, N, 112]` outputs
//!   with 80 sigmoid `COCO-80` class scores followed by 4x8 Distribution Focal Loss (`reg_max = 7`)
//!   bounding-box bins across strides `[8, 16, 32, 64]`.
//! - [`ModelFormat::YoloxNano416`]: `[1, 3549, 85]` outputs across strides `[8, 16, 32]`,
//!   supporting both raw grid offsets (`(tx + gx) * stride`, `exp(tw) * stride`, default) and
//!   already-decoded model-pixel center-size boxes (`yolox_outputs_decoded = true`, as emitted by
//!   `YOLOX`'s `export_onnx.py --decode_in_inference`).
//!
//! Threading: `rten` executes operators on a Rayon thread pool. [`OnnxDetector`] constructs its
//! own bounded [`rten::ThreadPool`] (1 thread by default via [`DEFAULT_NUM_THREADS`]) and attaches
//! it via [`rten::RunOptions`] so inference does not starve H.264 encoding on small boards.
//!
//! References:
//! - [ONNX specification](https://onnx.ai/onnx/)
//! - [`rten` pure-Rust ONNX runtime](https://docs.rs/rten/)
//! - [`NanoDet-Plus`](https://github.com/RangiLyu/nanodet), `NanoDetPlusHead` (`reg_max = 7`)
//! - [`YOLOX`](https://github.com/Megvii-BaseDetection/YOLOX), `YOLOXHead` grid decode

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use constant_time_eq::constant_time_eq;
use rten::{Model, NodeId, RunOptions, ThreadPool, ValueView};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::DetectError;
use super::Detector;
use super::preprocess::{LetterboxSpec, LetterboxTransform, Preprocessor, nms};
use super::types::{Detection, ObjectClass, RgbFrame};
use crate::bounded_file::{FileReadError, read_regular_file};

pub use super::DEFAULT_MAX_MODEL_BYTES;

/// Default inference thread count for `rten`'s per-detector thread pool.
pub const DEFAULT_NUM_THREADS: usize = 1;

/// Maximum inference thread count permitted for `rten`'s per-detector thread pool.
pub const MAX_NUM_THREADS: usize = super::MAX_ONNX_THREADS;

/// Default minimum detection confidence score applied before NMS.
pub const DEFAULT_SCORE_THRESHOLD: f32 = 0.30;

/// Default class-wise NMS `IoU` suppression threshold.
pub const DEFAULT_NMS_IOU_THRESHOLD: f32 = 0.45;

/// Default maximum detections returned per frame after NMS.
pub const DEFAULT_MAX_DETECTIONS: usize = 32;

const COCO_CLASSES: usize = 80;
const NANODET_REG_BINS: usize = 8;
const NANODET_CHANNELS: usize = COCO_CLASSES + 4 * NANODET_REG_BINS;
const YOLOX_CHANNELS: usize = 5 + COCO_CLASSES;
const NANODET_STRIDES: [u32; 4] = [8, 16, 32, 64];
const YOLOX_STRIDES: [u32; 3] = [8, 16, 32];

/// Errors returned while configuring, loading, or decoding an [`OnnxDetector`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OnnxError {
    /// A `SHA-256` hex digest string had the wrong length or non-hex bytes.
    #[error("invalid SHA-256 hex digest: expected 64 ASCII hexadecimal characters")]
    InvalidSha256Hex,
    /// Configuration fields failed validation.
    #[error("invalid ONNX detector configuration: {0}")]
    InvalidConfig(&'static str),
    /// Reading the model file failed.
    #[error("failed to read ONNX model file: {0}")]
    Io(#[from] io::Error),
    /// The model path resolved to a symlink, directory, FIFO, or other non-regular file.
    #[error("ONNX model path must be a regular non-symlink file")]
    NonRegularFile,
    /// The model file or byte slice exceeded `max_model_bytes`.
    #[error("ONNX model exceeds the configured limit of '{max_bytes}' bytes")]
    ModelTooLarge {
        /// Configured upper bound in bytes.
        max_bytes: usize,
    },
    /// The `SHA-256` digest of the model bytes did not match `model_sha256`.
    #[error("ONNX model SHA-256 checksum mismatch")]
    ChecksumMismatch,
    /// `rten` rejected the ONNX model bytes.
    #[error("failed to load ONNX model: {0}")]
    ModelLoad(String),
    /// The model did not declare exactly one input and one output node.
    #[error(
        "ONNX model must declare 1 input and 1 output, got {inputs} inputs and {outputs} outputs"
    )]
    InvalidModelIo {
        /// Declared input node count.
        inputs: usize,
        /// Declared output node count.
        outputs: usize,
    },
    /// Output tensor shape did not match the selected [`ModelFormat`].
    #[error("ONNX output tensor shape {actual:?} does not match expected {expected:?}")]
    OutputShapeMismatch {
        /// Expected `[1, cells, channels]` shape.
        expected: [usize; 3],
        /// Actual shape returned by the model.
        actual: [usize; 3],
    },
    /// Flat output tensor slice length did not match the product of its shape dimensions.
    #[error("ONNX output buffer length '{actual}' does not match expected '{expected}' floats")]
    OutputLengthMismatch {
        /// Expected element count.
        expected: usize,
        /// Actual element count.
        actual: usize,
    },
}

/// Supported ONNX object-detection model architectures and input resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ModelFormat {
    /// `NanoDet-Plus` 320x320 (`CHW` BGR `ImageNet` normalization, strides `[8, 16, 32, 64]`,
    /// output `[1, 2125, 112]`).
    NanoDetPlus320,
    /// `NanoDet-Plus` 416x416 (`CHW` BGR `ImageNet` normalization, strides `[8, 16, 32, 64]`,
    /// output `[1, 3598, 112]`).
    NanoDetPlus416,
    /// `YOLOX-Nano` 416x416 (`CHW` unnormalized BGR `0..=255` with pad `114.0`, strides
    /// `[8, 16, 32]`, output `[1, 3549, 85]`).
    YoloxNano416,
}

impl ModelFormat {
    /// Target input `(width, height)` in pixels.
    #[must_use]
    pub const fn input_size(self) -> (u32, u32) {
        match self {
            Self::NanoDetPlus320 => (320, 320),
            Self::NanoDetPlus416 | Self::YoloxNano416 => (416, 416),
        }
    }

    /// Validated [`LetterboxSpec`] matching this model's expected input tensor.
    #[must_use]
    pub const fn letterbox_spec(self) -> LetterboxSpec {
        match self {
            Self::NanoDetPlus320 => LetterboxSpec::preset_nanodet_plus(320),
            Self::NanoDetPlus416 => LetterboxSpec::preset_nanodet_plus(416),
            Self::YoloxNano416 => LetterboxSpec::preset_yolox(416),
        }
    }

    /// Feature-pyramid strides used by this model's detection head.
    #[must_use]
    pub const fn strides(self) -> &'static [u32] {
        match self {
            Self::NanoDetPlus320 | Self::NanoDetPlus416 => &NANODET_STRIDES,
            Self::YoloxNano416 => &YOLOX_STRIDES,
        }
    }

    /// Expected `[batch, anchors, channels]` rank-3 float32 output tensor shape.
    #[must_use]
    pub const fn expected_output_shape(self) -> [usize; 3] {
        match self {
            Self::NanoDetPlus320 => [1, 2125, NANODET_CHANNELS],
            Self::NanoDetPlus416 => [1, 3598, NANODET_CHANNELS],
            Self::YoloxNano416 => [1, 3549, YOLOX_CHANNELS],
        }
    }
}

/// Parse a 64-character ASCII hexadecimal `SHA-256` digest into raw bytes.
///
/// Accepts both lowercase and uppercase hexadecimal digits and rejects any other length or byte.
///
/// # Errors
/// [`OnnxError::InvalidSha256Hex`] when `hex` is not exactly 64 ASCII hex digits.
pub fn parse_sha256_hex(hex: &str) -> Result<[u8; 32], OnnxError> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(OnnxError::InvalidSha256Hex);
    }
    let mut out = [0_u8; 32];
    for (slot, &[hi_b, lo_b]) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = hex_nibble(hi_b).ok_or(OnnxError::InvalidSha256Hex)?;
        let lo = hex_nibble(lo_b).ok_or(OnnxError::InvalidSha256Hex)?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Configuration for [`OnnxDetector`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct OnnxConfig {
    /// Local path to an explicitly installed `.onnx` model file.
    pub model_path: PathBuf,
    /// Expected `SHA-256` digest verified in constant time before parsing the model bytes.
    pub model_sha256: [u8; 32],
    /// Model architecture and input/output head format.
    pub format: ModelFormat,
    /// Minimum per-detection confidence score in `0.0..=1.0`.
    pub score_threshold: f32,
    /// Class-wise NMS `IoU` threshold in `0.0..=1.0`.
    pub nms_iou_threshold: f32,
    /// Maximum detections kept per frame after NMS (must be `>= 1`).
    pub max_detections: usize,
    /// Upper bound on model file size in bytes (default [`DEFAULT_MAX_MODEL_BYTES`]).
    pub max_model_bytes: usize,
    /// Number of threads in the detector's `rten` thread pool (default [`DEFAULT_NUM_THREADS`],
    /// `1..=MAX_NUM_THREADS`).
    pub num_threads: usize,
    /// For [`ModelFormat::YoloxNano416`], whether the first 4 output channels are already decoded
    /// model-pixel `(cx, cy, w, h)` boxes (`export_onnx.py --decode_in_inference`). Defaults to
    /// `false` (standard raw grid offsets).
    pub yolox_outputs_decoded: bool,
}

impl OnnxConfig {
    /// Construct an [`OnnxConfig`] with safe defaults for thresholds, caps, and thread count.
    #[must_use]
    pub fn new(model_path: PathBuf, model_sha256: [u8; 32], format: ModelFormat) -> Self {
        Self {
            model_path,
            model_sha256,
            format,
            score_threshold: DEFAULT_SCORE_THRESHOLD,
            nms_iou_threshold: DEFAULT_NMS_IOU_THRESHOLD,
            max_detections: DEFAULT_MAX_DETECTIONS,
            max_model_bytes: DEFAULT_MAX_MODEL_BYTES,
            num_threads: DEFAULT_NUM_THREADS,
            yolox_outputs_decoded: false,
        }
    }

    /// Validate all thresholds, limits, and thread bounds.
    ///
    /// # Errors
    /// [`OnnxError::InvalidConfig`] when any threshold is non-finite or outside `0.0..=1.0`, when
    /// `max_detections` or `max_model_bytes` is zero, or when `num_threads` is outside
    /// `1..=MAX_NUM_THREADS`.
    pub fn validate(&self) -> Result<(), OnnxError> {
        if !(0.0..=1.0).contains(&self.score_threshold) {
            return Err(OnnxError::InvalidConfig(
                "score_threshold must be finite and in 0.0..=1.0",
            ));
        }
        if !(0.0..=1.0).contains(&self.nms_iou_threshold) {
            return Err(OnnxError::InvalidConfig(
                "nms_iou_threshold must be finite and in 0.0..=1.0",
            ));
        }
        if self.max_detections == 0 {
            return Err(OnnxError::InvalidConfig("max_detections must be >= 1"));
        }
        if self.max_model_bytes == 0 {
            return Err(OnnxError::InvalidConfig("max_model_bytes must be >= 1"));
        }
        if !(1..=MAX_NUM_THREADS).contains(&self.num_threads) {
            return Err(OnnxError::InvalidConfig("num_threads must be in 1..=64"));
        }
        Ok(())
    }

    /// Build [`DecodeOptions`] from this configuration.
    #[must_use]
    pub const fn decode_options(&self) -> DecodeOptions {
        DecodeOptions {
            score_threshold: self.score_threshold,
            nms_iou_threshold: self.nms_iou_threshold,
            max_detections: self.max_detections,
            yolox_outputs_decoded: self.yolox_outputs_decoded,
        }
    }
}

/// Threshold, NMS, and coordinate-mode options shared by the ONNX output decoders.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct DecodeOptions {
    /// Minimum detection confidence score in `0.0..=1.0`.
    pub score_threshold: f32,
    /// Class-wise NMS `IoU` threshold in `0.0..=1.0`.
    pub nms_iou_threshold: f32,
    /// Maximum detections kept per frame after NMS.
    pub max_detections: usize,
    /// For [`ModelFormat::YoloxNano416`], whether box coordinates are already decoded model-pixel
    /// `(cx, cy, w, h)` values rather than raw grid offsets.
    pub yolox_outputs_decoded: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            score_threshold: DEFAULT_SCORE_THRESHOLD,
            nms_iou_threshold: DEFAULT_NMS_IOU_THRESHOLD,
            max_detections: DEFAULT_MAX_DETECTIONS,
            yolox_outputs_decoded: false,
        }
    }
}

/// Pure-Rust CPU ONNX object detector implementing [`Detector`].
pub struct OnnxDetector {
    model: Model,
    input_id: NodeId,
    output_id: NodeId,
    thread_pool: Arc<ThreadPool>,
    preprocessor: Preprocessor,
    tensor_buf: Vec<f32>,
    spec: LetterboxSpec,
    config: OnnxConfig,
}

impl fmt::Debug for OnnxDetector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnnxDetector")
            .field("format", &self.config.format)
            .field("score_threshold", &self.config.score_threshold)
            .field("nms_iou_threshold", &self.config.nms_iou_threshold)
            .field("max_detections", &self.config.max_detections)
            .field("num_threads", &self.config.num_threads)
            .field("yolox_outputs_decoded", &self.config.yolox_outputs_decoded)
            .finish_non_exhaustive()
    }
}

impl OnnxDetector {
    /// Load and verify an ONNX model from disk according to `config`.
    ///
    /// Rejects symlinks, directories, FIFOs, and files exceeding `config.max_model_bytes`, and
    /// checks the `SHA-256` digest in constant time before parsing the bytes with `rten`.
    ///
    /// # Errors
    /// Returns [`OnnxError`] if configuration validation, bounded file I/O, checksum verification,
    /// or `rten` model loading fails.
    pub fn load(config: OnnxConfig) -> Result<Self, OnnxError> {
        config.validate()?;
        let bytes = read_model_file(&config.model_path, config.max_model_bytes)?;
        Self::from_verified_bytes(bytes, config)
    }

    /// Verify and load an ONNX model from an in-memory byte buffer.
    ///
    /// Enforces `bytes.len() <= config.max_model_bytes` and verifies `config.model_sha256` in
    /// constant time before parsing with `rten`.
    ///
    /// # Errors
    /// Returns [`OnnxError`] on invalid config, oversized input, checksum mismatch, or invalid
    /// ONNX graph.
    pub fn from_bytes(bytes: Vec<u8>, config: OnnxConfig) -> Result<Self, OnnxError> {
        config.validate()?;
        if bytes.len() > config.max_model_bytes {
            return Err(OnnxError::ModelTooLarge {
                max_bytes: config.max_model_bytes,
            });
        }
        Self::from_verified_bytes(bytes, config)
    }

    fn from_verified_bytes(bytes: Vec<u8>, config: OnnxConfig) -> Result<Self, OnnxError> {
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        if !constant_time_eq(&digest, &config.model_sha256) {
            return Err(OnnxError::ChecksumMismatch);
        }
        let model = Model::load(bytes).map_err(|e| OnnxError::ModelLoad(e.to_string()))?;
        let inputs = model.input_ids();
        let outputs = model.output_ids();
        let (&[input_id], &[output_id]) = (inputs, outputs) else {
            return Err(OnnxError::InvalidModelIo {
                inputs: inputs.len(),
                outputs: outputs.len(),
            });
        };
        let spec = config.format.letterbox_spec();
        let tensor_buf = vec![0.0_f32; spec.tensor_len()];
        let thread_pool = Arc::new(ThreadPool::with_num_threads(config.num_threads));
        Ok(Self {
            model,
            input_id,
            output_id,
            thread_pool,
            preprocessor: Preprocessor::new(),
            tensor_buf,
            spec,
            config,
        })
    }

    /// Configured model architecture format.
    #[must_use]
    pub const fn format(&self) -> ModelFormat {
        self.config.format
    }

    /// Active detector configuration.
    #[must_use]
    pub const fn config(&self) -> &OnnxConfig {
        &self.config
    }

    /// Run one dry inference against the internal input buffer (zero-initialized prior to the
    /// first [`Detector::detect`] call) to verify the model accepts the expected `[1, 3, H, W]`
    /// float32 input and yields the expected `[1, cells, channels]` float32 output shape.
    ///
    /// # Errors
    /// Returns [`OnnxError::OutputShapeMismatch`] or [`OnnxError::ModelLoad`] if tensor execution
    /// fails or produces an unexpected output shape.
    pub fn verify_shapes(&self) -> Result<(), OnnxError> {
        let (w, h) = self.config.format.input_size();
        let input_shape = [
            1,
            3,
            usize::try_from(h).unwrap_or(0),
            usize::try_from(w).unwrap_or(0),
        ];
        let (out_shape, out_data) = self
            .run_tensor(input_shape, &self.tensor_buf)
            .map_err(|e| OnnxError::ModelLoad(e.to_string()))?;
        validate_output_shape(
            self.config.format.expected_output_shape(),
            out_shape,
            out_data.len(),
        )
    }

    fn run_tensor(
        &self, shape: [usize; 4], data: &[f32],
    ) -> Result<([usize; 3], Vec<f32>), DetectError> {
        let input = ValueView::from_shape(shape, data)
            .map_err(|e| DetectError::InvalidFrame(e.to_string()))?;
        let opts = RunOptions::default().with_thread_pool(Some(Arc::clone(&self.thread_pool)));
        let [output] = self
            .model
            .run_n(
                vec![(self.input_id, input.into())],
                [self.output_id],
                Some(opts),
            )
            .map_err(|e| DetectError::Inference(e.to_string()))?;
        output
            .into_shape_vec::<f32, 3>()
            .map_err(|e| DetectError::Inference(e.to_string()))
    }
}

impl Detector for OnnxDetector {
    fn detect(&mut self, frame: &RgbFrame) -> Result<Vec<Detection>, DetectError> {
        let transform = self
            .preprocessor
            .letterbox_into(frame, &self.spec, &mut self.tensor_buf);
        let (w, h) = self.config.format.input_size();
        let input_shape = [
            1,
            3,
            usize::try_from(h).unwrap_or(0),
            usize::try_from(w).unwrap_or(0),
        ];
        let (out_shape, out_data) = self.run_tensor(input_shape, &self.tensor_buf)?;
        decode_model_output(
            self.config.format,
            out_shape,
            &out_data,
            &transform,
            self.config.decode_options(),
        )
        .map_err(|e| DetectError::Inference(e.to_string()))
    }
}

/// Decode a raw model output tensor according to `format`, apply coordinate un-letterboxing and
/// class-wise NMS, and return validated detections.
///
/// Total over arbitrary float slices (including `NaN`, infinities, and malformed shapes): never
/// panics.
///
/// # Errors
/// [`OnnxError::OutputShapeMismatch`] or [`OnnxError::OutputLengthMismatch`] when `shape` or
/// `data.len()` does not match `format.expected_output_shape()`.
pub fn decode_model_output(
    format: ModelFormat, shape: [usize; 3], data: &[f32], transform: &LetterboxTransform,
    options: DecodeOptions,
) -> Result<Vec<Detection>, OnnxError> {
    let expected = format.expected_output_shape();
    validate_output_shape(expected, shape, data.len())?;
    let (input_w, input_h) = format.input_size();
    let threshold = clamp_threshold(options.score_threshold);
    match format {
        ModelFormat::NanoDetPlus320 | ModelFormat::NanoDetPlus416 => Ok(decode_nanodet_plus(
            input_w, input_h, data, transform, threshold, options,
        )),
        ModelFormat::YoloxNano416 => Ok(decode_yolox(
            input_w, input_h, data, transform, threshold, options,
        )),
    }
}

/// Decode a validated `NanoDet-Plus` `[1, N, 112]` float32 output tensor.
fn decode_nanodet_plus(
    input_w: u32, input_h: u32, data: &[f32], transform: &LetterboxTransform, threshold: f32,
    options: DecodeOptions,
) -> Vec<Detection> {
    let mut candidates = Vec::new();
    for (row, (gx, gy, stride)) in data
        .as_chunks::<NANODET_CHANNELS>()
        .0
        .iter()
        .zip(stride_cells(input_w, input_h, &NANODET_STRIDES))
    {
        let (scores, reg) = row.split_at(COCO_CLASSES);
        let (person, vehicle) = best_mapped_scores(scores, threshold);
        if person.is_none() && vehicle.is_none() {
            continue;
        }
        let stride_f = dim_u32_to_f32(stride);
        let Some([left, top, right, bottom]) = dfl_ltrb(reg, stride_f) else {
            continue;
        };
        let cx = dim_u32_to_f32(gx) * stride_f;
        let cy = dim_u32_to_f32(gy) * stride_f;
        let Ok(bbox) = transform.to_normalized_box(cx - left, cy - top, cx + right, cy + bottom)
        else {
            continue;
        };
        push_class_candidates(&mut candidates, person, vehicle, bbox);
    }

    nms(
        candidates,
        options.nms_iou_threshold,
        options.max_detections,
    )
}

/// Decode a validated `YOLOX-Nano` `[1, 3549, 85]` float32 output tensor.
fn decode_yolox(
    input_w: u32, input_h: u32, data: &[f32], transform: &LetterboxTransform, threshold: f32,
    options: DecodeOptions,
) -> Vec<Detection> {
    let mut candidates = Vec::new();
    for (row, (gx, gy, stride)) in data
        .as_chunks::<YOLOX_CHANNELS>()
        .0
        .iter()
        .zip(stride_cells(input_w, input_h, &YOLOX_STRIDES))
    {
        let [tx, ty, tw, th, obj, ..] = *row;
        let (_, scores) = row.split_at(5);
        if !(0.0..=1.0).contains(&obj) || obj < threshold {
            continue;
        }
        let (raw_person, raw_vehicle) = best_mapped_scores(scores, 0.0);
        let person = raw_person.map(|s| obj * s).filter(|&s| s >= threshold);
        let vehicle = raw_vehicle.map(|s| obj * s).filter(|&s| s >= threshold);
        if person.is_none() && vehicle.is_none() {
            continue;
        }
        let stride_f = dim_u32_to_f32(stride);
        let (cx, cy, w, h) = if options.yolox_outputs_decoded {
            (tx, ty, tw, th)
        } else {
            let col = dim_u32_to_f32(gx);
            let row_idx = dim_u32_to_f32(gy);
            (
                (tx + col) * stride_f,
                (ty + row_idx) * stride_f,
                tw.exp() * stride_f,
                th.exp() * stride_f,
            )
        };
        if !(cx.is_finite()
            && cy.is_finite()
            && w.is_finite()
            && h.is_finite()
            && w > 0.0
            && h > 0.0)
        {
            continue;
        }
        let half_w = 0.5 * w;
        let half_h = 0.5 * h;
        let Ok(bbox) =
            transform.to_normalized_box(cx - half_w, cy - half_h, cx + half_w, cy + half_h)
        else {
            continue;
        };
        push_class_candidates(&mut candidates, person, vehicle, bbox);
    }

    nms(
        candidates,
        options.nms_iou_threshold,
        options.max_detections,
    )
}

fn stride_cells(
    input_w: u32, input_h: u32, strides: &'static [u32],
) -> impl Iterator<Item = (u32, u32, u32)> {
    strides.iter().flat_map(move |&stride| {
        let grid_w = input_w.div_ceil(stride);
        let grid_h = input_h.div_ceil(stride);
        (0..grid_h).flat_map(move |gy| (0..grid_w).map(move |gx| (gx, gy, stride)))
    })
}

fn validate_output_shape(
    expected: [usize; 3], actual: [usize; 3], data_len: usize,
) -> Result<(), OnnxError> {
    if actual != expected {
        return Err(OnnxError::OutputShapeMismatch { expected, actual });
    }
    let expected_len = expected[0]
        .saturating_mul(expected[1])
        .saturating_mul(expected[2]);
    if data_len != expected_len {
        return Err(OnnxError::OutputLengthMismatch {
            expected: expected_len,
            actual: data_len,
        });
    }
    Ok(())
}

fn clamp_threshold(score_threshold: f32) -> f32 {
    if score_threshold.is_nan() {
        1.0
    } else {
        score_threshold.clamp(0.0, 1.0)
    }
}

/// Extract the best valid `Person` and `Vehicle` scores at or above `min_score` using
/// `ObjectClass::COCO_MAPPED_CLASSES` as the single source of truth for `COCO-80` class mapping.
fn best_mapped_scores(scores: &[f32], min_score: f32) -> (Option<f32>, Option<f32>) {
    let mut person: Option<f32> = None;
    let mut vehicle: Option<f32> = None;
    for (coco_id, class) in ObjectClass::COCO_MAPPED_CLASSES {
        let Some(score) = scores.get(coco_id).copied() else {
            continue;
        };
        if !(0.0..=1.0).contains(&score) || score < min_score {
            continue;
        }
        let slot = match class {
            ObjectClass::Person => &mut person,
            ObjectClass::Vehicle => &mut vehicle,
        };
        *slot = Some(slot.map_or(score, |prev| prev.max(score)));
    }
    (person, vehicle)
}

fn push_class_candidates(
    candidates: &mut Vec<Detection>, person: Option<f32>, vehicle: Option<f32>,
    bbox: super::types::NormalizedBox,
) {
    if let Some(score) = person {
        candidates.extend(Detection::new(ObjectClass::Person, score, bbox));
    }
    if let Some(score) = vehicle {
        candidates.extend(Detection::new(ObjectClass::Vehicle, score, bbox));
    }
}

/// Compute the 4 DFL (`reg_max = 7`, 8 bins per side) distances scaled by `stride`.
fn dfl_ltrb(reg: &[f32], stride: f32) -> Option<[f32; 4]> {
    let mut out = [0.0_f32; 4];
    for (slot, bins) in out.iter_mut().zip(reg.as_chunks::<NANODET_REG_BINS>().0) {
        *slot = dfl_expectation(bins)? * stride;
    }
    Some(out)
}

fn dfl_expectation(bins: &[f32]) -> Option<f32> {
    let mut max_logit = f32::NEG_INFINITY;
    for &v in bins {
        if !v.is_finite() {
            return None;
        }
        if v > max_logit {
            max_logit = v;
        }
    }
    let mut denom = 0.0_f32;
    let mut numer = 0.0_f32;
    for (idx, &v) in bins.iter().enumerate() {
        let w = (v - max_logit).exp();
        denom += w;
        numer += w * f32::from(u8::try_from(idx).unwrap_or(0));
    }
    Some(numer / denom)
}

fn dim_u32_to_f32(v: u32) -> f32 {
    f32::from(u16::try_from(v).unwrap_or(u16::MAX))
}

/// Safely open and read a local regular non-symlink model file up to `max_bytes`.
fn read_model_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, OnnxError> {
    read_regular_file(path, max_bytes).map_err(OnnxError::from)
}

impl From<FileReadError> for OnnxError {
    fn from(err: FileReadError) -> Self {
        match err {
            FileReadError::Io(io_err) => Self::Io(io_err),
            FileReadError::NonRegularFile => Self::NonRegularFile,
            FileReadError::TooLarge { max_bytes } => Self::ModelTooLarge { max_bytes },
        }
    }
}

#[cfg(test)]
pub(crate) use tests::{build_identity_onnx, build_padded_row_onnx, synthetic_nanodet_model};

#[cfg(test)]
mod tests {
    use std::io::Write;

    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;

    // --- Minimal pure-Rust ONNX protobuf builder for deterministic zero-weight tests ---

    fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let byte = u8::try_from(v & 0x7F).unwrap();
            v >>= 7;
            if v == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn pb_tag(out: &mut Vec<u8>, field: u64, wire_type: u64) {
        pb_varint(out, (field << 3) | wire_type);
    }

    fn pb_int64(out: &mut Vec<u8>, field: u64, v: i64) {
        pb_tag(out, field, 0);
        pb_varint(out, v.cast_unsigned());
    }

    fn pb_bytes(out: &mut Vec<u8>, field: u64, data: &[u8]) {
        pb_tag(out, field, 2);
        pb_varint(out, u64::try_from(data.len()).unwrap());
        out.extend_from_slice(data);
    }

    fn pb_string(out: &mut Vec<u8>, field: u64, s: &str) {
        pb_bytes(out, field, s.as_bytes());
    }

    fn pb_tensor_f32(name: &str, dims: &[i64], values: &[f32]) -> Vec<u8> {
        let mut msg = Vec::new();
        for &d in dims {
            pb_int64(&mut msg, 1, d);
        }
        pb_int64(&mut msg, 2, 1); // FLOAT
        pb_string(&mut msg, 8, name);
        let raw: Vec<u8> = values.iter().flat_map(|f| f.to_le_bytes()).collect();
        pb_bytes(&mut msg, 9, &raw);
        msg
    }

    fn pb_tensor_i64(name: &str, dims: &[i64], values: &[i64]) -> Vec<u8> {
        let mut msg = Vec::new();
        for &d in dims {
            pb_int64(&mut msg, 1, d);
        }
        pb_int64(&mut msg, 2, 7); // INT64
        pb_string(&mut msg, 8, name);
        let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        pb_bytes(&mut msg, 9, &raw);
        msg
    }

    fn pb_value_info(name: &str, elem_type: i64, dims: &[i64]) -> Vec<u8> {
        let mut shape = Vec::new();
        for &d in dims {
            let mut dim = Vec::new();
            pb_int64(&mut dim, 1, d);
            pb_bytes(&mut shape, 1, &dim);
        }
        let mut tensor_type = Vec::new();
        pb_int64(&mut tensor_type, 1, elem_type);
        pb_bytes(&mut tensor_type, 2, &shape);
        let mut ty = Vec::new();
        pb_bytes(&mut ty, 1, &tensor_type);
        let mut vi = Vec::new();
        pb_string(&mut vi, 1, name);
        pb_bytes(&mut vi, 2, &ty);
        vi
    }

    fn pb_node(op_type: &str, inputs: &[&str], outputs: &[&str]) -> Vec<u8> {
        let mut msg = Vec::new();
        for &inp in inputs {
            pb_string(&mut msg, 1, inp);
        }
        for &outp in outputs {
            pb_string(&mut msg, 2, outp);
        }
        pb_string(&mut msg, 4, op_type);
        msg
    }

    fn pb_model(graph: &[u8]) -> Vec<u8> {
        let mut opset = Vec::new();
        pb_int64(&mut opset, 2, 13);
        let mut model = Vec::new();
        pb_int64(&mut model, 1, 7); // ir_version = 7
        pb_bytes(&mut model, 7, graph);
        pb_bytes(&mut model, 8, &opset);
        model
    }

    /// Build a compact synthetic ONNX model that accepts `[1, 3, H, W]` and emits `[1, cells, C]`
    /// with a single populated anchor row at `cell_index` via ONNX `Pad` (zero checked-in weights).
    pub(crate) fn build_padded_row_onnx(
        input_h: i64, input_w: i64, total_cells: i64, cell_index: i64, row: &[f32],
    ) -> Vec<u8> {
        let channels = i64::try_from(row.len()).unwrap();
        let row_init = pb_tensor_f32("row", &[1, 1, channels], row);
        let pads = [0_i64, cell_index, 0, 0, total_cells - 1 - cell_index, 0];
        let pads_init = pb_tensor_i64("pads", &[6], &pads);
        let pad_node = pb_node("Pad", &["row", "pads"], &["output"]);
        let input_vi = pb_value_info("images", 1, &[1, 3, input_h, input_w]);
        let output_vi = pb_value_info("output", 1, &[1, total_cells, channels]);

        let mut graph = Vec::new();
        pb_bytes(&mut graph, 1, &pad_node);
        pb_bytes(&mut graph, 5, &row_init);
        pb_bytes(&mut graph, 5, &pads_init);
        pb_bytes(&mut graph, 11, &input_vi);
        pb_bytes(&mut graph, 12, &output_vi);
        pb_model(&graph)
    }

    /// Build a minimal `Identity` ONNX model with custom input/output counts and shapes.
    pub(crate) fn build_identity_onnx(
        input_names: &[&str], output_names: &[&str], elem_type: i64, shape: &[i64],
    ) -> Vec<u8> {
        let mut graph = Vec::new();
        for (&inp, &outp) in input_names.iter().zip(output_names.iter()) {
            let node = pb_node("Identity", &[inp], &[outp]);
            pb_bytes(&mut graph, 1, &node);
        }
        for &inp in input_names {
            let vi = pb_value_info(inp, elem_type, shape);
            pb_bytes(&mut graph, 11, &vi);
        }
        for &outp in output_names {
            let vi = pb_value_info(outp, elem_type, shape);
            pb_bytes(&mut graph, 12, &vi);
        }
        pb_model(&graph)
    }

    fn sha256_of(bytes: &[u8]) -> [u8; 32] {
        Sha256::digest(bytes).into()
    }

    fn test_transform(format: ModelFormat) -> LetterboxTransform {
        let mut pre = Preprocessor::new();
        let frame = RgbFrame::new(640, 480, vec![128; 640 * 480 * 3]).unwrap();
        let mut buf = Vec::new();
        pre.letterbox_into(&frame, &format.letterbox_spec(), &mut buf)
    }

    #[test]
    fn sha256_hex_parser_and_format_metadata() {
        let hex = "0123456789abcdefABCDEF01234567890123456789abcdefABCDEF0123456789";
        let parsed = parse_sha256_hex(hex).unwrap();
        assert_eq!(parsed[0], 0x01);
        assert_eq!(parsed[7], 0xef);
        assert_eq!(parsed[8], 0xab);

        for bad in [
            "",
            "abc",
            "g123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef00",
        ] {
            let err = parse_sha256_hex(bad).unwrap_err();
            assert!(matches!(err, OnnxError::InvalidSha256Hex));
            assert!(err.to_string().contains("64 ASCII hexadecimal"));
        }

        assert_eq!(ModelFormat::NanoDetPlus320.input_size(), (320, 320));
        assert_eq!(ModelFormat::NanoDetPlus320.strides(), &[8, 16, 32, 64]);
        assert_eq!(
            ModelFormat::NanoDetPlus320.expected_output_shape(),
            [1, 2125, 112]
        );
        assert_eq!(ModelFormat::NanoDetPlus416.input_size(), (416, 416));
        assert_eq!(ModelFormat::NanoDetPlus416.strides(), &[8, 16, 32, 64]);
        assert_eq!(
            ModelFormat::NanoDetPlus416.expected_output_shape(),
            [1, 3598, 112]
        );
        assert_eq!(ModelFormat::YoloxNano416.input_size(), (416, 416));
        assert_eq!(ModelFormat::YoloxNano416.strides(), &[8, 16, 32]);
        assert_eq!(
            ModelFormat::YoloxNano416.expected_output_shape(),
            [1, 3549, 85]
        );
    }

    #[test]
    fn config_validation_rejects_bad_parameters() {
        let base = OnnxConfig::new(
            PathBuf::from("m.onnx"),
            [0; 32],
            ModelFormat::NanoDetPlus320,
        );
        base.validate().unwrap();
        OnnxConfig {
            num_threads: MAX_NUM_THREADS,
            ..base.clone()
        }
        .validate()
        .unwrap();

        let bad_cases = [
            OnnxConfig {
                score_threshold: -0.1,
                ..base.clone()
            },
            OnnxConfig {
                score_threshold: f32::NAN,
                ..base.clone()
            },
            OnnxConfig {
                nms_iou_threshold: 1.5,
                ..base.clone()
            },
            OnnxConfig {
                max_detections: 0,
                ..base.clone()
            },
            OnnxConfig {
                max_model_bytes: 0,
                ..base.clone()
            },
            OnnxConfig {
                num_threads: 0,
                ..base.clone()
            },
            OnnxConfig {
                num_threads: MAX_NUM_THREADS + 1,
                ..base.clone()
            },
        ];
        for cfg in bad_cases {
            let err = cfg.validate().unwrap_err();
            assert!(matches!(err, OnnxError::InvalidConfig(_)));
            assert!(
                err.to_string()
                    .contains("invalid ONNX detector configuration")
            );
            assert!(matches!(
                OnnxDetector::load(cfg.clone()).unwrap_err(),
                OnnxError::InvalidConfig(_)
            ));
            assert!(matches!(
                OnnxDetector::from_bytes(Vec::new(), cfg).unwrap_err(),
                OnnxError::InvalidConfig(_)
            ));
        }
    }

    #[test]
    fn load_verifies_file_type_size_checksum_and_graph_io() {
        let dir = TempDir::new().unwrap();
        let row = vec![0.0_f32; NANODET_CHANNELS];
        let model_bytes = build_padded_row_onnx(320, 320, 2125, 0, &row);
        assert!(model_bytes.len() < 800, "synthetic model should stay tiny");
        let digest = sha256_of(&model_bytes);

        let model_path = dir.path().join("model.onnx");
        std::fs::write(&model_path, &model_bytes).unwrap();

        // Happy path via disk load + Debug output check.
        let cfg = OnnxConfig {
            max_model_bytes: model_bytes.len(),
            ..OnnxConfig::new(model_path.clone(), digest, ModelFormat::NanoDetPlus320)
        };
        let detector = OnnxDetector::load(cfg.clone()).unwrap();
        assert_eq!(detector.format(), ModelFormat::NanoDetPlus320);
        assert_eq!(detector.config().num_threads, 1);
        let dbg = format!("{detector:?}");
        assert!(dbg.contains("OnnxDetector"));
        assert!(dbg.contains("NanoDetPlus320"));

        // Missing file -> Io error.
        let missing = OnnxConfig::new(
            dir.path().join("missing.onnx"),
            digest,
            ModelFormat::NanoDetPlus320,
        );
        assert!(matches!(
            OnnxDetector::load(missing).unwrap_err(),
            OnnxError::Io(_)
        ));

        // Directory -> NonRegularFile.
        let dir_cfg = OnnxConfig::new(
            dir.path().to_path_buf(),
            digest,
            ModelFormat::NanoDetPlus320,
        );
        assert!(matches!(
            OnnxDetector::load(dir_cfg).unwrap_err(),
            OnnxError::NonRegularFile
        ));

        // Symlink -> NonRegularFile (Unix O_NOFOLLOW).
        #[cfg(unix)]
        {
            let link = dir.path().join("link.onnx");
            std::os::unix::fs::symlink(&model_path, &link).unwrap();
            let link_cfg = OnnxConfig::new(link, digest, ModelFormat::NanoDetPlus320);
            assert!(matches!(
                OnnxDetector::load(link_cfg).unwrap_err(),
                OnnxError::NonRegularFile
            ));
        }

        // Size cap via file metadata and via from_bytes.
        let tiny_cap = OnnxConfig {
            max_model_bytes: 16,
            ..cfg.clone()
        };
        assert!(matches!(
            OnnxDetector::load(tiny_cap.clone()).unwrap_err(),
            OnnxError::ModelTooLarge { max_bytes: 16 }
        ));
        assert!(matches!(
            OnnxDetector::from_bytes(model_bytes.clone(), tiny_cap).unwrap_err(),
            OnnxError::ModelTooLarge { max_bytes: 16 }
        ));

        // Checksum mismatch rejected before model parsing.
        let mut bad_digest = digest;
        bad_digest[0] ^= 0xFF;
        let bad_cfg = OnnxConfig::new(model_path, bad_digest, ModelFormat::NanoDetPlus320);
        assert!(matches!(
            OnnxDetector::load(bad_cfg).unwrap_err(),
            OnnxError::ChecksumMismatch
        ));

        // Invalid ONNX bytes with matching SHA-256 -> ModelLoad error.
        let garbage = b"not an onnx protobuf".to_vec();
        let garbage_cfg = OnnxConfig::new(
            PathBuf::from("bad.onnx"),
            sha256_of(&garbage),
            ModelFormat::NanoDetPlus320,
        );
        assert!(matches!(
            OnnxDetector::from_bytes(garbage, garbage_cfg).unwrap_err(),
            OnnxError::ModelLoad(_)
        ));

        // Multi-IO ONNX graph rejected at load time -> InvalidModelIo.
        let two_io = build_identity_onnx(&["a", "b"], &["x", "y"], 1, &[1, 2]);
        let two_io_cfg = OnnxConfig::new(
            PathBuf::from("two.onnx"),
            sha256_of(&two_io),
            ModelFormat::NanoDetPlus320,
        );
        assert!(matches!(
            OnnxDetector::from_bytes(two_io, two_io_cfg).unwrap_err(),
            OnnxError::InvalidModelIo {
                inputs: 2,
                outputs: 2
            }
        ));
    }

    #[test]
    fn nanodet_plus_end_to_end_inference_and_dfl_decode() {
        // Place a Person (class 0 = 0.88) and a Vehicle (class 2 = 0.72) at stride-8 cell
        // (gx=20, gy=20 -> cx=160, cy=160). Set DFL logits so bin 4 dominates (~4*8 = 32 px side).
        let mut row = vec![0.0_f32; NANODET_CHANNELS];
        row[0] = 0.88; // person
        row[2] = 0.72; // car -> Vehicle
        row[7] = 0.65; // truck -> Vehicle (lower than car; best vehicle score stays 0.72)
        for side in 0..4 {
            let base = COCO_CLASSES + side * NANODET_REG_BINS;
            for bin in 0..NANODET_REG_BINS {
                row[base + bin] = if bin == 4 { 20.0 } else { -20.0 };
            }
        }
        // Cell index for stride 8 (40x40 grid), gy=20, gx=20 -> 20*40 + 20 = 820.
        let model_bytes = build_padded_row_onnx(320, 320, 2125, 820, &row);
        let cfg = OnnxConfig::new(
            PathBuf::from("nanodet.onnx"),
            sha256_of(&model_bytes),
            ModelFormat::NanoDetPlus320,
        );
        let mut detector = OnnxDetector::from_bytes(model_bytes, cfg).unwrap();

        // Square 320x320 input -> zero letterbox padding, so 160 +/- 32 => [0.4, 0.6].
        let frame = RgbFrame::new(320, 320, vec![64; 320 * 320 * 3]).unwrap();
        let dets = detector.detect(&frame).unwrap();
        assert_eq!(dets.len(), 2);
        assert_eq!(dets[0].class(), ObjectClass::Person);
        assert!((dets[0].confidence() - 0.88).abs() < 1e-5);
        assert!((dets[0].bbox().x_min() - 0.4).abs() < 1e-3);
        assert!((dets[0].bbox().y_min() - 0.4).abs() < 1e-3);
        assert!((dets[0].bbox().x_max() - 0.6).abs() < 1e-3);
        assert!((dets[0].bbox().y_max() - 0.6).abs() < 1e-3);
        assert_eq!(dets[1].class(), ObjectClass::Vehicle);
        assert!((dets[1].confidence() - 0.72).abs() < 1e-5);

        // Also exercise NanoDetPlus416 path via decode_model_output.
        let mut flat416 = vec![0.0_f32; 3598 * NANODET_CHANNELS];
        // Stride 8 on 416 -> 52x52; pick cell (26, 26) -> index 26*52 + 26 = 1378.
        let start = 1378 * NANODET_CHANNELS;
        flat416[start..start + NANODET_CHANNELS].copy_from_slice(&row);
        let t416 = test_transform(ModelFormat::NanoDetPlus416);
        let dets416 = decode_model_output(
            ModelFormat::NanoDetPlus416,
            [1, 3598, NANODET_CHANNELS],
            &flat416,
            &t416,
            DecodeOptions {
                score_threshold: 0.5,
                max_detections: 10,
                ..DecodeOptions::default()
            },
        )
        .unwrap();
        assert_eq!(dets416.len(), 2);
    }

    #[test]
    fn yolox_nano_raw_and_decoded_modes() {
        // Raw grid mode: stride 8 (52x52), gx=26, gy=26 -> index 26*52 + 26 = 1378.
        // tx=0, ty=0 => cx=208, cy=208; tw=ln(13) => w=104; th=ln(13) => h=104.
        let mut raw_row = vec![0.0_f32; YOLOX_CHANNELS];
        raw_row[0] = 0.0;
        raw_row[1] = 0.0;
        raw_row[2] = 13.0_f32.ln();
        raw_row[3] = 13.0_f32.ln();
        raw_row[4] = 0.90; // objectness
        raw_row[5 + 2] = 0.80; // car -> 0.72

        let model_bytes = build_padded_row_onnx(416, 416, 3549, 1378, &raw_row);
        let cfg = OnnxConfig::new(
            PathBuf::from("yolox.onnx"),
            sha256_of(&model_bytes),
            ModelFormat::YoloxNano416,
        );
        let mut detector = OnnxDetector::from_bytes(model_bytes, cfg).unwrap();
        let frame = RgbFrame::new(416, 416, vec![32; 416 * 416 * 3]).unwrap();
        let dets = detector.detect(&frame).unwrap();
        assert_eq!(dets.len(), 1);
        assert_eq!(dets[0].class(), ObjectClass::Vehicle);
        assert!((dets[0].confidence() - 0.72).abs() < 1e-5);
        // 208 +/- 52 => [156, 260] / 416 = [0.375, 0.625].
        assert!((dets[0].bbox().x_min() - 0.375).abs() < 1e-3);
        assert!((dets[0].bbox().x_max() - 0.625).abs() < 1e-3);

        // Decoded center-size mode (`yolox_outputs_decoded = true`).
        let mut dec_row = vec![0.0_f32; YOLOX_CHANNELS];
        dec_row[0] = 208.0;
        dec_row[1] = 208.0;
        dec_row[2] = 104.0;
        dec_row[3] = 104.0;
        dec_row[4] = 0.95;
        dec_row[5] = 0.90; // person -> 0.855
        let dec_bytes = build_padded_row_onnx(416, 416, 3549, 0, &dec_row);
        let mut dec_cfg = OnnxConfig::new(
            PathBuf::from("yolox_dec.onnx"),
            sha256_of(&dec_bytes),
            ModelFormat::YoloxNano416,
        );
        dec_cfg.yolox_outputs_decoded = true;
        let mut dec_detector = OnnxDetector::from_bytes(dec_bytes, dec_cfg).unwrap();
        let dec_dets = dec_detector.detect(&frame).unwrap();
        assert_eq!(dec_dets.len(), 1);
        assert_eq!(dec_dets[0].class(), ObjectClass::Person);
        assert!((dec_dets[0].confidence() - 0.855).abs() < 1e-5);
    }

    #[test]
    fn decode_error_and_edge_branches() {
        let t320 = test_transform(ModelFormat::NanoDetPlus320);
        let opts = DecodeOptions {
            score_threshold: 0.5,
            nms_iou_threshold: 0.45,
            max_detections: 10,
            yolox_outputs_decoded: false,
        };

        // Shape mismatch and length mismatch.
        assert!(matches!(
            decode_model_output(ModelFormat::NanoDetPlus320, [1, 10, 112], &[], &t320, opts),
            Err(OnnxError::OutputShapeMismatch { .. })
        ));
        assert!(matches!(
            decode_model_output(
                ModelFormat::NanoDetPlus320,
                [1, 2125, 112],
                &[],
                &t320,
                opts
            ),
            Err(OnnxError::OutputLengthMismatch { .. })
        ));

        // NanoDet edge cases: non-finite DFL logit, collapsed zero-area box, Vehicle-only row,
        // non-unit class scores, and NaN score_threshold (clamps to 1.0).
        let mut nano_data = vec![0.0_f32; 2125 * NANODET_CHANNELS];
        nano_data[0] = 0.9;
        nano_data[COCO_CLASSES] = f32::NAN;
        let c1 = NANODET_CHANNELS;
        nano_data[c1] = 0.9;
        for side in 0..4 {
            nano_data[c1 + COCO_CLASSES + side * NANODET_REG_BINS] = 20.0;
            for b in 1..NANODET_REG_BINS {
                nano_data[c1 + COCO_CLASSES + side * NANODET_REG_BINS + b] = -20.0;
            }
        }
        // Cell 820 (center): Vehicle-only row (person = 0.0, out-of-range car = 1.5 ignored,
        // valid bus = 0.85 kept).
        let c_veh = 820 * NANODET_CHANNELS;
        nano_data[c_veh + 2] = 1.5;
        nano_data[c_veh + 5] = 0.85;
        for side in 0..4 {
            nano_data[c_veh + COCO_CLASSES + side * NANODET_REG_BINS + 4] = 20.0;
        }
        let nano_dets = decode_model_output(
            ModelFormat::NanoDetPlus320,
            [1, 2125, 112],
            &nano_data,
            &t320,
            opts,
        )
        .unwrap();
        assert_eq!(nano_dets.len(), 1);
        assert_eq!(nano_dets[0].class(), ObjectClass::Vehicle);
        assert_eq!(
            decode_model_output(
                ModelFormat::NanoDetPlus320,
                [1, 2125, 112],
                &nano_data,
                &t320,
                DecodeOptions {
                    score_threshold: f32::NAN,
                    ..opts
                },
            )
            .unwrap(),
            []
        );
    }

    #[test]
    fn decode_yolox_edge_branches() {
        let t416 = test_transform(ModelFormat::YoloxNano416);
        let dec_opts = DecodeOptions {
            score_threshold: 0.5,
            nms_iou_threshold: 0.45,
            max_detections: 10,
            yolox_outputs_decoded: true,
        };

        // YOLOX edge cases: non-unit/NaN obj, high obj with zero class scores, non-finite /
        // zero-width box, and box entirely inside letterbox padding.
        let mut yolox_data = vec![0.0_f32; 3549 * YOLOX_CHANNELS];
        yolox_data[4] = 0.9;
        let y1 = YOLOX_CHANNELS;
        yolox_data[y1] = 100.0;
        yolox_data[y1 + 1] = 100.0;
        yolox_data[y1 + 2] = 0.0;
        yolox_data[y1 + 3] = 50.0;
        yolox_data[y1 + 4] = 0.9;
        yolox_data[y1 + 5] = 0.9;
        let y2 = 2 * YOLOX_CHANNELS;
        yolox_data[y2] = 200.0;
        yolox_data[y2 + 1] = 5.0;
        yolox_data[y2 + 2] = 40.0;
        yolox_data[y2 + 3] = 4.0;
        yolox_data[y2 + 4] = 0.9;
        yolox_data[y2 + 5] = 0.9;
        let y3 = 3 * YOLOX_CHANNELS;
        yolox_data[y3 + 4] = f32::NAN;
        let y4 = 4 * YOLOX_CHANNELS;
        yolox_data[y4 + 4] = 1.5;
        let y5 = 5 * YOLOX_CHANNELS;
        yolox_data[y5] = f32::NAN;
        yolox_data[y5 + 1] = 100.0;
        yolox_data[y5 + 2] = 20.0;
        yolox_data[y5 + 3] = 20.0;
        yolox_data[y5 + 4] = 0.9;
        yolox_data[y5 + 5] = 0.9;
        assert_eq!(
            decode_model_output(
                ModelFormat::YoloxNano416,
                [1, 3549, 85],
                &yolox_data,
                &t416,
                dec_opts,
            )
            .unwrap(),
            []
        );
        // Non-unit class scores directly rejected by best_mapped_scores.
        assert_eq!(
            best_mapped_scores(
                &[-0.1, 1.5, f32::NAN, -0.5, 0.0, 2.0, -1.0, f32::INFINITY],
                0.0
            ),
            (None, None)
        );
    }

    #[test]
    fn inference_error_branches_and_helpers() {
        let frame = RgbFrame::new(320, 320, vec![0; 320 * 320 * 3]).unwrap();

        // Wrong output rank from an Identity model -> DetectError::Inference.
        let id_bytes = build_identity_onnx(&["x"], &["y"], 1, &[1, 3, 320, 320]);
        let id_cfg = OnnxConfig::new(
            PathBuf::from("id.onnx"),
            sha256_of(&id_bytes),
            ModelFormat::NanoDetPlus320,
        );
        let mut id_det = OnnxDetector::from_bytes(id_bytes, id_cfg).unwrap();
        assert!(matches!(
            id_det.detect(&frame),
            Err(DetectError::Inference(_))
        ));

        // Direct run_tensor input shape mismatch -> DetectError::InvalidFrame.
        assert!(matches!(
            id_det.run_tensor([1, 3, 2, 2], &[0.0_f32; 4]),
            Err(DetectError::InvalidFrame(_))
        ));

        // Runtime execution error when model input dtype does not match float32 -> DetectError::Inference.
        let i32_bytes = build_identity_onnx(&["x"], &["y"], 6, &[1, 3, 320, 320]);
        let i32_cfg = OnnxConfig::new(
            PathBuf::from("i32.onnx"),
            sha256_of(&i32_bytes),
            ModelFormat::NanoDetPlus320,
        );
        let mut i32_det = OnnxDetector::from_bytes(i32_bytes, i32_cfg).unwrap();
        assert!(matches!(
            i32_det.detect(&frame),
            Err(DetectError::Inference(_))
        ));

        // Wrong rank-3 output shape from a Pad model -> DetectError::Inference.
        let wrong_shape = build_padded_row_onnx(320, 320, 10, 0, &[0.0_f32; 8]);
        let ws_cfg = OnnxConfig::new(
            PathBuf::from("ws.onnx"),
            sha256_of(&wrong_shape),
            ModelFormat::NanoDetPlus320,
        );
        let mut ws_det = OnnxDetector::from_bytes(wrong_shape, ws_cfg).unwrap();
        assert!(matches!(
            ws_det.detect(&frame),
            Err(DetectError::Inference(_))
        ));
        assert!(matches!(
            ws_det.verify_shapes(),
            Err(OnnxError::OutputShapeMismatch { .. })
        ));
        assert!(matches!(
            id_det.verify_shapes(),
            Err(OnnxError::ModelLoad(_))
        ));

        let (valid_bytes, valid_hex) = synthetic_nanodet_model();
        let valid_det = OnnxDetector::from_bytes(
            valid_bytes,
            OnnxConfig::new(
                PathBuf::from("valid.onnx"),
                parse_sha256_hex(&valid_hex).unwrap(),
                ModelFormat::NanoDetPlus320,
            ),
        )
        .unwrap();
        valid_det.verify_shapes().unwrap();

        // Direct helper coverage for score extraction, DFL, and bounded file read.
        assert_eq!(best_mapped_scores(&[], 0.5), (None, None));
        assert_eq!(best_mapped_scores(&[0.2; 8], 0.5), (None, None));
        assert_eq!(best_mapped_scores(&[0.8, 0.7], 0.5), (Some(0.8), Some(0.7)));
        assert_eq!(
            best_mapped_scores(&[0.0, 0.0, 0.0, 0.0, 0.99, 0.0, 0.0, 0.0, 0.99], 0.5),
            (None, None)
        );
        assert!(dfl_ltrb(&[1.0; 32], 8.0).is_some());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"abc").unwrap();
        assert_eq!(read_model_file(file.path(), 10).unwrap(), b"abc");
    }

    /// Build a minimal valid `NanoDet-Plus` 320x320 ONNX model that always detects one `Person`
    /// (`0.88`) at the center cell, plus its lowercase hex `SHA-256`, for cross-module runtime tests.
    pub(crate) fn synthetic_nanodet_model() -> (Vec<u8>, String) {
        let mut row = vec![0.0_f32; NANODET_CHANNELS];
        row[0] = 0.88;
        for side in 0..4 {
            let base = COCO_CLASSES + side * NANODET_REG_BINS;
            for bin in 0..NANODET_REG_BINS {
                row[base + bin] = if bin == 4 { 20.0 } else { -20.0 };
            }
        }
        let bytes = build_padded_row_onnx(320, 320, 2125, 820, &row);
        let digest = sha256_of(&bytes);
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        (bytes, hex)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn onnx_loader_never_panics_on_arbitrary_bytes(data in prop::collection::vec(any::<u8>(), 0..512)) {
            let cfg = OnnxConfig::new(
                PathBuf::from("fuzz.onnx"),
                sha256_of(&data),
                ModelFormat::NanoDetPlus320,
            );
            let _ = OnnxDetector::from_bytes(data, cfg);
        }

        #[test]
        fn decoders_never_panic_on_arbitrary_bytes(
            raw in prop::collection::vec(any::<u8>(), 0..512),
            thresh in any::<f32>(),
            iou in any::<f32>(),
            decoded in any::<bool>(),
        ) {
            let floats: Vec<f32> = raw
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let t320 = test_transform(ModelFormat::NanoDetPlus320);
            let t416 = test_transform(ModelFormat::YoloxNano416);
            let opts = DecodeOptions {
                score_threshold: thresh,
                nms_iou_threshold: iou,
                max_detections: 16,
                yolox_outputs_decoded: decoded,
            };
            // Exercise length-mismatch rejection AND full-tensor decoding loops on arbitrary floats.
            let _ = decode_model_output(ModelFormat::NanoDetPlus320, [1, 2125, 112], &floats, &t320, opts);
            let _ = decode_model_output(ModelFormat::YoloxNano416, [1, 3549, 85], &floats, &t416, opts);

            let nano_full: Vec<f32> = floats
                .iter()
                .copied()
                .chain(std::iter::once(0.0))
                .cycle()
                .take(2125 * NANODET_CHANNELS)
                .collect();
            let yolox_full: Vec<f32> = floats
                .iter()
                .copied()
                .chain(std::iter::once(0.0))
                .cycle()
                .take(3549 * YOLOX_CHANNELS)
                .collect();
            let _ = decode_model_output(ModelFormat::NanoDetPlus320, [1, 2125, 112], &nano_full, &t320, opts);
            let _ = decode_model_output(ModelFormat::YoloxNano416, [1, 3549, 85], &yolox_full, &t416, opts);
        }
    }
}
