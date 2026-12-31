//! Explicit operator I/O, total argument parsing and command dispatch.
//!
//! References:
//! - `docs/architecture.md`, configuration, security and supervisor contracts

#[cfg(feature = "macos-icc")]
mod cameras;
mod detect;
#[cfg(test)]
mod diagnostic_tests;
mod diagnostics;
#[cfg(feature = "macos-icc")]
mod empty;
mod first_frame;
#[cfg(feature = "macos-icc")]
mod icc;
#[cfg(not(feature = "macos-icc"))]
mod icc {
    //! Without the `macos-icc` feature the native backend cannot be selected.

    use super::{Error, Options, Write};

    pub(super) fn run_stdout() -> std::process::ExitCode {
        super::run(&mut std::io::stdout())
    }
    use crate::config::Config;

    pub(super) fn launch(
        _options: &Options, _cfg: &Config, _dispatch: &tracing::Dispatch, _out: &mut dyn Write,
    ) -> Result<(), Error> {
        Err(Error::IccUnavailable)
    }
}
mod native;
mod options;
#[cfg(test)]
mod options_tests;
mod simulator;
mod status;
#[cfg(test)]
mod tests;
mod v4l2;

#[cfg(feature = "detect-onnx")]
pub use detect::ModelVerifyError;
pub use first_frame::FirstFrameCause;
pub use options::{Command, DetectAction, Options, ParseError};
pub use status::StatusError;

use std::io::Write;
use std::process::ExitCode;

use thiserror::Error;

use crate::config::{self, Config};
use crate::supervisor::{CameraSource, SonySource, UsbPtpSource};

/// The version banner printed without arguments or with `--version`.
pub const BANNER: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"), "\n");
/// Short command/option help. Daemon operations require an explicit `service` subcommand.
pub const HELP: &str = "tethercam setup [--config PATH]\n\
setup creates owner-only credentials and identity.\n\
tethercam probe|doctor [--config PATH] [--simulate JPEG [--backend usb|icc|v4l2]]\n\
probe inspects a camera; doctor checks readiness.\n\
tethercam run [--config PATH] [--simulate JPEG [--backend usb|icc|v4l2]] [--no-discovery]\n\
run serves in the foreground; --no-discovery disables multicast WS-Discovery announcements.\n\
tethercam doctor [--config PATH] [--report]\n\
--report prints a sanitized support summary.\n\
tethercam status [--config PATH]\n\
status queries the running service's authenticated /tethercam/status endpoint.\n\
tethercam cameras [--config PATH] [--backend usb|icc|v4l2] [--describe]\n\
cameras lists what the selected backend can see (defaults to the configured camera_backend or usb; multi-camera configs list each configured backend when --backend is omitted); --describe (icc only) briefly opens each device read-only for its make and model, which can raise a trust prompt on a phone; with camera_id set only that device is described.\n\
tethercam service install|uninstall|status [--user] [--instance NAME]\n\
Linux defaults to a privileged system unit; --user selects its user manager. --instance NAME manages a per-instance systemd unit (tethercam@NAME.service with isolated config and state directories; Linux only). macOS uses a per-user launchd agent. Service paths are fixed; uninstall retains credentials.\n\
tethercam detect verify-model PATH [--format nanodet_plus_320|nanodet_plus_416|yolox_nano_416]\n\
verify-model checks regular-file safety, computes SHA-256, dry-loads the ONNX model (requires --features detect-onnx), and prints a [detect] config snippet.\n";

