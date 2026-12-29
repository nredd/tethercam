//! Runtime H.264 encoder backend selection seam decoupled from configuration schemas.
//!
//! Keeps `media` strictly below `config` in the crate layer order: callers map configuration
//! enums into [`EncoderPreference`] and delegate backend creation to [`configure_encoder`].
//!
//! References:
//! - ITU-T H.264, Annex B
//! - [VA-API Specification](https://intel.github.io/libva/)

use std::fmt;
use std::path::PathBuf;

use super::encoder::{EncodeError, EncodedFrame, Encoder, EncoderConfig};
use super::frame::I420Frame;
use super::h264::SoftwareH264Encoder;
use super::vaapi::VaapiH264Encoder;

/// Requested H.264 encoder backend preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum EncoderPreference {
    /// Pure-Rust software encoder (`rusty_h264-encoder`, default).
    #[default]
    Software,
    /// Prefer Linux VA-API hardware encoding when available, falling back to software on failure.
    Auto,
    /// Require Linux VA-API hardware encoding; fail closed if unavailable.
    Vaapi,
    /// Require macOS VideoToolbox hardware encoding (reserved seam; currently fails closed).
    VideoToolbox,
}

/// Active H.264 encoder instance selected at runtime.
#[non_exhaustive]
pub enum ConfiguredEncoder {
    /// Pure-Rust software H.264 encoder (boxed to match the compact hardware variant size).
    Software(Box<SoftwareH264Encoder>),
    /// Thread-isolated Linux VA-API hardware H.264 encoder.
    Vaapi(VaapiH264Encoder),
}

impl ConfiguredEncoder {
    /// Canonical lowercase names of every configured or reserved H.264 encoder backend.
    #[cfg(feature = "test-support")]
    pub const KNOWN_BACKENDS: &[&str] = &["software", "vaapi", "videotoolbox"];

    /// Canonical lowercase name of the active encoder backend.
    #[must_use]
    pub const fn backend_name(&self) -> &'static str {
        match self {
            Self::Software(_) => "software",
            Self::Vaapi(_) => "vaapi",
        }
    }

    /// Resolved concrete backend preference matching the active encoder.
    #[must_use]
    pub const fn resolved_preference(&self) -> EncoderPreference {
        match self {
            Self::Software(_) => EncoderPreference::Software,
            Self::Vaapi(_) => EncoderPreference::Vaapi,
        }
    }
}

impl fmt::Debug for ConfiguredEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Software(enc) => f
                .debug_tuple("ConfiguredEncoder::Software")
                .field(enc)
                .finish(),
            Self::Vaapi(enc) => f
                .debug_tuple("ConfiguredEncoder::Vaapi")
                .field(enc)
                .finish(),
        }
    }
}

impl Encoder for ConfiguredEncoder {
    fn configure(config: EncoderConfig) -> Result<Self, EncodeError> {
        SoftwareH264Encoder::configure(config).map(|enc| Self::Software(Box::new(enc)))
    }

    fn config(&self) -> &EncoderConfig {
        match self {
            Self::Software(enc) => enc.config(),
            Self::Vaapi(enc) => enc.config(),
        }
    }

    fn sps(&self) -> &[u8] {
        match self {
            Self::Software(enc) => enc.sps(),
            Self::Vaapi(enc) => enc.sps(),
        }
    }

    fn pps(&self) -> &[u8] {
        match self {
            Self::Software(enc) => enc.pps(),
            Self::Vaapi(enc) => enc.pps(),
        }
    }

    fn force_keyframe(&mut self) {
        match self {
            Self::Software(enc) => enc.force_keyframe(),
            Self::Vaapi(enc) => enc.force_keyframe(),
        }
    }

    fn encode(
        &mut self, frame: &I420Frame, out: &mut Vec<u8>,
    ) -> Result<EncodedFrame, EncodeError> {
        match self {
            Self::Software(enc) => enc.encode(frame, out),
            Self::Vaapi(enc) => enc.encode(frame, out),
        }
    }
}

/// Configure an H.264 encoder according to `preference` and optional `vaapi_device`.
///
/// - [`EncoderPreference::Software`]: configures [`SoftwareH264Encoder`].
/// - [`EncoderPreference::Vaapi`]: requires [`VaapiH264Encoder`]; fails closed on error.
/// - [`EncoderPreference::Auto`]: attempts [`VaapiH264Encoder`] and logs a warning before falling
///   back to [`SoftwareH264Encoder`] if VA-API cannot open.
/// - [`EncoderPreference::VideoToolbox`]: reserved seam; returns [`EncodeError::Backend`].
///
/// # Errors
/// Returns [`EncodeError`] when configuration validation fails, when an explicit hardware backend
/// cannot open, or when software fallback fails.
pub fn configure_encoder(
    config: EncoderConfig, preference: EncoderPreference, vaapi_device: Option<PathBuf>,
) -> Result<ConfiguredEncoder, EncodeError> {
    configure_encoder_for_stream(config, preference, vaapi_device, "main")
}

