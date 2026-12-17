//! Local object-detection model verification without touching a camera or `config.toml`.
//!
//! References:
//! - `docs/detection.md`, model verification and `[detect]` configuration
//! - `docs/architecture.md`, object detection core contract

use std::io::Write;

use super::{DetectAction, Error};

/// Execute a `tethercam detect` subcommand without opening a camera or loading `config.toml`.
#[cfg(feature = "detect-onnx")]
pub(super) fn run(action: &DetectAction, out: &mut dyn Write) -> Result<(), Error> {
    match action {
        DetectAction::VerifyModel { path, format } => onnx::verify_model(path, *format, out),
    }
}

/// Fail closed when built without `--features detect-onnx`.
#[cfg(not(feature = "detect-onnx"))]
pub(super) fn run(_action: &DetectAction, _out: &mut dyn Write) -> Result<(), Error> {
    Err(Error::OnnxUnavailable)
}

#[cfg(feature = "detect-onnx")]
pub use onnx::ModelVerifyError;

#[cfg(feature = "detect-onnx")]
mod onnx {
    use std::fmt::Write as _;
    use std::io::Write;
    use std::path::Path;

    use sha2::{Digest, Sha256};

    use super::super::Error;
    use crate::bounded_file::{FileReadError, read_regular_file};
    use crate::config::{self, DetectModelFormat};
    use crate::detect::{DEFAULT_MAX_MODEL_BYTES, OnnxConfig, OnnxDetector, OnnxError};