/// User-facing diagnostic categories. Values supplied by cameras and configuration parsers are
/// retained as sources but never interpolated into CLI errors or logs.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// A fixed, sanitized report failure category.
    #[error("{0}")]
    Report(&'static str),
    /// Invalid arguments.
    #[error(transparent)]
    Arguments(#[from] ParseError),
    /// A protected native service lifecycle operation failed.
    #[error(transparent)]
    Service(#[from] crate::service::Error),
    /// Configuration parsing, permissions or validation failed.
    #[error("{}", format_config_error(.0))]
    Config(#[from] config::Error),
    /// Writing operator output or reading a simulator JPEG failed.
    #[error("operator input/output failed")]
    Io(#[from] std::io::Error),
    /// No selected camera is attached.
    #[error("no selected camera; connect a supported camera (for Sony PTP, enable PC Remote mode)")]
    NoCamera,
    /// A sanitized USB enumeration/opening failure.
    #[error(transparent)]
    Open(#[from] crate::supervisor::OpenError),
    /// A sanitized failure while inspecting the camera session.
    #[error("camera probe failed: {}", .0.to_string().trim_start_matches("no first frame: "))]
    Probe(FirstFrameCause),
    /// `doctor` got no first live-view frame; the category names the likely cause.
    #[error(transparent)]
    FirstFrame(#[from] FirstFrameCause),
    /// The clock is unsuitable for authenticated ONVIF clients.
    #[error("system clock is implausible; synchronize time before adoption")]
    Clock,
    /// A configured port is not available.
    #[error("configured listener unavailable; check addresses, permissions and port conflicts")]
    Ports,
    /// No selected network interface can advertise this listener.
    #[error("no usable network interface for discovery")]
    Interface,
    /// `camera_backend = "icc"` cannot run here: unsupported platform or build, or the one native
    /// runtime could not start. The application never ran, so nothing was started or opened.
    #[error(
        "camera_backend `icc` is unavailable: it needs macOS, a build with the `macos-icc` feature and a free native runtime"
    )]
    IccUnavailable,
    /// `camera_backend = "v4l2"` is supported only on Linux without `--simulate`.
    #[error(
        "camera_backend `v4l2` is only supported on Linux (pass `--simulate JPEG` for cross-platform V4L2 simulation)"
    )]
    V4l2UnsupportedOnPlatform,
    /// A single-camera command received a multi-camera `[[cameras]]` configuration.
    #[error(
        "multi-camera `[[cameras]]` configuration is not supported by this command; use a single-camera config"
    )]
    MultiCameraUnsupported,
    /// Required Linux VA-API hardware encoder is disabled or its render node is unusable.
    #[error(
        "required VA-API encoder is unavailable; check `--features hw-vaapi`, render node permissions (`SupplementaryGroups=render`, `DeviceAllow=char-drm rw`), or set `streams.encoder = \"auto\"`"
    )]
    VaapiUnavailable,
    /// ONNX model verification requires the `detect-onnx` cargo feature.
    #[error("ONNX model verification requires building with `--features detect-onnx`")]
    OnnxUnavailable,
    /// Local ONNX model verification failed.
    #[cfg(feature = "detect-onnx")]
    #[error(transparent)]
    Model(#[from] detect::ModelVerifyError),
    /// The native runtime failed after the application started, e.g. its worker panicked. This
    /// is not a platform or build problem: something ran and may have touched the camera.
    #[error("camera_backend `icc` failed after it started; check the log and restart the process")]
    IccFailed,
    /// The one native runtime is quarantined for the life of the process.
    #[error("native camera runtime quarantined; it cannot be reused, restart the process")]
    Quarantined,
    /// A support report failed and native cleanup quarantined the runtime.
    #[cfg(feature = "macos-icc")]
    #[error("native camera runtime quarantined; it cannot be reused, restart the process")]
    QuarantinedReport(Option<&'static str>),
    /// Probe failed and quarantined the native camera runtime.
    #[error("{}; native camera runtime quarantined; restart the process", Error::Probe(*.0))]
    QuarantinedProbe(FirstFrameCause),
    /// The simulator input is not a supported JPEG.
    #[error("simulator JPEG rejected")]
    Simulator,
    /// Network/media service startup or serving failed.
    #[error("{}", format_runtime_error(.0))]
    Runtime(#[from] crate::supervisor::RunError),
    /// Querying a running instance's authenticated `/tethercam/status` endpoint failed.
    #[error("status query failed: {0}")]
    Status(#[from] StatusError),
}

/// Parse process arguments, dispatch and report errors through `out`, never an implicit print.
pub fn run(out: &mut dyn Write) -> ExitCode {
    run_using(out, &icc::launch)
}

/// Run with an owned stdout sink so the ICC worker and cleanup watcher can write to it
/// even when native cleanup prevents the main thread from returning.
pub fn run_stdout() -> ExitCode {
    icc::run_stdout()
}

/// Maximum characters printed for a sanitized device text field in `tethercam cameras`.
pub(super) const MAX_DEVICE_LABEL_CHARS: usize = 64;

/// Sanitize untrusted device text for operator output: replace control, format and separator
/// characters (`is_unprintable`) with `?`, bound to [`MAX_DEVICE_LABEL_CHARS`], and trim.
pub(super) fn sanitize_device_text(text: &str) -> String {
    text.chars()
        .take(MAX_DEVICE_LABEL_CHARS)
        .map(|c| if config::is_unprintable(c) { '?' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

type IccLaunch<'a> =
    dyn Fn(&Options, &Config, &tracing::Dispatch, &mut dyn Write) -> Result<(), Error> + 'a;
type BackendDispatch<'a> = dyn Fn(&Options, &Config, &mut dyn Write) -> Result<(), Error> + 'a;
type ServiceFactory<'a> =
    dyn FnMut(bool, Option<&str>) -> Result<crate::service::Manager, crate::service::Error> + 'a;

fn format_config_error(error: &config::Error) -> String {
    match error {
        config::Error::Validation { key, .. } => {
            format!("configuration rejected: invalid value for `{key}`")
        }
        config::Error::Permissions => {
            "configuration rejected: file permissions must be owner-only (0600)".into()
        }
        config::Error::ConfigDirectory => {
            "configuration rejected: configuration directory could not be prepared".into()
        }
        config::Error::Io(err) => match err.kind() {
            std::io::ErrorKind::NotFound => {
                "configuration file not found; run `tethercam setup` or check `--config`".into()
            }
            std::io::ErrorKind::PermissionDenied => {
                "configuration file cannot be opened: permission denied".into()
            }
            _ => "configuration rejected: I/O error reading configuration file".into(),
        },
        config::Error::Parse(_) => {
            "configuration rejected: invalid TOML syntax or unknown/missing field".into()
        }
        config::Error::Random => "configuration rejected: system random source unavailable".into(),
        config::Error::Serialize => {
            "configuration rejected: failed to serialize configuration".into()
        }
    }
}

const fn format_runtime_error(error: &crate::supervisor::RunError) -> &'static str {
    use crate::supervisor::RunError;
    match error {
        RunError::Config(_) => {
            "runtime failed: invalid configuration; check syntax, values and owner-only permissions"
        }
        RunError::Supervisor(_) => {
            "runtime failed: invalid supervisor timing; check `streams.frame_rate`"
        }
        RunError::Pipeline(_) => {
            "runtime failed: media pipeline or encoder failed; check `streams` settings and encoder availability"
        }
        RunError::Rtsp(_) => {
            "runtime failed: RTSP listener unavailable; check `rtsp_address`, `rtsp_port` and permissions"
        }
        RunError::Http(_) => {
            "runtime failed: ONVIF listener unavailable; check `onvif_address`, `onvif_port` and permissions"
        }
        RunError::Model(_) => {
            "runtime failed: invalid advertised ONVIF device model; check `device_name` and `streams` settings"
        }
        RunError::Auth(_) => {
            "runtime failed: RTSP authentication initialization failed; check configured credentials"
        }
        RunError::OnvifAuth(_) => {
            "runtime failed: ONVIF credentials rejected; check `[credentials]`"
        }
        RunError::OnvifSetup(_) => {
            "runtime failed: ONVIF authentication initialization failed; check system entropy and retry"
        }
        RunError::CameraStopped => {
            "runtime failed: camera actor stopped before startup; check camera connection and logs"
        }
        RunError::Worker => {
            "runtime failed: background runtime worker failed; check logs and restart"
        }
        RunError::Discovery => {
            "runtime failed: WS-Discovery unavailable; check network interfaces or pass `--no-discovery`"
        }
        RunError::Output(_) => "runtime failed: cannot write operator output",
        RunError::DetectionUnavailable => {
            "runtime failed: object detection requires building with `--features detect-onnx`"
        }
        RunError::DetectionModel => {
            "runtime failed: failed to load object detection model; verify `detect.model_path`, `detect.model_sha256` and `detect.model_format`"
        }
        RunError::Mqtt(_) => "runtime failed: invalid MQTT configuration; check `[mqtt]` settings",
        RunError::MqttTlsUnavailable => {
            "runtime failed: MQTT TLS requires building with `--features mqtt-tls`"
        }
        RunError::MqttTls => {
            "runtime failed: failed to initialize MQTT TLS; check `mqtt.ca_cert_path`, `mqtt.server_name` and broker settings"
        }
        RunError::Lifecycle(_) => {
            "runtime failed: invalid detection lifecycle configuration; check `[detect]` thresholds and timers"
        }
    }
}

fn dispatch_nusb(options: &Options, cfg: &Config, out: &mut dyn Write) -> Result<(), Error> {
    dispatch_runtime(
        options,
        cfg,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        crate::transport::usb::NusbBus,
    )
}

fn run_using(out: &mut dyn Write, launch: &IccLaunch<'_>) -> ExitCode {
    // The executable owns global logging. If an embedding host already installed a logger,
    // retain it; `execute` itself changes only the scoped tracing subscriber.
    let _ = tracing_log::LogTracer::init();
    finish(
        execute_using(
            Options::parse(std::env::args_os().skip(1)),
            out,
            config::default_path(),
            &mut crate::service::Manager::new_instance,
            launch,
            &dispatch_nusb,
            &v4l2::dispatch_native,
        ),
        out,
    )
}

fn finish(result: Result<(), Error>, out: &mut dyn Write) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Report(_)) => ExitCode::FAILURE,
        Err(error) => {
            let _ = writeln!(out, "Error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Dispatch already parsed options. Setup explicitly presents the generated credentials to
/// the operator through `out`; no tracing event contains credentials, URLs or device identity.
///
/// # Errors
/// Returns typed argument, file, camera or runtime diagnostics. Support reports write and
/// flush their own sanitized failure category before returning `Error::Report`. On ICC,
/// borrowed output from the worker is buffered until native cleanup returns.
pub fn execute(options: Result<Options, ParseError>, out: &mut dyn Write) -> Result<(), Error> {
    execute_with_path(options, out, config::default_path())
}

fn execute_with_path(
    options: Result<Options, ParseError>, out: &mut dyn Write,
    default_path: Result<std::path::PathBuf, config::Error>,
) -> Result<(), Error> {
    execute_with_service(
        options,
        out,
        default_path,
        &mut crate::service::Manager::new_instance,
    )
}

fn execute_with_service(
    options: Result<Options, ParseError>, out: &mut dyn Write,
    default_path: Result<std::path::PathBuf, config::Error>, service: &mut ServiceFactory<'_>,
) -> Result<(), Error> {
    execute_using(
        options,
        out,
        default_path,
        service,
        &icc::launch,
        &dispatch_nusb,
        &v4l2::dispatch_native,
    )
}

fn execute_using(
    options: Result<Options, ParseError>, out: &mut dyn Write,
    default_path: Result<std::path::PathBuf, config::Error>, service: &mut ServiceFactory<'_>,
    launch: &IccLaunch<'_>, usb: &BackendDispatch<'_>, v4l2: &BackendDispatch<'_>,
) -> Result<(), Error> {
    let options = options?;
    if options.report {
        if options.command != Command::Doctor {
            return Err(ParseError::Invalid.into());
        }
        let result = writeln!(
            out,
            "tethercam: {}\nos: {}\narch: {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        )
        .map_err(Error::Io)
        .and_then(|()| execute_selected(&options, out, default_path, service, launch, usb, v4l2));
        return finish_report(out, &result);
    }
    execute_selected(&options, out, default_path, service, launch, usb, v4l2)
}

fn finish_report(out: &mut dyn Write, result: &Result<(), Error>) -> Result<(), Error> {
    let category = result.as_ref().err().map(report_error);
    finalize_report(out, category)
        .or(Err(Error::Report("io")))
        .and(category.map_or(Ok(()), |category| Err(Error::Report(category))))
}

/// Write fixed categories and attempt the flush even when a write fails.
fn finalize_report<'a>(
    out: &mut dyn Write, categories: impl IntoIterator<Item = &'a str>,
) -> std::io::Result<()> {
    let written = categories
        .into_iter()
        .try_for_each(|category| writeln!(out, "Error: {category}"));
    written.and(out.flush())
}

fn report_error(error: &Error) -> &'static str {
    match error {
        Error::Config(_) | Error::MultiCameraUnsupported => "configuration",
        Error::Clock => "clock",
        Error::Ports => "ports",
        Error::VaapiUnavailable
        | Error::Runtime(crate::supervisor::RunError::Pipeline(
            crate::supervisor::PipelineError::Encode(_),
        )) => "encoder",
        Error::Runtime(
            crate::supervisor::RunError::DetectionUnavailable
            | crate::supervisor::RunError::DetectionModel,
        ) => "detect",
        Error::Runtime(
            crate::supervisor::RunError::MqttTlsUnavailable | crate::supervisor::RunError::MqttTls,
        ) => "mqtt_tls",
        Error::NoCamera => "no_camera",
        Error::Open(_) => "camera_open",
        Error::FirstFrame(cause) => match cause {
            FirstFrameCause::NotRemote => "not_remote",
            FirstFrameCause::Refused => "handshake_refused",
            FirstFrameCause::LiveViewUnavailable => "live_view_unavailable",
            FirstFrameCause::NotReady => "live_view_not_ready",
            FirstFrameCause::NoFrame => "no_frame",
            FirstFrameCause::Timeout => "camera_timeout",
            FirstFrameCause::Disconnected => "camera_disconnected",
            FirstFrameCause::Transport => "transport",
            FirstFrameCause::Busy => "camera_busy",
            FirstFrameCause::Permission => "camera_permission",
            FirstFrameCause::Rejected => "camera_rejected",
            FirstFrameCause::Protocol => "protocol",
            FirstFrameCause::Decode => "frame_decode",
            FirstFrameCause::Encoder => "encoder",
            FirstFrameCause::CloseFailed => "camera_close",
            FirstFrameCause::Framing => "framing",
            FirstFrameCause::Unclassified => "camera_unclassified",
            #[cfg(feature = "macos-icc")]
            FirstFrameCause::NativeDeadline => "camera_timeout",
            #[cfg(feature = "macos-icc")]
            FirstFrameCause::Native(_) => "backend",
            FirstFrameCause::Quarantined => "backend",
            FirstFrameCause::CleanupFailed => "camera_close",
        },
        Error::IccUnavailable
        | Error::IccFailed
        | Error::Quarantined
        | Error::V4l2UnsupportedOnPlatform => "backend",
        Error::Io(_) => "io",
        _ => "other",
    }
}

fn execute_selected(
    options: &Options, out: &mut dyn Write,
    default_path: Result<std::path::PathBuf, config::Error>, service: &mut ServiceFactory<'_>,
    launch: &IccLaunch<'_>, usb: &BackendDispatch<'_>, v4l2: &BackendDispatch<'_>,
) -> Result<(), Error> {
    match &options.command {
        Command::Version => {
            out.write_all(BANNER.as_bytes())?;
            return Ok(());
        }
        Command::Help => {
            out.write_all(HELP.as_bytes())?;
            return Ok(());
        }
        Command::Service {
            action,
            user,
            instance,
        } => {
            writeln!(
                out,
                "Service: {}",
                service(*user, instance.as_deref())?.manage(*action)?
            )?;
            return Ok(());
        }
        Command::Detect { action } => return detect::run(action, out),
        _ => {}
    }
    let path = options.config.clone().map_or(default_path, Ok)?;
    if options.command == Command::Setup {
        let cfg =
            config::load_or_create_single_slot(&path)?.ok_or(Error::MultiCameraUnsupported)?;
        let canonical = cfg.onvif_address.to_canonical();
        let address = if canonical.is_unspecified() {
            format!("<host>:{}", cfg.onvif_port)
        } else {
            std::net::SocketAddr::new(canonical, cfg.onvif_port).to_string()
        };
        writeln!(
            out,
            "Configuration: {}\nONVIF: http://{address}/onvif/device_service\nUsername: {}\nPassword: {}\nAdopt by the host's reachable address using these credentials.",
            path.display(),
            cfg.credentials.username.expose(),
            cfg.credentials.password.expose()
        )?;
        return Ok(());
    }
    if options.command == Command::Status {
        let process_cfg = config::ValidatedProcessConfig::load(&path)?;
        return status::query_process(&process_cfg, out);
    }
    if matches!(options.command, Command::Run | Command::Doctor) {
        let process_cfg = config::ValidatedProcessConfig::load(&path)?;
        if let Some(single) = process_cfg.single_slot() {
            let cfg = single.to_runtime_config(process_cfg.log_level());
            return execute_single_config(options, &cfg, out, launch, usb, v4l2);
        }
        if options.backend.is_some() {
            return Err(ParseError::Invalid.into());
        }
        let dispatch = tracing_dispatch(process_cfg.log_level(), options.report);
        if options.command == Command::Doctor {
            let now = crate::onvif::time::Clock::now_unix(&crate::onvif::time::SystemClock);
            let host = diagnostics::MultiDoctorHost {
                now,
                sys_root: std::path::Path::new("/sys"),
                vaapi_env: diagnostics::VaapiHostEnv::prod(),
                v4l2_supported: cfg!(target_os = "linux"),
            };
            return tracing::dispatcher::with_default(&dispatch, || {
                diagnostics::doctor_multi_slots_at(
                    process_cfg.slots(),
                    process_cfg.log_level(),
                    options,
                    host,
                    out,
                )
            });
        }
        return tracing::dispatcher::with_default(&dispatch, || {
            dispatch_multi_native(options, &process_cfg, out)
        });
    }
    if let Command::Cameras { backend, .. } = &options.command {
        return dispatch_cameras(options, *backend, &path, out, launch, usb, v4l2);
    }
    let loaded = config::ValidatedProcessConfig::load(&path)?;
    let Some(single) = loaded.single_slot() else {
        return Err(Error::MultiCameraUnsupported);
    };
    let cfg = single.to_runtime_config(loaded.log_level());
    execute_single_config(options, &cfg, out, launch, usb, v4l2)
}

fn dispatch_cameras(
    options: &Options, backend: Option<config::CameraBackend>, path: &std::path::Path,
    out: &mut dyn Write, launch: &IccLaunch<'_>, usb: &BackendDispatch<'_>,
    v4l2: &BackendDispatch<'_>,
) -> Result<(), Error> {
    let loaded = match config::ValidatedProcessConfig::load(path) {
        Ok(cfg) => cfg,
        Err(config::Error::Io(err))
            if options.config.is_none() && err.kind() == std::io::ErrorKind::NotFound =>
        {
            let cfg = Config::unconfigured(backend.unwrap_or(config::CameraBackend::Usb));
            return execute_single_config(options, &cfg, out, launch, usb, v4l2);
        }
        Err(err) => return Err(err.into()),
    };
    if let Some(single) = loaded.single_slot() {
        let cfg = single.to_runtime_config(loaded.log_level());
        return execute_single_config(options, &cfg, out, launch, usb, v4l2);
    }
    if let Some(selected) = backend {
        let mut cfg = Config::unconfigured(selected);
        loaded.log_level().clone_into(&mut cfg.log_level);
        return execute_single_config(options, &cfg, out, launch, usb, v4l2);
    }
    let has_usb = loaded
        .slots()
        .iter()
        .any(|slot| slot.camera_backend() == config::CameraBackend::Usb);
    let has_v4l2 = loaded
        .slots()
        .iter()
        .any(|slot| slot.camera_backend() == config::CameraBackend::V4l2);
    let dispatch = tracing_dispatch(loaded.log_level(), options.report);
    tracing::dispatcher::with_default(&dispatch, || {
        for (present, target, runner) in [
            (has_usb, config::CameraBackend::Usb, usb),
            (has_v4l2, config::CameraBackend::V4l2, v4l2),
        ] {
            if present {
                let mut cfg = Config::unconfigured(target);
                loaded.log_level().clone_into(&mut cfg.log_level);
                runner(options, &cfg, out)?;
            }
        }
        Ok(())
    })
}

fn tracing_dispatch(log_level: &str, report: bool) -> tracing::Dispatch {
    tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(if report {
                tracing::level_filters::LevelFilter::OFF
            } else {
                diagnostics::level(log_level).into()
            })
            .with_target(false)
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .finish(),
    )
}

fn execute_single_config(
    options: &Options, cfg: &Config, out: &mut dyn Write, launch: &IccLaunch<'_>,
    usb: &BackendDispatch<'_>, v4l2: &BackendDispatch<'_>,
) -> Result<(), Error> {
    let effective_backend = match &options.command {
        Command::Cameras { backend, .. } => backend.unwrap_or(cfg.camera_backend),
        _ => options.backend.unwrap_or(cfg.camera_backend),
    };
    if options.report {
        writeln!(out, "backend: {}", effective_backend.as_str())?;
    }
    let dispatch = tracing_dispatch(&cfg.log_level, options.report);
    tracing::dispatcher::with_default(&dispatch, || match effective_backend {
        config::CameraBackend::V4l2 => v4l2(options, cfg, out),
        config::CameraBackend::Icc if options.simulate.is_none() => {
            // Selected, never a fallback: it fails before any camera access where unsupported.
            launch(options, cfg, &dispatch, out)
        }
        config::CameraBackend::Usb | config::CameraBackend::Icc => usb(options, cfg, out),
    })
}

pub(super) trait PrepareLiveSlot<'w> {
    fn prepare<'c>(
        &mut self, id: &'c str, cfg: &'c Config,
    ) -> crate::supervisor::PreparedSlot<'c, 'w>
    where
        'w: 'c;
}

pub(super) struct NativeUsbSlot;

impl<'w> PrepareLiveSlot<'w> for NativeUsbSlot {
    fn prepare<'c>(
        &mut self, id: &'c str, cfg: &'c Config,
    ) -> crate::supervisor::PreparedSlot<'c, 'w>
    where
        'w: 'c,
    {
        let filter = native::filter_from_config(cfg);
        let source = UsbPtpSource::new(crate::transport::usb::NusbBus, filter);
        crate::supervisor::PreparedSlot::new(id, source, cfg, None)
    }
}

#[cfg(target_os = "linux")]
pub(super) struct NativeV4l2Slot;

#[cfg(target_os = "linux")]
impl<'w> PrepareLiveSlot<'w> for NativeV4l2Slot {
    fn prepare<'c>(
        &mut self, id: &'c str, cfg: &'c Config,
    ) -> crate::supervisor::PreparedSlot<'c, 'w>
    where
        'w: 'c,
    {
        let source = crate::supervisor::V4l2Source::from_config(
            crate::transport::v4l2::NativeV4l2Bus::default(),
            cfg,
        );
        crate::supervisor::PreparedSlot::new(id, source, cfg, None)
    }
}