/// Configure an H.264 encoder for a specific named stream (`"main"` or `"sub"`).
///
/// Behaves identically to [`configure_encoder`] while attaching `stream` to encoder selection
/// logs so fallback warnings distinguish main and sub streams.
///
/// # Errors
/// Returns [`EncodeError`] when configuration validation fails, when an explicit hardware backend
/// cannot open, or when software fallback fails.
pub(crate) fn configure_encoder_for_stream(
    config: EncoderConfig, preference: EncoderPreference, vaapi_device: Option<PathBuf>,
    stream: &'static str,
) -> Result<ConfiguredEncoder, EncodeError> {
    configure_encoder_with(
        config,
        preference,
        vaapi_device,
        stream,
        SoftwareH264Encoder::configure,
        VaapiH264Encoder::configure_with_device,
    )
}

type SoftwareOpenFn = fn(EncoderConfig) -> Result<SoftwareH264Encoder, EncodeError>;
type VaapiOpenFn = fn(EncoderConfig, Option<PathBuf>) -> Result<VaapiH264Encoder, EncodeError>;

fn configure_encoder_with(
    config: EncoderConfig, preference: EncoderPreference, vaapi_device: Option<PathBuf>,
    stream: &'static str, open_software: SoftwareOpenFn, open_vaapi: VaapiOpenFn,
) -> Result<ConfiguredEncoder, EncodeError> {
    let _level = config.level_idc()?;
    match preference {
        EncoderPreference::Software => {
            open_software(config).map(|enc| ConfiguredEncoder::Software(Box::new(enc)))
        }
        EncoderPreference::Vaapi => open_vaapi(config, vaapi_device).map(|enc| {
            log_vaapi_configured(config, stream);
            ConfiguredEncoder::Vaapi(enc)
        }),
        EncoderPreference::Auto => match open_vaapi(config, vaapi_device) {
            Ok(enc) => {
                log_vaapi_configured(config, stream);
                Ok(ConfiguredEncoder::Vaapi(enc))
            }
            Err(err) => {
                tracing::warn!(
                    event = "encoder_fallback",
                    stream,
                    requested = "vaapi",
                    fallback = "software",
                    reason = %err
                );
                open_software(config).map(|enc| ConfiguredEncoder::Software(Box::new(enc)))
            }
        },
        EncoderPreference::VideoToolbox => Err(EncodeError::Backend(
            "VideoToolbox hardware encoder is not yet available in this build".into(),
        )),
    }
}