    /// Sanitized local ONNX model verification failures (never echoes untrusted file paths).
    #[derive(Debug, thiserror::Error)]
    pub enum ModelVerifyError {
        /// Model path is non-UTF-8 or contains unprintable control, format, or separator
        /// characters.
        #[error("model path must be valid printable UTF-8 for config.toml")]
        InvalidPath,
        /// The model path resolved to a symlink, directory, FIFO, or other non-regular file.
        #[error("ONNX model path must be a regular non-symlink file")]
        NonRegularFile,
        /// The model file exceeded `DEFAULT_MAX_MODEL_BYTES`.
        #[error("ONNX model exceeds the {max_bytes}-byte limit")]
        TooLarge {
            /// Configured upper bound in bytes.
            max_bytes: usize,
        },
        /// `rten` failed to load or execute the ONNX graph.
        #[error("ONNX model failed to parse or execute; verify the file and --format")]
        InvalidModel,
        /// The ONNX graph did not declare exactly one input and one output node.
        #[error(
            "ONNX model must declare 1 input and 1 output, got {inputs} inputs and {outputs} outputs"
        )]
        InvalidModelIo {
            /// Declared input node count.
            inputs: usize,
            /// Declared output node count.
            outputs: usize,
        },
        /// The ONNX output tensor shape did not match the selected `--format`.
        #[error(
            "ONNX output tensor shape {actual:?} does not match expected {expected:?}; check --format"
        )]
        OutputShapeMismatch {
            /// Expected `[1, cells, channels]` shape.
            expected: [usize; 3],
            /// Actual output shape produced by the model.
            actual: [usize; 3],
        },
    }

    pub(super) fn verify_model(
        path: &Path, format: DetectModelFormat, out: &mut dyn Write,
    ) -> Result<(), Error> {
        let path_str = printable_utf8_path(path)?;
        let bytes = read_regular_file(path, DEFAULT_MAX_MODEL_BYTES).map_err(map_file_error)?;
        let (digest, sha_hex) = sha256_digest(&bytes);
        let onnx_format = format.to_onnx_format();
        let detector = OnnxDetector::from_bytes(
            bytes,
            OnnxConfig::new(path.to_path_buf(), digest, onnx_format),
        )
        .map_err(|e| map_onnx_error(&e))?;
        detector.verify_shapes().map_err(|e| map_onnx_error(&e))?;

        let (w, h) = onnx_format.input_size();
        writeln!(out, "Model format: {} ({w}x{h})", format.as_str())?;
        writeln!(out, "SHA-256: {sha_hex}")?;
        writeln!(out, "ONNX dry-load: ok")?;
        writeln!(out)?;
        writeln!(out, "[detect]")?;
        writeln!(out, "enabled = true")?;
        writeln!(out, "model_format = \"{}\"", format.as_str())?;
        writeln!(
            out,
            "model_path = {}",
            toml::Value::String(path_str.to_owned())
        )?;
        writeln!(out, "model_sha256 = \"{sha_hex}\"")?;
        Ok(())
    }

    fn printable_utf8_path(path: &Path) -> Result<&str, ModelVerifyError> {
        let text = path.to_str().ok_or(ModelVerifyError::InvalidPath)?;
        if text.is_empty() || text.chars().any(config::is_unprintable) {
            return Err(ModelVerifyError::InvalidPath);
        }
        Ok(text)
    }

    fn sha256_digest(bytes: &[u8]) -> ([u8; 32], String) {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        (digest, hex)
    }

    fn map_file_error(err: FileReadError) -> Error {
        match err {
            FileReadError::Io(io_err) => Error::Io(io_err),
            FileReadError::NonRegularFile => Error::Model(ModelVerifyError::NonRegularFile),
            FileReadError::TooLarge { max_bytes } => {
                Error::Model(ModelVerifyError::TooLarge { max_bytes })
            }
        }
    }

    fn map_onnx_error(err: &OnnxError) -> Error {
        let mapped = match *err {
            OnnxError::InvalidModelIo { inputs, outputs } => {
                ModelVerifyError::InvalidModelIo { inputs, outputs }
            }
            OnnxError::OutputShapeMismatch { expected, actual } => {
                ModelVerifyError::OutputShapeMismatch { expected, actual }
            }
            _ => ModelVerifyError::InvalidModel,
        };
        Error::Model(mapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Options, execute_with_path};
    use crate::config;

    #[cfg(not(feature = "detect-onnx"))]
    #[test]
    fn verify_model_fails_closed_without_detect_onnx_feature() {
        let mut out = Vec::new();
        let err = execute_with_path(
            Options::parse(["detect".into(), "verify-model".into(), "model.onnx".into()]),
            &mut out,
            Err(config::Error::ConfigDirectory),
        )
        .unwrap_err();
        assert!(matches!(err, Error::OnnxUnavailable), "{err:?}");
        assert!(err.to_string().contains("--features detect-onnx"), "{err}");
        assert_eq!(out, [] as [u8; 0]);
    }

    #[cfg(feature = "detect-onnx")]
    mod onnx_tests {
        use super::*;
        use crate::config::{Config, DetectConfig, DetectModelFormat};
        use crate::detect::DEFAULT_MAX_MODEL_BYTES;
        use serde::Deserialize;
        use std::path::PathBuf;

        #[derive(Deserialize)]
        struct DetectSnippetDoc {
            detect: DetectConfig,
        }

        fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
            loop {
                let b = u8::try_from(v & 0x7F).unwrap();
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn pb_bytes(out: &mut Vec<u8>, field: u64, data: &[u8]) {
            pb_varint(out, (field << 3) | 2);
            pb_varint(out, u64::try_from(data.len()).unwrap());
            out.extend_from_slice(data);
        }
        fn pb_int64(out: &mut Vec<u8>, field: u64, v: i64) {
            pb_varint(out, field << 3);
            pb_varint(out, v.cast_unsigned());
        }
        fn pb_vi(name: &str, dims: &[i64]) -> Vec<u8> {
            let mut shape = Vec::new();
            for &d in dims {
                let mut dim = Vec::new();
                pb_int64(&mut dim, 1, d);
                pb_bytes(&mut shape, 1, &dim);
            }
            let mut tensor_type = Vec::new();
            pb_int64(&mut tensor_type, 1, 1);
            pb_bytes(&mut tensor_type, 2, &shape);
            let mut ty = Vec::new();
            pb_bytes(&mut ty, 1, &tensor_type);
            let mut msg = Vec::new();
            pb_bytes(&mut msg, 1, name.as_bytes());
            pb_bytes(&mut msg, 2, &ty);
            msg
        }
        fn pb_node(op: &str, inputs: &[&str], outputs: &[&str]) -> Vec<u8> {
            let mut msg = Vec::new();
            for &inp in inputs {
                pb_bytes(&mut msg, 1, inp.as_bytes());
            }
            for &outp in outputs {
                pb_bytes(&mut msg, 2, outp.as_bytes());
            }
            pb_bytes(&mut msg, 4, op.as_bytes());
            msg
        }
        fn pb_model(graph: &[u8]) -> Vec<u8> {
            let mut opset = Vec::new();
            pb_int64(&mut opset, 2, 13);
            let mut model = Vec::new();
            pb_int64(&mut model, 1, 7);
            pb_bytes(&mut model, 7, graph);
            pb_bytes(&mut model, 8, &opset);
            model
        }

        fn build_multi_io_onnx() -> Vec<u8> {
            let mut graph = Vec::new();
            pb_bytes(&mut graph, 1, &pb_node("Identity", &["a"], &["x"]));
            pb_bytes(&mut graph, 1, &pb_node("Identity", &["b"], &["y"]));
            pb_bytes(&mut graph, 11, &pb_vi("a", &[1]));
            pb_bytes(&mut graph, 11, &pb_vi("b", &[1]));
            pb_bytes(&mut graph, 12, &pb_vi("x", &[1]));
            pb_bytes(&mut graph, 12, &pb_vi("y", &[1]));
            pb_model(&graph)
        }

        fn build_wrong_output_shape_onnx() -> Vec<u8> {
            let mut row_init = Vec::new();
            for d in [1_i64, 1, 8] {
                pb_int64(&mut row_init, 1, d);
            }
            pb_int64(&mut row_init, 2, 1);
            pb_bytes(&mut row_init, 8, b"row");
            pb_bytes(&mut row_init, 9, &[0_u8; 8 * 4]);

            let mut pads_init = Vec::new();
            pb_int64(&mut pads_init, 1, 6);
            pb_int64(&mut pads_init, 2, 7);
            pb_bytes(&mut pads_init, 8, b"pads");
            let pads: Vec<u8> = [0_i64, 0, 0, 0, 9, 0]
                .into_iter()
                .flat_map(i64::to_le_bytes)
                .collect();
            pb_bytes(&mut pads_init, 9, &pads);

            let mut graph = Vec::new();
            pb_bytes(
                &mut graph,
                1,
                &pb_node("Pad", &["row", "pads"], &["output"]),
            );
            pb_bytes(&mut graph, 5, &row_init);
            pb_bytes(&mut graph, 5, &pads_init);
            pb_bytes(&mut graph, 11, &pb_vi("images", &[1, 3, 320, 320]));
            pb_bytes(&mut graph, 12, &pb_vi("output", &[1, 10, 8]));
            pb_model(&graph)
        }

        #[test]
        fn verify_model_validates_synthetic_model_and_prints_parseable_toml_snippet() {
            let dir = tempfile::tempdir().unwrap();
            let (model_bytes, expected_sha) = crate::detect::onnx::synthetic_nanodet_model();
            let model_path = dir.path().join("nanodet \"test\" \\model.onnx");
            std::fs::write(&model_path, &model_bytes).unwrap();

            let mut out = Vec::new();
            execute_with_path(
                Options::parse([
                    "detect".into(),
                    "verify-model".into(),
                    model_path.as_os_str().to_owned(),
                ]),
                &mut out,
                Err(config::Error::ConfigDirectory),
            )
            .unwrap();

            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("Model format: nanodet_plus_320 (320x320)\n"));
            assert!(text.contains(&format!("SHA-256: {expected_sha}\n")));
            assert!(text.contains("ONNX dry-load: ok\n"));

            let snippet_idx = text.find("[detect]\n").unwrap();
            let snippet = &text[snippet_idx..];
            let parsed: DetectSnippetDoc = toml::from_str(snippet).unwrap();
            assert!(parsed.detect.enabled);
            assert_eq!(
                parsed.detect.model_format,
                DetectModelFormat::NanoDetPlus320
            );
            assert_eq!(parsed.detect.model_path.as_ref(), Some(&model_path));
            assert_eq!(parsed.detect.model_sha256.as_deref(), Some(&*expected_sha));

            let mut cfg = Config::generate().unwrap();
            cfg.detect = parsed.detect;
            cfg.validate().unwrap();

            // Write failure at every byte position returns Error::Io.
            for len in 0..text.len() {
                let mut sink = vec![0; len];
                let mut writer = sink.as_mut_slice();
                let err = run(
                    &DetectAction::VerifyModel {
                        path: model_path.clone(),
                        format: DetectModelFormat::NanoDetPlus320,
                    },
                    &mut writer,
                )
                .unwrap_err();
                assert!(matches!(err, Error::Io(_)), "{err:?}");
            }
        }

        #[test]
        fn verify_model_rejects_unsafe_paths_and_oversize() {
            let dir = tempfile::tempdir().unwrap();
            let (model_bytes, _) = crate::detect::onnx::synthetic_nanodet_model();
            let model_path = dir.path().join("nano320.onnx");
            std::fs::write(&model_path, &model_bytes).unwrap();

            // Missing file -> Io.
            let err = run(
                &DetectAction::VerifyModel {
                    path: dir.path().join("missing.onnx"),
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(matches!(err, Error::Io(_)), "{err:?}");

            // Directory -> NonRegularFile.
            let err = run(
                &DetectAction::VerifyModel {
                    path: dir.path().to_path_buf(),
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Model(ModelVerifyError::NonRegularFile)),
                "{err:?}"
            );

            // Symlink -> NonRegularFile (O_NOFOLLOW) and non-UTF-8 -> InvalidPath.
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;

                let link_path = dir.path().join("link.onnx");
                std::os::unix::fs::symlink(&model_path, &link_path).unwrap();
                let err = run(
                    &DetectAction::VerifyModel {
                        path: link_path,
                        format: DetectModelFormat::NanoDetPlus320,
                    },
                    &mut Vec::new(),
                )
                .unwrap_err();
                assert!(
                    matches!(err, Error::Model(ModelVerifyError::NonRegularFile)),
                    "{err:?}"
                );

                let non_utf8 = PathBuf::from(std::ffi::OsString::from_vec(vec![0xff]));
                let err = run(
                    &DetectAction::VerifyModel {
                        path: non_utf8,
                        format: DetectModelFormat::NanoDetPlus320,
                    },
                    &mut Vec::new(),
                )
                .unwrap_err();
                assert!(
                    matches!(err, Error::Model(ModelVerifyError::InvalidPath)),
                    "{err:?}"
                );
            }

            // Empty or unprintable path -> InvalidPath.
            for bad_path in [PathBuf::new(), PathBuf::from("bad\nmodel.onnx")] {
                let err = run(
                    &DetectAction::VerifyModel {
                        path: bad_path,
                        format: DetectModelFormat::NanoDetPlus320,
                    },
                    &mut Vec::new(),
                )
                .unwrap_err();
                assert!(
                    matches!(err, Error::Model(ModelVerifyError::InvalidPath)),
                    "{err:?}"
                );
            }

            // Oversized file -> TooLarge.
            let big_path = dir.path().join("oversize.onnx");
            let big_file = std::fs::File::create(&big_path).unwrap();
            big_file
                .set_len(u64::try_from(DEFAULT_MAX_MODEL_BYTES + 1).unwrap())
                .unwrap();
            let err = run(
                &DetectAction::VerifyModel {
                    path: big_path,
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::Model(ModelVerifyError::TooLarge {
                        max_bytes: DEFAULT_MAX_MODEL_BYTES
                    })
                ),
                "{err:?}"
            );
        }

        #[test]
        fn verify_model_rejects_invalid_and_mismatched_models() {
            let dir = tempfile::tempdir().unwrap();
            let (model_bytes, _) = crate::detect::onnx::synthetic_nanodet_model();
            let model_path = dir.path().join("nano320.onnx");
            std::fs::write(&model_path, &model_bytes).unwrap();

            // Input-shape mismatch for 416 formats triggers InvalidModel.
            for format in [
                DetectModelFormat::NanoDetPlus416,
                DetectModelFormat::YoloxNano416,
            ] {
                let mut out = Vec::new();
                let err = run(
                    &DetectAction::VerifyModel {
                        path: model_path.clone(),
                        format,
                    },
                    &mut out,
                )
                .unwrap_err();
                assert!(
                    matches!(err, Error::Model(ModelVerifyError::InvalidModel)),
                    "{err:?}"
                );
                assert!(err.to_string().contains("--format"), "{err}");
                assert_eq!(out, [] as [u8; 0]);
            }

            // Output-shape mismatch on matching 320x320 input triggers OutputShapeMismatch.
            let wrong_out_path = dir.path().join("wrong-out.onnx");
            std::fs::write(&wrong_out_path, build_wrong_output_shape_onnx()).unwrap();
            let err = run(
                &DetectAction::VerifyModel {
                    path: wrong_out_path,
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::Model(ModelVerifyError::OutputShapeMismatch {
                        expected: [1, 2125, 112],
                        actual: [1, 10, 8]
                    })
                ),
                "{err:?}"
            );
            assert!(err.to_string().contains("check --format"), "{err}");

            // Corrupt ONNX bytes -> InvalidModel.
            let bad_onnx = dir.path().join("bad.onnx");
            std::fs::write(&bad_onnx, b"not an onnx model").unwrap();
            let err = run(
                &DetectAction::VerifyModel {
                    path: bad_onnx,
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Model(ModelVerifyError::InvalidModel)),
                "{err:?}"
            );

            // Multi-IO ONNX graph -> InvalidModelIo.
            let multi_onnx = dir.path().join("multi.onnx");
            std::fs::write(&multi_onnx, build_multi_io_onnx()).unwrap();
            let err = run(
                &DetectAction::VerifyModel {
                    path: multi_onnx,
                    format: DetectModelFormat::NanoDetPlus320,
                },
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::Model(ModelVerifyError::InvalidModelIo {
                        inputs: 2,
                        outputs: 2
                    })
                ),
                "{err:?}"
            );
        }
    }
}