#[cfg(target_os = "linux")]
fn dispatch_multi_native(
    options: &Options, process_cfg: &config::ValidatedProcessConfig, out: &mut dyn Write,
) -> Result<(), Error> {
    let mut prepare_usb = NativeUsbSlot;
    let mut prepare_v4l2 = NativeV4l2Slot;
    dispatch_multi_runtime(
        options,
        process_cfg,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        diagnostics::Signals::install,
        MultiRuntimeDeps {
            prepare_usb: &mut prepare_usb,
            prepare_v4l2: Some(&mut prepare_v4l2),
            interfaces: if_addrs::get_if_addrs,
        },
    )
}

#[cfg(not(target_os = "linux"))]
fn dispatch_multi_native(
    options: &Options, process_cfg: &config::ValidatedProcessConfig, out: &mut dyn Write,
) -> Result<(), Error> {
    let mut prepare_usb = NativeUsbSlot;
    dispatch_multi_runtime(
        options,
        process_cfg,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        diagnostics::Signals::install,
        MultiRuntimeDeps {
            prepare_usb: &mut prepare_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
    )
}

struct MultiRuntimeDeps<'u, 'v, 'w> {
    prepare_usb: &'u mut dyn PrepareLiveSlot<'w>,
    prepare_v4l2: Option<&'v mut dyn PrepareLiveSlot<'w>>,
    interfaces: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
}