fn log_vaapi_configured(config: EncoderConfig, stream: &'static str) {
    tracing::info!(
        event = "encoder_configured",
        stream,
        backend = "vaapi",
        width = config.width,
        height = config.height,
        fps = config.fps,
        bitrate_bps = config.bitrate_bps
    );
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::media::encoder::Profile;
    use crate::media::vaapi::VaapiBackend;

    thread_local! {
        static VAAPI_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    fn test_config() -> EncoderConfig {
        EncoderConfig {
            width: 16,
            height: 16,
            fps: 15,
            bitrate_bps: 200_000,
            keyframe_interval: 30,
            profile: Profile::Baseline,
        }
    }

    struct StubVaapiBackend;

    impl VaapiBackend for StubVaapiBackend {
        fn sps(&self) -> &[u8] {
            &[0x67, 0x4D, 0x40, 0x1F]
        }

        fn pps(&self) -> &[u8] {
            &[0x68, 0xEE, 0x3C, 0x80]
        }

        fn encode_nv12(&mut self, _nv12: &[u8], _keyframe: bool) -> Result<Vec<u8>, String> {
            Ok(vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01])
        }
    }

    fn fake_vaapi_ok(
        config: EncoderConfig, _device: Option<PathBuf>,
    ) -> Result<VaapiH264Encoder, EncodeError> {
        VAAPI_CALLS.with(|calls| calls.set(calls.get() + 1));
        VaapiH264Encoder::configure_with_factory(
            config,
            None,
            Box::new(|_| Ok(Box::new(StubVaapiBackend))),
        )
    }

    fn fake_vaapi_err(
        _config: EncoderConfig, _device: Option<PathBuf>,
    ) -> Result<VaapiH264Encoder, EncodeError> {
        Err(EncodeError::Backend("no DRM render node".into()))
    }

    fn exercise_fallback_and_validation(cfg: EncoderConfig) {
        // Auto falls back to software on VA-API failure for both main and sub streams.
        for stream in ["main", "sub"] {
            let auto_fb = configure_encoder_with(
                cfg,
                EncoderPreference::Auto,
                None,
                stream,
                SoftwareH264Encoder::configure,
                fake_vaapi_err,
            )
            .unwrap();
            assert_eq!(auto_fb.backend_name(), "software");
            assert_eq!(auto_fb.resolved_preference(), EncoderPreference::Software);
        }

        // Invalid config fails fast before calling `open_vaapi` even under `Auto`.
        let calls_before = VAAPI_CALLS.with(Cell::get);
        let invalid_cfg = EncoderConfig { width: 15, ..cfg };
        let invalid_err = configure_encoder_with(
            invalid_cfg,
            EncoderPreference::Auto,
            None,
            "main",
            SoftwareH264Encoder::configure,
            fake_vaapi_ok,
        )
        .unwrap_err();
        assert_eq!(
            invalid_err,
            EncodeError::InvalidDimensions {
                width: 15,
                height: 16,
            }
        );
        assert_eq!(VAAPI_CALLS.with(Cell::get), calls_before);

        // VideoToolbox seam fails closed.
        let vt_err = configure_encoder(cfg, EncoderPreference::VideoToolbox, None).unwrap_err();
        assert_eq!(
            vt_err,
            EncodeError::Backend(
                "VideoToolbox hardware encoder is not yet available in this build".into()
            )
        );
    }

    fn exercise_selection_paths() {
        let cfg = test_config();
        let frame = I420Frame::new(16, 16).unwrap();
        let mut out = Vec::new();

        // Default `Encoder::configure` selects software.
        let mut default_sw = ConfiguredEncoder::configure(cfg).unwrap();
        assert_eq!(default_sw.backend_name(), "software");
        assert_eq!(
            default_sw.resolved_preference(),
            EncoderPreference::Software
        );
        assert_eq!(default_sw.config(), &cfg);
        assert_ne!(default_sw.sps(), [] as [u8; 0]);
        assert_ne!(default_sw.pps(), [] as [u8; 0]);
        assert!(format!("{default_sw:?}").contains("ConfiguredEncoder::Software"));
        default_sw.force_keyframe();
        assert!(default_sw.encode(&frame, &mut out).unwrap().keyframe);

        // Explicit software preference.
        let sw = configure_encoder(cfg, EncoderPreference::Software, None).unwrap();
        assert_eq!(sw.backend_name(), "software");

        // Explicit VA-API success.
        let mut vaapi = configure_encoder_with(
            cfg,
            EncoderPreference::Vaapi,
            Some(PathBuf::from("/dev/dri/renderD128")),
            "main",
            SoftwareH264Encoder::configure,
            fake_vaapi_ok,
        )
        .unwrap();
        assert_eq!(vaapi.backend_name(), "vaapi");
        #[cfg(feature = "test-support")]
        {
            assert!(ConfiguredEncoder::KNOWN_BACKENDS.contains(&sw.backend_name()));
            assert!(ConfiguredEncoder::KNOWN_BACKENDS.contains(&vaapi.backend_name()));
            assert!(ConfiguredEncoder::KNOWN_BACKENDS.contains(&"videotoolbox"));
        }
        assert_eq!(vaapi.resolved_preference(), EncoderPreference::Vaapi);
        assert_eq!(
            vaapi.config(),
            &EncoderConfig {
                profile: Profile::Main,
                ..cfg
            }
        );
        assert_eq!(vaapi.sps(), &[0x67, 0x4D, 0x40, 0x1F]);
        assert_eq!(vaapi.pps(), &[0x68, 0xEE, 0x3C, 0x80]);
        assert!(format!("{vaapi:?}").contains("ConfiguredEncoder::Vaapi"));
        vaapi.force_keyframe();
        assert!(vaapi.encode(&frame, &mut out).unwrap().keyframe);

        // Explicit VA-API fails closed on error.
        let err = configure_encoder_with(
            cfg,
            EncoderPreference::Vaapi,
            None,
            "main",
            SoftwareH264Encoder::configure,
            fake_vaapi_err,
        )
        .unwrap_err();
        assert_eq!(err, EncodeError::Backend("no DRM render node".into()));

        // Auto prefers VA-API when available.
        let auto_ok = configure_encoder_with(
            cfg,
            EncoderPreference::Auto,
            None,
            "sub",
            SoftwareH264Encoder::configure,
            fake_vaapi_ok,
        )
        .unwrap();
        assert_eq!(auto_ok.backend_name(), "vaapi");
        assert_eq!(auto_ok.resolved_preference(), EncoderPreference::Vaapi);

        exercise_fallback_and_validation(cfg);
    }

    #[test]
    fn encoder_selection_covers_tracing_disabled_and_enabled() {
        assert_eq!(EncoderPreference::default(), EncoderPreference::Software);

        // Tracing disabled path (default test dispatcher).
        exercise_selection_paths();

        // Tracing enabled path capturing stream labels on VA-API configured and fallback logs.
        let logs = crate::supervisor::testing::LogCapture::new();
        tracing::dispatcher::with_default(&logs.dispatch(), exercise_selection_paths);
        let log_text = logs.text();
        assert!(
            log_text.contains(r#"event="encoder_configured" stream="main" backend="vaapi""#),
            "{log_text}"
        );
        assert!(
            log_text.contains(r#"event="encoder_configured" stream="sub" backend="vaapi""#),
            "{log_text}"
        );
        assert!(
            log_text.contains(
                r#"event="encoder_fallback" stream="main" requested="vaapi" fallback="software""#
            ),
            "{log_text}"
        );
        assert!(
            log_text.contains(
                r#"event="encoder_fallback" stream="sub" requested="vaapi" fallback="software""#
            ),
            "{log_text}"
        );
    }
}