fn dispatch_multi_runtime<'w>(
    options: &Options, process_cfg: &config::ValidatedProcessConfig, out: &mut (dyn Write + 'w),
    runtime: std::io::Result<tokio::runtime::Runtime>,
    install_signals: fn() -> std::io::Result<diagnostics::Signals>,
    deps: MultiRuntimeDeps<'_, '_, 'w>,
) -> Result<(), Error> {
    runtime?.block_on(async {
        let signals = install_signals()?;
        run_multi_slots(
            process_cfg.slots(),
            process_cfg.log_level(),
            options,
            out,
            Box::pin(signals.wait()),
            deps,
        )
        .await
    })
}

fn first_slot_error(outcomes: Vec<crate::supervisor::SlotOutcome>) -> Result<(), Error> {
    for outcome in outcomes {
        if let Some(error) = outcome.into_error() {
            return Err(error.into());
        }
    }
    Ok(())
}

type SharedDiscovery = crate::onvif::discovery::Dispatcher<
    crate::onvif::discovery::UdpTransport,
    crate::onvif::discovery::SystemEntropy,
    crate::onvif::discovery::SystemClock,
>;

fn prepare_shared_discovery(
    configs: &[Config], options: &Options,
    interfaces: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
) -> Result<
    (
        Option<SharedDiscovery>,
        Vec<Option<crate::onvif::discovery::EndpointHandle>>,
    ),
    Error,
> {
    prepare_shared_discovery_with(
        configs,
        options,
        interfaces,
        crate::onvif::discovery::UdpTransport::bind,
    )
}

fn map_dispatcher_error(error: &crate::onvif::discovery::DispatcherError) -> Error {
    let reason = match error {
        crate::onvif::discovery::DispatcherError::Config(
            crate::onvif::discovery::ConfigError::NoInterfaces
            | crate::onvif::discovery::ConfigError::TooManyInterfaces
            | crate::onvif::discovery::ConfigError::InvalidInterface(_),
        ) => return Error::Interface,
        crate::onvif::discovery::DispatcherError::NoEndpoints => "no_endpoints",
        crate::onvif::discovery::DispatcherError::TooManyEndpoints => "too_many_endpoints",
        crate::onvif::discovery::DispatcherError::DuplicateEndpoint(_) => "duplicate_endpoint",
        crate::onvif::discovery::DispatcherError::Config(
            crate::onvif::discovery::ConfigError::DescriptionTooLarge(_),
        ) => "description_too_large",
        crate::onvif::discovery::DispatcherError::Config(_) => "invalid_config",
    };
    tracing::error!(event = "discovery_config_rejected", reason);
    Error::Runtime(crate::supervisor::RunError::Discovery)
}

fn prepare_shared_discovery_with(
    configs: &[Config], options: &Options,
    interfaces: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
    bind: fn(
        &[crate::onvif::discovery::Interface],
    ) -> Result<crate::onvif::discovery::UdpTransport, crate::onvif::discovery::Error>,
) -> Result<
    (
        Option<SharedDiscovery>,
        Vec<Option<crate::onvif::discovery::EndpointHandle>>,
    ),
    Error,
> {
    if options.no_discovery {
        return Ok((None, (0..configs.len()).map(|_| None).collect()));
    }
    let mut cfgs = Vec::with_capacity(configs.len());
    for cfg in configs {
        cfgs.push(diagnostics::watched_discovery(cfg, interfaces)?);
    }
    let d_cfg = crate::onvif::discovery::DispatcherConfig::new(cfgs)
        .map_err(|error| map_dispatcher_error(&error))?;
    let mut transport = bind(d_cfg.interfaces())
        .map_err(|_| Error::Runtime(crate::supervisor::RunError::Discovery))?;
    let usable = transport.usable().to_vec();
    let d_cfg = d_cfg.serving(&mut transport, usable);
    let (dispatcher, handles) = crate::onvif::discovery::Dispatcher::new(
        d_cfg,
        crate::onvif::discovery::SystemEntropy::default(),
        transport,
        crate::onvif::discovery::SystemClock,
    );
    Ok((Some(dispatcher), handles.into_iter().map(Some).collect()))
}

fn finish_dispatcher_join(
    result: Result<Result<(), crate::onvif::discovery::Error>, tokio::task::JoinError>,
) -> Result<(), Error> {
    let mapped = result
        .map_err(|_| Error::Runtime(crate::supervisor::RunError::Worker))
        .and_then(|res| res.map_err(|_| Error::Runtime(crate::supervisor::RunError::Discovery)));
    if mapped.is_err() {
        tracing::error!(event = "discovery_failed");
    }
    mapped
}

async fn run_with_shared_discovery<'a, 'w: 'a, T, E, C>(
    prepared: Vec<crate::supervisor::PreparedSlot<'a, 'w>>,
    mut shutdown: std::pin::Pin<Box<dyn Future<Output = ()> + 'a>>, out: &'a mut (dyn Write + 'w),
    dispatcher: Option<crate::onvif::discovery::Dispatcher<T, E, C>>,
) -> Result<(), Error>
where
    T: crate::onvif::discovery::Transport + Send + 'static,
    E: crate::onvif::discovery::Entropy + Send + 'static,
    C: crate::onvif::discovery::Clock + Send + 'static,
{
    let Some(mut dispatcher) = dispatcher else {
        let outcomes = Box::pin(crate::supervisor::coordinate_slots(prepared, shutdown, out)).await;
        return first_slot_error(outcomes);
    };
    let stop_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_flag = std::sync::Arc::clone(&stop_flag);
    let (disc_done_tx, disc_done_rx) = tokio::sync::oneshot::channel::<()>();
    let mut handle = crate::spawn_blocking_in_span(move || {
        let res = dispatcher.run(&worker_flag);
        let _ = disc_done_tx.send(());
        res
    });
    let coord_shutdown: std::pin::Pin<Box<dyn Future<Output = ()> + 'a>> = Box::pin(async move {
        tokio::select! {
            () = &mut shutdown => {},
            _ = disc_done_rx => {},
        }
    });
    let outcomes = Box::pin(crate::supervisor::coordinate_slots(
        prepared,
        coord_shutdown,
        out,
    ))
    .await;
    stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let disc_res = finish_dispatcher_join((&mut handle).await);
    // Prioritize a fatal process-wide discovery failure (slots already logged via `slot_failed`).
    disc_res.and(first_slot_error(outcomes))
}

async fn run_multi_slots<'a, 'w: 'a>(
    slots: &[config::CameraSlot], log_level: &str, options: &Options,
    out: &'a mut (dyn Write + 'w), shutdown: std::pin::Pin<Box<dyn Future<Output = ()> + 'a>>,
    mut deps: MultiRuntimeDeps<'_, '_, 'w>,
) -> Result<(), Error> {
    let configs: Vec<Config> = slots
        .iter()
        .map(|slot| slot.to_runtime_config(log_level))
        .collect();
    let now = crate::onvif::time::Clock::now_unix(&crate::onvif::time::SystemClock);
    // Keep every slot's bound listener open across the full validation loop so OS-level conflicts
    // between slots fail before any camera is opened, then hand the exact sockets to the servers.
    let mut checked_listeners = Vec::with_capacity(configs.len());
    for cfg in &configs {
        checked_listeners.push(diagnostics::check_host_listeners(cfg, now)?);
    }
    let (dispatcher, discovery_handles) =
        prepare_shared_discovery(&configs, options, deps.interfaces)?;

    let mut prepared = Vec::with_capacity(slots.len());
    for (((slot, cfg), listeners), discovery_handle) in slots
        .iter()
        .zip(&configs)
        .zip(checked_listeners)
        .zip(discovery_handles)
    {
        let id = slot.id().as_str();
        let prepared_slot = match (cfg.camera_backend, options.simulate.as_deref()) {
            (config::CameraBackend::Icc, _) => return Err(Error::IccUnavailable),
            (config::CameraBackend::Usb, Some(sim_path)) => {
                let jpeg = simulator::read_jpeg(sim_path)?;
                let source = SonySource::new(simulator::Simulator::new(jpeg)?);
                crate::supervisor::PreparedSlot::new(id, source, cfg, None)
            }
            (config::CameraBackend::V4l2, Some(sim_path)) => {
                let source = v4l2::simulate_source(sim_path, cfg)?;
                crate::supervisor::PreparedSlot::new(id, source, cfg, None)
            }
            (config::CameraBackend::Usb, None) => deps.prepare_usb.prepare(id, cfg),
            (config::CameraBackend::V4l2, None) => {
                let prepare = deps
                    .prepare_v4l2
                    .as_mut()
                    .ok_or(Error::V4l2UnsupportedOnPlatform)?;
                prepare.prepare(id, cfg)
            }
        }
        .with_listeners(listeners);
        let prepared_slot = match discovery_handle {
            Some(handle) => prepared_slot.with_discovery_handle(handle),
            None => prepared_slot,
        };
        prepared.push(prepared_slot);
    }

    run_with_shared_discovery(prepared, shutdown, out, dispatcher).await
}

fn dispatch_runtime<B: crate::transport::usb::Bus + Send>(
    options: &Options, cfg: &Config, out: &mut dyn Write,
    runtime: std::io::Result<tokio::runtime::Runtime>, bus: B,
) -> Result<(), Error> {
    runtime?.block_on(async {
        if let Some(path) = &options.simulate {
            let jpeg = simulator::read_jpeg(path)?;
            let source = SonySource::new(simulator::Simulator::new(jpeg)?);
            command(source, cfg, options, out, diagnostics::Signals::install()).await
        } else {
            let filter = native::filter_from_config(cfg);
            if let Command::Cameras { .. } = options.command {
                return native::list(&bus, &filter, out);
            }
            if options.command == Command::Probe {
                native::report(&bus, out)?;
            }
            let source = UsbPtpSource::new(bus, filter);
            command(source, cfg, options, out, diagnostics::Signals::install()).await
        }
    })
}

async fn command<S: CameraSource>(
    source: S, cfg: &Config, options: &Options, out: &mut dyn Write,
    signals: std::io::Result<diagnostics::Signals>,
) -> Result<(), Error> {
    let signals = signals?;
    command_with(
        source,
        cfg,
        options,
        out,
        Box::pin(signals.wait()),
        if_addrs::get_if_addrs,
        diagnostics::VaapiHostEnv::prod(),
    )
    .await
}

#[cfg(any(feature = "macos-icc", test))]
async fn command_until<S: CameraSource>(
    source: S, cfg: &Config, options: &Options, out: &mut dyn Write,
    shutdown: std::pin::Pin<Box<dyn Future<Output = ()> + '_>>,
) -> Result<(), Error> {
    command_with(
        source,
        cfg,
        options,
        out,
        shutdown,
        if_addrs::get_if_addrs,
        diagnostics::VaapiHostEnv::prod(),
    )
    .await
}

/// [`command_until`] with host interface enumeration and VA-API environment injected for testing.
async fn command_with<S: CameraSource>(
    source: S, cfg: &Config, options: &Options, out: &mut dyn Write,
    shutdown: std::pin::Pin<Box<dyn Future<Output = ()> + '_>>,
    interfaces: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
    vaapi_env: diagnostics::VaapiHostEnv<'_>,
) -> Result<(), Error> {
    match &options.command {
        Command::Probe => diagnostics::probe_source(source, out).await,
        Command::Doctor => {
            diagnostics::check_host(
                cfg,
                crate::onvif::time::Clock::now_unix(&crate::onvif::time::SystemClock),
            )?;
            let mut first_err = None;
            diagnostics::record_preflight_error(
                diagnostics::write_vaapi_host_diagnostics(
                    &cfg.streams,
                    vaapi_env,
                    options.report,
                    out,
                ),
                &mut first_err,
            )?;
            diagnostics::record_preflight_error(
                diagnostics::write_runtime_preflights(cfg, options.report, out),
                &mut first_err,
            )?;
            if let Some(err) = first_err {
                return Err(err);
            }
            if options.report {
                return diagnostics::doctor_report_source(source, &cfg.streams, out).await;
            }
            diagnostics::doctor_source(source, &cfg.streams, out).await?;
            writeln!(
                out,
                "Clock, permissions, listener ports and camera mode are ready."
            )?;
            Ok(())
        }
        Command::Run => {
            let listeners = diagnostics::check_host_listeners(
                cfg,
                crate::onvif::time::Clock::now_unix(&crate::onvif::time::SystemClock),
            )?;
            let discovery = if options.no_discovery {
                None
            } else {
                Some(diagnostics::watched_discovery(cfg, interfaces)?)
            };
            let slot = crate::supervisor::PreparedSlot::new("default", source, cfg, discovery)
                .with_listeners(listeners);
            let outcomes = Box::pin(crate::supervisor::coordinate_slots(
                vec![slot],
                shutdown,
                out,
            ))
            .await;
            first_slot_error(outcomes)
        }
        Command::Setup
        | Command::Version
        | Command::Help
        | Command::Status
        | Command::Cameras { .. }
        | Command::Service { .. }
        | Command::Detect { .. } => Ok(()),
    }
}

#[cfg(test)]
mod setup_canonical_tests {
    use super::{Config, Options, execute};

    #[test]
    fn setup_canonicalizes_ipv4_mapped_onvif_addresses() {
        let dir = tempfile::tempdir().unwrap();
        for (file_name, raw_addr, expected_url) in [
            (
                "mapped-unspecified.toml",
                "::ffff:0.0.0.0",
                "ONVIF: http://<host>:8080/onvif/device_service",
            ),
            (
                "mapped-explicit.toml",
                "::ffff:192.0.2.10",
                "ONVIF: http://192.0.2.10:8080/onvif/device_service",
            ),
        ] {
            let path = dir.path().join(file_name);
            let mut cfg = Config::generate().unwrap();
            cfg.onvif_address = raw_addr.parse().unwrap();
            cfg.onvif_port = 8080;
            cfg.create(&path).unwrap();

            let mut out = Vec::new();
            let opts = Options::parse(["setup".into(), "--config".into(), path.into_os_string()]);
            execute(opts, &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains(expected_url), "{text}");
            assert!(!text.contains("[::ffff:"), "{text}");
        }
    }
}
