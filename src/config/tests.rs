//! Configuration validation and persistence regressions.
//!
//! References:
//! - <https://toml.io/>

use super::{
    CameraBackend, CameraConfig, CaptureMode, Config, DetectClass, DetectConfig, DetectModelFormat,
    Error, EventsConfig, IdleStreaming, MAX_DEVICE_NAME_LEN, MqttConfig, Secret,
    ShutterStreamConsent, SubStreamConfig, V4l2IrEmitter, V4l2PixelFormat, V4l2StreamKind,
    VideoEncoder,
};
use proptest::prelude::*;
use std::fs;
use std::path::PathBuf;

#[test]
fn credential_syntax_is_rejected_before_camera_or_listener_startup() {
    for (username, password) in [
        ("bad:name", "synthetic-password"),
        ("bad\"name", "synthetic-password"),
        ("bad\\name", "synthetic-password"),
        ("bad\nname", "synthetic-password"),
        ("synthetic-operator", "bad\npassword"),
    ] {
        let mut cfg = Config::generate().unwrap();
        cfg.credentials.username = Secret::new(username.into());
        cfg.credentials.password = Secret::new(password.into());
        let (key, value) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, "credentials");
        assert_eq!(value, "[REDACTED]");
    }
}

/// Check an error variant without introducing an unreachable `matches!` fallback per test.
pub(super) fn assert_variant(actual: &Error, expected: &Error) {
    assert_eq!(
        std::mem::discriminant(actual),
        std::mem::discriminant(expected)
    );
}

/// Extract validation details; callers still assert the exact key and value.
pub(super) fn validation(error: Error) -> (&'static str, String) {
    match error {
        Error::Validation { key, value } => (key, value),
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
#[should_panic(expected = "expected validation error")]
fn validation_assertion_rejects_other_errors() {
    validation(Error::Random);
}

#[test]
fn round_trip_and_no_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = Config::load_or_create(&path).unwrap();
    let loaded = Config::load_or_create(&path).unwrap();
    assert_eq!(original.endpoint_uuid, loaded.endpoint_uuid);
    assert!(
        original
            .credentials
            .username
            .constant_time_eq(&loaded.credentials.username)
    );
    assert!(
        original
            .credentials
            .password
            .constant_time_eq(&loaded.credentials.password)
    );
    assert!(original.create(&path).is_err());
    assert_eq!(original.streams.frame_rate, 15);
    assert_eq!(original.rtsp_port, 8554);
}

#[test]
fn redaction() {
    let secret = Secret::new("synthetic-secret".to_owned());
    assert!(!format!("{secret} {secret:?}").contains("synthetic-secret"));
    assert!(!secret.constant_time_eq(&Secret::new("different".into())));
}

#[test]
fn invalid_values() {
    let base = Config::generate().unwrap();
    let cases: Vec<(&str, Config)> = vec![
        (
            "rtsp_port",
            Config {
                rtsp_port: 0,
                ..base.clone()
            },
        ),
        (
            "onvif_port",
            Config {
                onvif_port: 0,
                ..base.clone()
            },
        ),
        (
            "device_name",
            Config {
                device_name: String::new(),
                ..base.clone()
            },
        ),
        (
            "log_level",
            Config {
                log_level: "bad".into(),
                ..base.clone()
            },
        ),
        (
            "interface",
            Config {
                interface: Some(String::new()),
                ..base.clone()
            },
        ),
        (
            "camera_serial",
            Config {
                camera_serial: Some(Secret::new(String::new())),
                ..base.clone()
            },
        ),
        (
            "endpoint_uuid",
            Config {
                endpoint_uuid: uuid::Uuid::nil(),
                ..base.clone()
            },
        ),
    ];
    for (key, config) in cases {
        assert_eq!(validation(config.validate().unwrap_err()).0, key);
    }
}

#[test]
fn invalid_streams_and_credentials() {
    let base = Config::generate().unwrap();
    let mut config = base.clone();
    config.streams.frame_rate = 0;
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "streams.frame_rate"
    );
    config = base.clone();
    config.streams.bitrate = 0;
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "streams.bitrate"
    );
    config = base.clone();
    config.streams.bitrate = crate::media::encoder::MAX_BITRATE_BPS;
    assert!(config.validate().is_ok());
    config.streams.bitrate = crate::media::encoder::MAX_BITRATE_BPS + 1;
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "streams.bitrate"
    );
    config = base.clone();
    config.streams.h264 = false;
    config.streams.mjpeg = false;
    assert_eq!(validation(config.validate().unwrap_err()).0, "streams");
    config = base.clone();
    config.credentials.username = Secret::new(String::new());
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "credentials.username"
    );
    config = base;
    config.credentials.password = Secret::new(String::new());
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "credentials.password"
    );
}

#[test]
fn unknown_key_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = Config::generate().unwrap();
    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("unknown = true\n{content}")).unwrap();
    assert_variant(
        &Config::load(&path).unwrap_err(),
        &Error::Parse(String::new()),
    );
}

#[cfg(unix)]
#[test]
fn refuses_insecure_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert_variant(&Config::load(&path).unwrap_err(), &Error::Permissions);
}

proptest! {
    #[test]
    fn arbitrary_config_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..4096)) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::generate().unwrap().create(&path).unwrap();
        fs::write(&path, bytes).unwrap();
        let _ = Config::load(&path);
    }
}

#[test]
fn full_resolution_snapshot_defaults_off_and_older_configs_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = Config::generate().unwrap();
    assert!(!config.streams.full_resolution_snapshot);
    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    let older = content
        .lines()
        .filter(|line| !line.starts_with("full_resolution_snapshot"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_ne!(older, content);
    fs::write(&path, older).unwrap();
    assert!(
        !Config::load(&path)
            .unwrap()
            .streams
            .full_resolution_snapshot
    );
}

#[test]
fn camera_backend_defaults_to_usb_and_selects_icc_only_when_named() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = Config::generate().unwrap();
    assert_eq!(config.camera_backend, CameraBackend::Usb);
    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("camera_backend = \"usb\""));
    // A config written before the key existed still loads, as USB.
    let older = content
        .lines()
        .filter(|line| !line.starts_with("camera_backend"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, &older).unwrap();
    assert_eq!(
        Config::load(&path).unwrap().camera_backend,
        CameraBackend::Usb
    );
    fs::write(
        &path,
        older.replacen('\n', "\ncamera_backend = \"icc\"\n", 1),
    )
    .unwrap();
    assert_eq!(
        Config::load(&path).unwrap().camera_backend,
        CameraBackend::Icc
    );
    // No spelling variants and no fallback value: anything else is a parse error.
    for bad in ["ICC", "auto", "libusb", ""] {
        let text = older.replacen('\n', &format!("\ncamera_backend = \"{bad}\"\n"), 1);
        fs::write(&path, text).unwrap();
        assert!(Config::load(&path).is_err(), "{bad:?}");
    }
}

#[test]
fn icc_rejects_a_usb_serial_instead_of_ignoring_it() {
    let mut config = Config::generate().unwrap();
    config.camera_serial = Some(Secret::new("SYNTHETIC-SERIAL".into()));
    assert!(config.validate().is_ok());
    config.camera_backend = CameraBackend::Icc;
    let (key, value) = validation(config.validate().unwrap_err());
    assert_eq!(key, "camera_serial");
    assert!(!value.contains("SYNTHETIC-SERIAL"));
    config.camera_serial = None;
    assert!(config.validate().is_ok());
}

#[test]
fn camera_id_is_optional_persisted_exactly_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut config = Config::generate().unwrap();
    assert!(config.camera_id.is_none());
    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(!content.contains("camera_id"));
    // A config written before the key existed still loads, with no selection.
    assert!(Config::load(&path).unwrap().camera_id.is_none());
    fs::remove_file(&path).unwrap();
    config.camera_backend = CameraBackend::Icc;
    config.camera_id = Some(Secret::new("SYNTHETIC-ID-0001".into()));
    config.create(&path).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert_eq!(
        loaded.camera_id.as_ref().unwrap().expose(),
        "SYNTHETIC-ID-0001"
    );
    // It names a private device: never formatted.
    assert!(!format!("{loaded:?}").contains("SYNTHETIC-ID-0001"));
}

#[test]
fn camera_id_is_icc_only_and_validated_without_echoing_it() {
    let mut config = Config::generate().unwrap();
    config.camera_id = Some(Secret::new("SYNTHETIC-ID-0001".into()));
    // The raw-USB backend selects by `camera_serial`: a `camera_id` is rejected, not ignored.
    let (key, value) = validation(config.validate().unwrap_err());
    assert_eq!(key, "camera_id");
    assert!(value.contains("camera_backend"), "{value}");
    assert!(!value.contains("SYNTHETIC-ID-0001"));
    config.camera_backend = CameraBackend::Icc;
    assert!(config.validate().is_ok());
    // And the reverse is still true.
    config.camera_serial = Some(Secret::new("SYNTHETIC-SERIAL".into()));
    assert_eq!(
        validation(config.validate().unwrap_err()).0,
        "camera_serial"
    );
    config.camera_serial = None;
    for bad in [
        String::new(),
        " ".into(),
        " SYNTHETIC-ID-0001".into(),
        "SYNTHETIC-ID-0001 ".into(),
        "SYNTHETIC\0ID".into(),
        "SYNTHETIC\nID".into(),
        // Format and separator characters hide or forge text in a terminal.
        "SYNTHETIC\u{202E}ID".into(),
        "SYNTHETIC\u{200B}ID".into(),
        "SYNTHETIC\u{2028}ID".into(),
        "S".repeat(1025),
    ] {
        config.camera_id = Some(Secret::new(bad.clone()));
        let error = config.validate().unwrap_err();
        let shown = format!("{error} {error:?}");
        let (key, value) = validation(error);
        assert_eq!(key, "camera_id", "{bad:?}");
        assert!(
            !value.contains("SYNTHETIC") && !shown.contains("SYNTHETIC"),
            "{shown}"
        );
    }
    config.camera_id = Some(Secret::new("S".repeat(1024)));
    assert!(config.validate().is_ok());
}

fn enabled_detect_config() -> Config {
    let mut cfg = Config::generate().unwrap();
    cfg.detect.enabled = true;
    cfg.detect.model_path = Some(PathBuf::from("/var/lib/tethercam/nanodet.onnx"));
    cfg.detect.model_sha256 = Some("0123456789abcdef".repeat(4));
    cfg
}

fn enabled_mqtt_config() -> Config {
    let mut cfg = enabled_detect_config();
    cfg.mqtt.enabled = true;
    cfg.mqtt.broker_host = "192.0.2.20".into();
    cfg.mqtt.username = Secret::new("tethercam-mqtt".into());
    cfg.mqtt.password = Secret::new("synthetic-mqtt-secret".into());
    cfg
}

#[test]
fn detect_mqtt_and_events_default_off_round_trip_and_backcompat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = Config::generate().unwrap();
    assert_eq!(config.detect, DetectConfig::default());
    assert!(!config.detect.enabled);
    assert!(!config.detect.capture_when_idle);
    assert!(!config.detect.capture_still_on_event);
    assert_eq!(config.detect.still_cooldown_secs, 60);
    assert_eq!(config.detect.sample_interval_ms, 1_000);
    assert_eq!(
        config.detect.model_format,
        DetectModelFormat::NanoDetPlus320
    );
    assert!(!config.mqtt.enabled);
    assert_eq!(config.mqtt.broker_port, 1883);
    assert_eq!(config.mqtt.topic_prefix, "tethercam");
    assert_eq!(config.mqtt.keep_alive_secs, 30);
    assert_eq!(config.mqtt.qos, 0);
    assert_eq!(config.events, EventsConfig { enabled: false });

    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("[detect]"));
    assert!(content.contains("[mqtt]"));
    assert!(content.contains("[events]"));

    // An older config.toml without [detect], [mqtt], or [events] loads unchanged with all three off.
    let legacy = content.split("[detect]").next().unwrap().to_owned();
    assert!(!legacy.contains("[mqtt]"));
    assert!(!legacy.contains("[events]"));
    fs::write(&path, &legacy).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert!(!loaded.detect.enabled);
    assert!(!loaded.mqtt.enabled);
    assert!(!loaded.events.enabled);

    // Full enabled round-trip including model format variants, classes, and redacted mqtt.password.
    for format in [
        DetectModelFormat::NanoDetPlus320,
        DetectModelFormat::NanoDetPlus416,
        DetectModelFormat::YoloxNano416,
    ] {
        let mut enabled = enabled_mqtt_config();
        enabled.detect.model_format = format;
        enabled.detect.capture_when_idle = true;
        enabled.detect.capture_still_on_event = true;
        enabled.detect.still_cooldown_secs = 10;
        enabled.mqtt.qos = 1;
        enabled.events.enabled = true;
        fs::remove_file(&path).unwrap();
        enabled.create(&path).unwrap();
        let reloaded = Config::load(&path).unwrap();
        assert_eq!(reloaded.detect, enabled.detect);
        assert_eq!(reloaded.mqtt.broker_host, "192.0.2.20");
        assert_eq!(reloaded.mqtt.qos, 1);
        assert!(
            reloaded
                .mqtt
                .password
                .constant_time_eq(&enabled.mqtt.password)
        );
        assert!(reloaded.events.enabled);
        assert!(!format!("{reloaded:?}").contains("synthetic-mqtt-secret"));
    }

    assert_eq!(
        DetectClass::Person.to_object_class(),
        crate::detect::ObjectClass::Person
    );
    assert_eq!(
        DetectClass::Vehicle.to_object_class(),
        crate::detect::ObjectClass::Vehicle
    );
    assert_eq!(
        DetectModelFormat::NanoDetPlus320.as_str(),
        "nanodet_plus_320"
    );
    assert_eq!(
        DetectModelFormat::NanoDetPlus416.as_str(),
        "nanodet_plus_416"
    );
    assert_eq!(DetectModelFormat::YoloxNano416.as_str(), "yolox_nano_416");
    #[cfg(feature = "detect-onnx")]
    {
        assert_eq!(
            DetectModelFormat::NanoDetPlus320.to_onnx_format(),
            crate::detect::ModelFormat::NanoDetPlus320
        );
        assert_eq!(
            DetectModelFormat::NanoDetPlus416.to_onnx_format(),
            crate::detect::ModelFormat::NanoDetPlus416
        );
        assert_eq!(
            DetectModelFormat::YoloxNano416.to_onnx_format(),
            crate::detect::ModelFormat::YoloxNano416
        );
    }
}

#[test]
fn detect_config_validation_rejects_invalid_fields() {
    let base = enabled_detect_config();
    assert!(base.validate().is_ok());

    let mut cases: Vec<(&str, Config)> = Vec::new();
    let mut c = base.clone();
    c.detect.model_path = None;
    cases.push(("detect.model_path", c));

    let mut c = base.clone();
    c.detect.model_path = Some(PathBuf::new());
    cases.push(("detect.model_path", c));

    let mut c = base.clone();
    c.detect.model_sha256 = None;
    cases.push(("detect.model_sha256", c));

    let mut c = base.clone();
    c.detect.model_sha256 = Some("ABCD".repeat(16));
    cases.push(("detect.model_sha256", c));

    let mut c = base.clone();
    c.detect.model_sha256 = Some("0123".into());
    cases.push(("detect.model_sha256", c));

    for bad_interval in [499, 10_001] {
        let mut c = base.clone();
        c.detect.sample_interval_ms = bad_interval;
        cases.push(("detect.sample_interval_ms", c));
    }

    for bad_threads in [0, crate::detect::MAX_ONNX_THREADS + 1] {
        let mut c = base.clone();
        c.detect.num_threads = bad_threads;
        cases.push(("detect.num_threads", c));
    }

    for bad_enter in [0.0, -0.1, 1.01, f32::NAN] {
        let mut c = base.clone();
        c.detect.enter_confidence = bad_enter;
        cases.push(("detect.enter_confidence", c));
    }

    for bad_hold in [0.0, -0.1, 0.60, f32::NAN] {
        let mut c = base.clone();
        c.detect.hold_confidence = bad_hold;
        cases.push(("detect.hold_confidence", c));
    }

    let mut c = base.clone();
    c.detect.min_consecutive_hits = 0;
    cases.push(("detect.min_consecutive_hits", c));

    for bad_idle in [499, 300_001] {
        let mut c = base.clone();
        c.detect.idle_timeout_ms = bad_idle;
        cases.push(("detect.idle_timeout_ms", c));
    }

    for bad_update in [499, 300_001] {
        let mut c = base.clone();
        c.detect.update_interval_ms = bad_update;
        cases.push(("detect.update_interval_ms", c));
    }

    for bad_iou in [-0.1, 1.1, f32::INFINITY] {
        let mut c = base.clone();
        c.detect.nms_iou_threshold = bad_iou;
        cases.push(("detect.nms_iou_threshold", c));
    }

    for bad_max in [0, 257] {
        let mut c = base.clone();
        c.detect.max_detections = bad_max;
        cases.push(("detect.max_detections", c));
    }

    let mut c = base.clone();
    c.detect.classes.clear();
    cases.push(("detect.classes", c));

    let mut c = base.clone();
    c.detect.enabled = false;
    c.detect.capture_still_on_event = true;
    cases.push(("detect.capture_still_on_event", c));

    for bad_cooldown in [0, 9, 86_401] {
        let mut c = base.clone();
        c.detect.capture_still_on_event = true;
        c.detect.still_cooldown_secs = bad_cooldown;
        cases.push(("detect.still_cooldown_secs", c));
    }

    for ok_cooldown in [10, 60, 86_400] {
        let mut c = base.clone();
        c.detect.capture_still_on_event = true;
        c.detect.still_cooldown_secs = ok_cooldown;
        assert!(c.validate().is_ok(), "cooldown {ok_cooldown} must be valid");
    }

    // Cooldown floor is only enforced when `capture_still_on_event = true`.
    let mut disabled_still = base;
    disabled_still.detect.capture_still_on_event = false;
    disabled_still.detect.still_cooldown_secs = 0;
    assert!(disabled_still.validate().is_ok());

    for (expected_key, cfg) in cases {
        let (key, _) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, expected_key);
    }
}

#[test]
fn mqtt_config_validation_rejects_invalid_fields_and_redacts_secrets() {
    let base = enabled_mqtt_config();
    assert!(base.validate().is_ok());
    assert_eq!(MqttConfig::default().broker_port, 1883);

    let mut without_detect = base.clone();
    without_detect.detect.enabled = false;
    assert_eq!(
        validation(without_detect.validate().unwrap_err()).0,
        "mqtt.enabled"
    );

    let mut long_name = base.clone();
    long_name.device_name = "a".repeat(257);
    assert_eq!(
        validation(long_name.validate().unwrap_err()).0,
        "device_name"
    );

    for ok_host in [
        "192.0.2.20",
        "2001:db8::1",
        "::ffff:192.0.2.20",
        "localhost",
        "mqtt_broker",
        "broker.example.test.",
    ] {
        let mut c = base.clone();
        c.mqtt.broker_host = ok_host.into();
        assert!(c.validate().is_ok(), "{ok_host:?}");
    }

    for bad_host in [
        "",
        " 192.0.2.20",
        "192.0.2.20\n",
        "192.0.2.20\0",
        "broker .example.test",
        "mqtt://192.0.2.20",
        "192.0.2.20:1883",
        "[2001:db8::1]",
        "bad..host",
    ] {
        let mut c = base.clone();
        c.mqtt.broker_host = bad_host.into();
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "mqtt.broker_host",
            "{bad_host:?}"
        );
    }

    let mut bad_port = base.clone();
    bad_port.mqtt.broker_port = 0;
    assert_eq!(
        validation(bad_port.validate().unwrap_err()).0,
        "mqtt.broker_port"
    );

    for bad_user in ["", "bad\0user"] {
        let mut c = base.clone();
        c.mqtt.username = Secret::new(bad_user.into());
        let (key, val) = validation(c.validate().unwrap_err());
        assert_eq!(key, "mqtt.username");
        assert_eq!(val, "[REDACTED]");
    }

    for bad_pass in ["", "bad\0pass"] {
        let mut c = base.clone();
        c.mqtt.password = Secret::new(bad_pass.into());
        let (key, val) = validation(c.validate().unwrap_err());
        assert_eq!(key, "mqtt.password");
        assert_eq!(val, "[REDACTED]");
    }

    let mut bad_prefix = base.clone();
    bad_prefix.mqtt.topic_prefix = "tethercam/#".into();
    assert_eq!(
        validation(bad_prefix.validate().unwrap_err()).0,
        "mqtt.topic_prefix"
    );

    for bad_ka in [4, 3_601] {
        let mut c = base.clone();
        c.mqtt.keep_alive_secs = bad_ka;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "mqtt.keep_alive_secs"
        );
    }

    let mut bad_qos = base;
    bad_qos.mqtt.qos = 2;
    assert_eq!(validation(bad_qos.validate().unwrap_err()).0, "mqtt.qos");
}

#[test]
fn mqtt_config_debug_redacts_username() {
    let cfg = enabled_mqtt_config();
    let shown = format!("{:?}", cfg.mqtt);
    assert!(!shown.contains("tethercam-mqtt"), "{shown}");
    assert!(!shown.contains("synthetic-mqtt-secret"), "{shown}");
    assert!(shown.contains("[REDACTED]"), "{shown}");
}

#[test]
fn mqtt_tls_config_validation_enforces_tls_invariants() {
    let base = enabled_mqtt_config();

    // TLS fields rejected when `mqtt.tls = false`.
    let mut ca_without_tls = base.clone();
    ca_without_tls.mqtt.ca_cert_path = Some(PathBuf::from("/etc/tethercam/ca.pem"));
    assert_eq!(
        validation(ca_without_tls.validate().unwrap_err()).0,
        "mqtt.ca_cert_path"
    );

    let mut sni_without_tls = base.clone();
    sni_without_tls.mqtt.server_name = Some("broker.example.test".into());
    assert_eq!(
        validation(sni_without_tls.validate().unwrap_err()).0,
        "mqtt.server_name"
    );

    // TLS enabled: valid DNS, IPv4, IPv6, trailing dot, custom CA, and server_name override.
    let mut tls_valid = base.clone();
    tls_valid.mqtt.tls = true;
    tls_valid.mqtt.broker_port = 8883;
    assert!(tls_valid.validate().is_ok());

    tls_valid.mqtt.ca_cert_path = Some(PathBuf::from("/etc/tethercam/ca.pem"));
    tls_valid.mqtt.server_name = Some("broker.example.test.".into());
    assert!(tls_valid.validate().is_ok());

    tls_valid.mqtt.server_name = Some("2001:db8::1".into());
    assert!(tls_valid.validate().is_ok());

    // Empty ca_cert_path rejected when TLS is enabled.
    let mut empty_ca = base.clone();
    empty_ca.mqtt.tls = true;
    empty_ca.mqtt.ca_cert_path = Some(PathBuf::new());
    assert_eq!(
        validation(empty_ca.validate().unwrap_err()).0,
        "mqtt.ca_cert_path"
    );

    // Invalid server_name rejected when TLS is enabled.
    for bad_sni in [
        "",
        ".",
        "..",
        " broker.example.test",
        "broker.example.test\n",
        "-bad.example.test",
        "bad-.example.test",
        "bad..example.test",
        "bad name.test",
        "broker.123",
        "broker.0x1f",
        "broker.0X",
        &"a".repeat(64),
        &format!(
            "{}.{}.{}.{}",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(62)
        ),
    ] {
        let mut c = base.clone();
        c.mqtt.tls = true;
        c.mqtt.server_name = Some(bad_sni.into());
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "mqtt.server_name",
            "{bad_sni:?}"
        );
    }

    // Invalid broker_host rejected as TLS server name when server_name is None.
    let mut bad_tls_host = base;
    bad_tls_host.mqtt.tls = true;
    bad_tls_host.mqtt.broker_host = "bad..host".into();
    assert_eq!(
        validation(bad_tls_host.validate().unwrap_err()).0,
        "mqtt.broker_host"
    );
}

#[cfg(feature = "mqtt-tls")]
#[test]
fn tls_server_name_validator_matches_rustls_pki_types() {
    let cases = [
        "",
        ".",
        "..",
        "localhost",
        "my-broker.example.test",
        "broker.example.test",
        "broker.example.test.",
        "broker.example.test..",
        "a_b.example.test",
        "123.example.test",
        "0x1g.example.test",
        "example.0x1g",
        "example.0x1f",
        "example.0X",
        "example.123",
        "123",
        "-leading.test",
        "trailing-.test",
        "bad..dots",
        "has space.test",
        "192.0.2.20",
        "127.0.0.1",
        "2001:db8::1",
        "::1",
        "[::1]",
    ];
    for case in cases {
        assert_eq!(
            super::is_valid_host_or_ip(case),
            rustls_pki_types::ServerName::try_from(case).is_ok(),
            "mismatch on {case:?}"
        );
    }
    let max_label = "a".repeat(63);
    let over_label = "a".repeat(64);
    let max_name = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    let over_name = format!("{max_name}e");
    for case in [max_label, over_label, max_name, over_name] {
        assert_eq!(
            super::is_valid_host_or_ip(case.as_str()),
            rustls_pki_types::ServerName::try_from(case.as_str()).is_ok(),
            "mismatch on len {}",
            case.len()
        );
    }
}

#[test]
fn still_stream_config_defaults_and_backward_compatibility() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let config = Config::generate().unwrap();
    assert_eq!(config.streams.capture_mode, CaptureMode::LiveView);
    assert_eq!(
        config.streams.allow_shutter_stream,
        ShutterStreamConsent::Denied
    );
    assert!(!config.streams.allow_shutter_stream.is_allowed());
    assert_eq!(config.streams.still_interval_ms, 5_000);
    assert_eq!(config.streams.still_stream_max_width, 1_920);
    assert_eq!(config.streams.still_stream_max_height, 1_080);

    config.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("capture_mode = \"live_view\""));
    assert!(content.contains("allow_shutter_stream = false"));
    // Older config files without any still-stream keys still load with defaults.
    let older = content
        .lines()
        .filter(|line| {
            !line.starts_with("capture_mode")
                && !line.starts_with("allow_shutter_stream")
                && !line.starts_with("still_interval_ms")
                && !line.starts_with("still_stream_max_width")
                && !line.starts_with("still_stream_max_height")
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, older).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.streams.capture_mode, CaptureMode::LiveView);
    assert!(!loaded.streams.allow_shutter_stream.is_allowed());
    assert_eq!(loaded.streams.still_interval_ms, 5_000);
    assert_eq!(loaded.streams.still_stream_max_width, 1_920);
    assert_eq!(loaded.streams.still_stream_max_height, 1_080);
}

#[test]
fn still_stream_validation_enforces_dual_opt_in_interval_floor_and_scale_bounds() {
    let mut cfg = Config::generate().unwrap();
    cfg.streams.capture_mode = CaptureMode::Still;

    // Dual opt-in required: actionable error naming mechanical shutter wear and Silent Shooting.
    let (key, value) = validation(cfg.validate().unwrap_err());
    assert_eq!(key, "streams.allow_shutter_stream");
    assert!(value.contains("mechanical shutter wear"), "{value}");
    assert!(value.contains("Silent Shooting"), "{value}");

    // Enabling allow_shutter_stream passes with default interval and scale bounds.
    cfg.streams.allow_shutter_stream = ShutterStreamConsent::Allowed;
    assert!(cfg.validate().is_ok());

    // Minimum interval floor (2_000 ms) and upper cap (3_600_000 ms).
    for bad_interval in [0, 1, 1_999, 3_600_001] {
        let mut c = cfg.clone();
        c.streams.still_interval_ms = bad_interval;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.still_interval_ms",
            "{bad_interval}"
        );
    }
    for ok_interval in [2_000, 5_000, 3_600_000] {
        let mut c = cfg.clone();
        c.streams.still_interval_ms = ok_interval;
        assert!(c.validate().is_ok(), "{ok_interval}");
    }

    // Scale width bounds: 320..=1920, even.
    for bad_w in [0, 318, 321, 1_919, 1_922] {
        let mut c = cfg.clone();
        c.streams.still_stream_max_width = bad_w;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.still_stream_max_width",
            "{bad_w}"
        );
    }
    // Scale height bounds: 240..=1080, even.
    for bad_h in [0, 238, 241, 1_079, 1_082] {
        let mut c = cfg.clone();
        c.streams.still_stream_max_height = bad_h;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.still_stream_max_height",
            "{bad_h}"
        );
    }
    for (w, h) in [(320, 240), (1_280, 720), (1_920, 1_080)] {
        let mut c = cfg.clone();
        c.streams.still_stream_max_width = w;
        c.streams.still_stream_max_height = h;
        assert!(c.validate().is_ok(), "{w}x{h}");
    }

    // Round-trip valid TOML with capture_mode = "still" and boolean allow_shutter_stream = true.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still.toml");
    cfg.create(&path).unwrap();
    let toml_text = fs::read_to_string(&path).unwrap();
    assert!(toml_text.contains("allow_shutter_stream = true"));
    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.streams.capture_mode, CaptureMode::Still);
    assert_eq!(
        loaded.streams.allow_shutter_stream,
        ShutterStreamConsent::Allowed
    );
    assert!(bool::from(loaded.streams.allow_shutter_stream));
    assert!(!bool::from(ShutterStreamConsent::from(false)));
}

#[test]
fn camera_section_defaults_round_trip_and_older_configs_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("camera.toml");
    let cfg = Config::generate().unwrap();
    assert_eq!(cfg.camera.stream, V4l2StreamKind::Rgb);
    assert_eq!(cfg.camera.pixel_format, V4l2PixelFormat::Auto);
    assert_eq!(cfg.camera.idle_streaming, IdleStreaming::Stop);
    assert!(cfg.camera.vendor_id_u16().is_none());
    assert!(cfg.camera.product_id_u16().is_none());
    assert!(cfg.effective_camera_serial().is_none());
    cfg.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("[camera]"), "{content}");

    // Older TOML without `[camera]` still loads with defaults.
    let without_camera: String = content
        .lines()
        .take_while(|line| *line != "[camera]")
        .chain(
            content
                .lines()
                .skip_while(|line| *line != "[camera]")
                .skip(1)
                .skip_while(|line| !line.starts_with('[')),
        )
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!without_camera.contains("[camera]"));
    fs::write(&path, without_camera).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.camera.stream, V4l2StreamKind::Rgb);
    assert!(loaded.camera.vendor_id.is_none());

    // Round-trip a full V4L2 configuration with every `[camera]` field set.
    let mut v4l2 = Config::generate().unwrap();
    v4l2.camera_backend = CameraBackend::V4l2;
    v4l2.camera = CameraConfig {
        vendor_id: Some("046d".into()),
        product_id: Some("085E".into()),
        serial: Some(Secret::new("SYNTHETIC-V4L2-SER".into())),
        usb_port: Some("2-1.3".into()),
        device_path: Some(PathBuf::from("/dev/video0")),
        stream: V4l2StreamKind::Ir,
        width: Some(1_920),
        height: Some(1_080),
        pixel_format: V4l2PixelFormat::Nv12,
        idle_streaming: IdleStreaming::KeepWarm,
        fov_degrees: Some(78),
        hdr: Some(true),
        ir_emitter: Some(V4l2IrEmitter::Auto),
    };
    assert_eq!(v4l2.camera.vendor_id_u16(), Some(0x046d));
    assert_eq!(v4l2.camera.product_id_u16(), Some(0x085e));
    assert_eq!(
        v4l2.effective_camera_serial().map(Secret::expose),
        Some("SYNTHETIC-V4L2-SER")
    );
    assert!(!format!("{v4l2:?}").contains("SYNTHETIC-V4L2-SER"));
    let v4l2_path = dir.path().join("v4l2.toml");
    v4l2.create(&v4l2_path).unwrap();
    let reloaded = Config::load(&v4l2_path).unwrap();
    assert_eq!(reloaded.camera_backend, CameraBackend::V4l2);
    assert_eq!(reloaded.camera.vendor_id_u16(), Some(0x046d));
    assert_eq!(reloaded.camera.product_id_u16(), Some(0x085e));
    assert_eq!(reloaded.camera.usb_port.as_deref(), Some("2-1.3"));
    assert_eq!(
        reloaded.camera.device_path.as_deref(),
        Some(std::path::Path::new("/dev/video0"))
    );
    assert_eq!(reloaded.camera.stream, V4l2StreamKind::Ir);
    assert_eq!(reloaded.camera.width, Some(1_920));
    assert_eq!(reloaded.camera.height, Some(1_080));
    assert_eq!(reloaded.camera.pixel_format, V4l2PixelFormat::Nv12);
    assert_eq!(reloaded.camera.idle_streaming, IdleStreaming::KeepWarm);
    assert_eq!(
        reloaded.effective_camera_serial().map(Secret::expose),
        Some("SYNTHETIC-V4L2-SER")
    );
    assert_eq!(CameraBackend::Usb.as_str(), "usb");
    assert_eq!(CameraBackend::Icc.as_str(), "icc");
    assert_eq!(CameraBackend::V4l2.as_str(), "v4l2");
    assert_eq!(
        Config::unconfigured(CameraBackend::Usb).camera_backend,
        CameraBackend::Usb
    );

    // Every pixel format variant round-trips cleanly.
    for fmt in [
        V4l2PixelFormat::Auto,
        V4l2PixelFormat::Mjpeg,
        V4l2PixelFormat::Yuyv,
        V4l2PixelFormat::Nv12,
        V4l2PixelFormat::Grey,
    ] {
        let mut c = v4l2.clone();
        c.camera.pixel_format = fmt;
        assert!(c.validate().is_ok(), "{fmt:?}");
    }
}

#[test]
fn camera_selectors_validate_and_reject_conflicts_and_icc() {
    let base = Config::generate().unwrap();

    // Shared selectors work on USB; legacy `camera_serial` works via `effective_camera_serial`.
    let mut usb = base.clone();
    usb.camera.vendor_id = Some("054c".into());
    usb.camera.product_id = Some("0c34".into());
    usb.camera.usb_port = Some("1-2.3".into());
    usb.camera_serial = Some(Secret::new("SYNTHETIC-LEGACY".into()));
    assert!(usb.validate().is_ok());
    assert_eq!(
        usb.effective_camera_serial().map(Secret::expose),
        Some("SYNTHETIC-LEGACY")
    );
    assert!(!format!("{usb:?}").contains("SYNTHETIC-LEGACY"));

    // Conflicting `camera_serial` and `camera.serial` both set fails closed.
    let mut conflict = usb.clone();
    conflict.camera.serial = Some(Secret::new("SYNTHETIC-NEW".into()));
    assert_eq!(
        validation(conflict.validate().unwrap_err()).0,
        "camera.serial"
    );

    // Invalid hex vendor/product IDs.
    for bad_hex in ["", "54c", "0x054c", "054g", " 54c", "054c1"] {
        let mut c = base.clone();
        c.camera.vendor_id = Some(bad_hex.into());
        assert!(c.camera.vendor_id_u16().is_none(), "{bad_hex:?}");
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.vendor_id",
            "{bad_hex:?}"
        );
        let mut c = base.clone();
        c.camera.product_id = Some(bad_hex.into());
        assert!(c.camera.product_id_u16().is_none(), "{bad_hex:?}");
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.product_id",
            "{bad_hex:?}"
        );
    }

    // Invalid serial values (never echoed) and invalid usb_port values.
    for bad_serial in [
        "",
        " ",
        " padded",
        "padded ",
        "bad\nserial",
        "bad\u{202E}serial",
    ] {
        let mut c = base.clone();
        c.camera.serial = Some(Secret::new(bad_serial.into()));
        let (key, value) = validation(c.validate().unwrap_err());
        assert_eq!(key, "camera.serial", "{bad_serial:?}");
        assert_eq!(value, "[REDACTED]");
    }
    for bad_port in [
        "",
        " ",
        " 2-1",
        "2-1 ",
        "2-1 2",
        "2-1\n",
        "2-1\u{202E}",
        &"1".repeat(65),
    ] {
        let mut c = base.clone();
        c.camera.usb_port = Some(bad_port.into());
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.usb_port",
            "{bad_port:?}"
        );
    }

    // ICC rejects every `[camera]` USB selector.
    let mut icc = base;
    icc.camera_backend = CameraBackend::Icc;
    for (key, mutate) in [
        (
            "camera.vendor_id",
            Box::new(|c: &mut Config| c.camera.vendor_id = Some("054c".into()))
                as Box<dyn Fn(&mut Config)>,
        ),
        (
            "camera.product_id",
            Box::new(|c: &mut Config| c.camera.product_id = Some("0c34".into())),
        ),
        (
            "camera.serial",
            Box::new(|c: &mut Config| c.camera.serial = Some(Secret::new("SER".into()))),
        ),
        (
            "camera.usb_port",
            Box::new(|c: &mut Config| c.camera.usb_port = Some("2-1".into())),
        ),
    ] {
        let mut c = icc.clone();
        mutate(&mut c);
        assert_eq!(validation(c.validate().unwrap_err()).0, key);
    }
}

#[test]
fn camera_v4l2_options_fail_closed_and_validate_bounds() {
    let base = Config::generate().unwrap();

    // Non-V4L2 backends reject every V4L2-only option.
    for backend in [CameraBackend::Usb, CameraBackend::Icc] {
        let mut b = base.clone();
        b.camera_backend = backend;
        for (key, mutate) in [
            (
                "camera.device_path",
                Box::new(|c: &mut Config| c.camera.device_path = Some(PathBuf::from("/dev/video0")))
                    as Box<dyn Fn(&mut Config)>,
            ),
            (
                "camera.stream",
                Box::new(|c: &mut Config| c.camera.stream = V4l2StreamKind::Ir),
            ),
            (
                "camera.width",
                Box::new(|c: &mut Config| c.camera.width = Some(1_280)),
            ),
            (
                "camera.height",
                Box::new(|c: &mut Config| c.camera.height = Some(720)),
            ),
            (
                "camera.pixel_format",
                Box::new(|c: &mut Config| c.camera.pixel_format = V4l2PixelFormat::Mjpeg),
            ),
            (
                "camera.idle_streaming",
                Box::new(|c: &mut Config| c.camera.idle_streaming = IdleStreaming::KeepWarm),
            ),
            (
                "camera.fov_degrees",
                Box::new(|c: &mut Config| c.camera.fov_degrees = Some(78)),
            ),
            (
                "camera.hdr",
                Box::new(|c: &mut Config| c.camera.hdr = Some(true)),
            ),
            (
                "camera.ir_emitter",
                Box::new(|c: &mut Config| c.camera.ir_emitter = Some(V4l2IrEmitter::On)),
            ),
        ] {
            let mut c = b.clone();
            mutate(&mut c);
            assert_eq!(validation(c.validate().unwrap_err()).0, key);
        }
    }

    // V4L2-specific validation: `camera_id` rejected, relative/empty `device_path` rejected,
    // `width`/`height` pairing and bounds.
    let mut v4l2 = base;
    v4l2.camera_backend = CameraBackend::V4l2;
    assert!(v4l2.validate().is_ok());

    let mut bad_id = v4l2.clone();
    bad_id.camera_id = Some(Secret::new("SYNTHETIC-ID".into()));
    let (key, value) = validation(bad_id.validate().unwrap_err());
    assert_eq!(key, "camera_id");
    assert!(value.contains("v4l2"), "{value}");

    for bad_path in ["", "dev/video0", "video0"] {
        let mut c = v4l2.clone();
        c.camera.device_path = Some(PathBuf::from(bad_path));
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.device_path",
            "{bad_path:?}"
        );
    }

    let mut only_w = v4l2.clone();
    only_w.camera.width = Some(640);
    assert_eq!(
        validation(only_w.validate().unwrap_err()).0,
        "camera.height"
    );

    let mut only_h = v4l2.clone();
    only_h.camera.height = Some(480);
    assert_eq!(validation(only_h.validate().unwrap_err()).0, "camera.width");

    for bad_w in [0, 158, 161, 8_194] {
        let mut c = v4l2.clone();
        c.camera.width = Some(bad_w);
        c.camera.height = Some(480);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.width",
            "{bad_w}"
        );
    }
    for bad_h in [0, 158, 161, 8_194] {
        let mut c = v4l2.clone();
        c.camera.width = Some(640);
        c.camera.height = Some(bad_h);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.height",
            "{bad_h}"
        );
    }
    for (w, h) in [(160, 160), (340, 340), (3_840, 2_160), (8_192, 8_192)] {
        let mut c = v4l2.clone();
        c.camera.width = Some(w);
        c.camera.height = Some(h);
        assert!(c.validate().is_ok(), "{w}x{h}");
    }
}

#[test]
fn camera_v4l2_presets_validate_and_round_trip() {
    let mut v4l2 = Config::generate().unwrap();
    v4l2.camera_backend = CameraBackend::V4l2;
    for ok_fov in [65, 78, 90] {
        let mut c = v4l2.clone();
        c.camera.fov_degrees = Some(ok_fov);
        c.camera.hdr = Some(true);
        c.camera.ir_emitter = Some(V4l2IrEmitter::Auto);
        assert!(c.validate().is_ok(), "fov {ok_fov}");
    }
    for bad_fov in [0, 60, 75, 120] {
        let mut c = v4l2.clone();
        c.camera.fov_degrees = Some(bad_fov);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "camera.fov_degrees",
            "{bad_fov}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v4l2_presets.toml");
    let mut preset_cfg = v4l2;
    preset_cfg.camera.fov_degrees = Some(78);
    preset_cfg.camera.hdr = Some(false);
    preset_cfg.camera.ir_emitter = Some(V4l2IrEmitter::Off);
    preset_cfg.create(&path).unwrap();
    let reloaded = Config::load(&path).unwrap();
    assert_eq!(reloaded.camera.fov_degrees, Some(78));
    assert_eq!(reloaded.camera.hdr, Some(false));
    assert_eq!(reloaded.camera.ir_emitter, Some(V4l2IrEmitter::Off));
}

#[test]
fn streams_max_dimensions_validate_pairing_parity_and_mjpeg_bounds() {
    let base = Config::generate().unwrap();
    assert!(base.streams.max_width.is_none());
    assert!(base.streams.max_height.is_none());

    // Pairing required.
    let mut only_w = base.clone();
    only_w.streams.max_width = Some(1_280);
    assert_eq!(
        validation(only_w.validate().unwrap_err()).0,
        "streams.max_height"
    );
    let mut only_h = base.clone();
    only_h.streams.max_height = Some(720);
    assert_eq!(
        validation(only_h.validate().unwrap_err()).0,
        "streams.max_width"
    );

    // With MJPEG enabled (default), upper bound is 2040 (RFC 2435).
    for (w, h) in [(320, 320), (1_920, 1_080), (2_040, 2_040)] {
        let mut c = base.clone();
        c.streams.max_width = Some(w);
        c.streams.max_height = Some(h);
        assert!(c.validate().is_ok(), "{w}x{h}");
    }
    for bad_w in [0, 318, 321, 2_042, 3_840] {
        let mut c = base.clone();
        c.streams.max_width = Some(bad_w);
        c.streams.max_height = Some(720);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.max_width",
            "{bad_w}"
        );
    }
    for bad_h in [0, 318, 321, 2_042, 2_160] {
        let mut c = base.clone();
        c.streams.max_width = Some(1_280);
        c.streams.max_height = Some(bad_h);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.max_height",
            "{bad_h}"
        );
    }

    // With MJPEG disabled (H.264 only), upper bound is 4096.
    let mut h264_only = base;
    h264_only.streams.mjpeg = false;
    for (w, h) in [(320, 320), (3_840, 2_160), (4_096, 4_096)] {
        let mut c = h264_only.clone();
        c.streams.max_width = Some(w);
        c.streams.max_height = Some(h);
        assert!(c.validate().is_ok(), "{w}x{h}");
    }
    for bad_w in [318, 321, 4_098] {
        let mut c = h264_only.clone();
        c.streams.max_width = Some(bad_w);
        c.streams.max_height = Some(2_160);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.max_width",
            "{bad_w}"
        );
    }
    for bad_h in [318, 321, 4_098] {
        let mut c = h264_only.clone();
        c.streams.max_width = Some(3_840);
        c.streams.max_height = Some(bad_h);
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.max_height",
            "{bad_h}"
        );
    }
}

#[test]
fn sub_stream_defaults_backcompat_round_trip_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub.toml");
    let mut cfg = Config::generate().unwrap();
    assert_eq!(cfg.streams.sub, SubStreamConfig::default());
    assert!(!cfg.streams.sub.enabled);
    assert_eq!(cfg.streams.sub.max_width, 640);
    assert_eq!(cfg.streams.sub.max_height, 480);
    assert_eq!(cfg.streams.sub.bitrate, 500_000);
    assert_eq!(cfg.streams.sub.frame_rate, 15);

    cfg.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("[streams.sub]"), "{content}");

    // Older TOML without `[streams.sub]` still loads with `sub.enabled = false` and defaults.
    let without_sub: String = content
        .lines()
        .take_while(|line| *line != "[streams.sub]")
        .chain(
            content
                .lines()
                .skip_while(|line| *line != "[streams.sub]")
                .skip(1)
                .skip_while(|line| !line.starts_with('[')),
        )
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!without_sub.contains("[streams.sub]"));
    fs::write(&path, &without_sub).unwrap();
    let loaded = Config::load(&path).unwrap();
    assert_eq!(loaded.streams.sub, SubStreamConfig::default());

    // Partial `[streams.sub]` with only `enabled = true` loads all remaining defaults.
    let partial = format!("{without_sub}\n[streams.sub]\nenabled = true\n");
    fs::write(&path, partial).unwrap();
    let loaded_partial = Config::load(&path).unwrap();
    assert!(loaded_partial.streams.sub.enabled);
    assert_eq!(loaded_partial.streams.sub.max_width, 640);
    assert_eq!(loaded_partial.streams.sub.max_height, 480);
    assert_eq!(loaded_partial.streams.sub.bitrate, 500_000);
    assert_eq!(loaded_partial.streams.sub.frame_rate, 15);

    // Unknown field inside `[streams.sub]` is rejected.
    let unknown = format!("{without_sub}\n[streams.sub]\nenabled = true\nunknown_key = 1\n");
    fs::write(&path, unknown).unwrap();
    assert_variant(
        &Config::load(&path).unwrap_err(),
        &Error::Parse(String::new()),
    );

    // Round-trip explicit custom sub-stream settings.
    cfg.streams.sub = SubStreamConfig {
        enabled: true,
        max_width: 320,
        max_height: 240,
        bitrate: 300_000,
        frame_rate: 10,
    };
    let custom_path = dir.path().join("sub_custom.toml");
    cfg.create(&custom_path).unwrap();
    let reloaded = Config::load(&custom_path).unwrap();
    assert_eq!(reloaded.streams.sub, cfg.streams.sub);

    // Fail-closed validation on frame_rate, bitrate, max_width, max_height.
    for bad_fps in [0, 121] {
        let mut c = cfg.clone();
        c.streams.sub.frame_rate = bad_fps;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.sub.frame_rate",
            "{bad_fps}"
        );
    }
    let mut zero_bitrate = cfg.clone();
    zero_bitrate.streams.sub.bitrate = 0;
    assert_eq!(
        validation(zero_bitrate.validate().unwrap_err()).0,
        "streams.sub.bitrate"
    );
    let mut max_bitrate = cfg.clone();
    max_bitrate.streams.sub.bitrate = crate::media::encoder::MAX_BITRATE_BPS;
    assert!(max_bitrate.validate().is_ok());
    max_bitrate.streams.sub.bitrate = crate::media::encoder::MAX_BITRATE_BPS + 1;
    assert_eq!(
        validation(max_bitrate.validate().unwrap_err()).0,
        "streams.sub.bitrate"
    );
    for bad_w in [0, 318, 321, 1_922] {
        let mut c = cfg.clone();
        c.streams.sub.max_width = bad_w;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.sub.max_width",
            "{bad_w}"
        );
    }
    for bad_h in [0, 238, 241, 1_082] {
        let mut c = cfg.clone();
        c.streams.sub.max_height = bad_h;
        assert_eq!(
            validation(c.validate().unwrap_err()).0,
            "streams.sub.max_height",
            "{bad_h}"
        );
    }
}

#[test]
fn video_encoder_defaults_round_trip_and_vaapi_device_validation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encoder.toml");
    let base = Config::generate().unwrap();
    assert_eq!(base.streams.encoder, VideoEncoder::Software);
    assert_eq!(base.streams.vaapi_device, None);
    base.create(&path).unwrap();
    let content = fs::read_to_string(&path).unwrap();
    assert!(content.contains("encoder = \"software\""), "{content}");

    // Older TOML without `encoder` still loads with default `software`.
    let older: String = content
        .lines()
        .filter(|line| !line.starts_with("encoder ="))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, &older).unwrap();
    assert_eq!(
        Config::load(&path).unwrap().streams.encoder,
        VideoEncoder::Software
    );

    // All four encoder values round-trip and expose canonical names.
    for (variant, expected) in [
        (VideoEncoder::Software, "software"),
        (VideoEncoder::Auto, "auto"),
        (VideoEncoder::Vaapi, "vaapi"),
        (VideoEncoder::VideoToolbox, "videotoolbox"),
    ] {
        assert_eq!(variant.as_str(), expected);
        let mut cfg = base.clone();
        cfg.streams.encoder = variant;
        if matches!(variant, VideoEncoder::Vaapi | VideoEncoder::Auto) {
            cfg.streams.vaapi_device = Some(PathBuf::from("/dev/dri/renderD128"));
        }
        let variant_path = dir.path().join(format!("encoder_{expected}.toml"));
        cfg.create(&variant_path).unwrap();
        let loaded = Config::load(&variant_path).unwrap();
        assert_eq!(loaded.streams.encoder, variant);
        assert_eq!(loaded.streams.vaapi_device, cfg.streams.vaapi_device);
    }

    // `vaapi_device` is rejected for `software` and `videotoolbox`.
    for encoder in [VideoEncoder::Software, VideoEncoder::VideoToolbox] {
        let mut cfg = base.clone();
        cfg.streams.encoder = encoder;
        cfg.streams.vaapi_device = Some(PathBuf::from("/dev/dri/renderD128"));
        assert_eq!(
            validation(cfg.validate().unwrap_err()).0,
            "streams.vaapi_device"
        );
    }

    // Relative or empty `vaapi_device` is rejected for `vaapi` and `auto`.
    for bad_path in [PathBuf::new(), PathBuf::from("dri/renderD128")] {
        for encoder in [VideoEncoder::Vaapi, VideoEncoder::Auto] {
            let mut cfg = base.clone();
            cfg.streams.encoder = encoder;
            cfg.streams.vaapi_device = Some(bad_path.clone());
            assert_eq!(
                validation(cfg.validate().unwrap_err()).0,
                "streams.vaapi_device"
            );
        }
    }

    // VA-API 3-frame HRD floor applies only to enabled H.264 main/sub streams under `vaapi`.
    let mut vaapi_main = base.clone();
    vaapi_main.streams.encoder = VideoEncoder::Vaapi;
    vaapi_main.streams.frame_rate = 30;
    vaapi_main.streams.bitrate = 9;
    assert_eq!(
        validation(vaapi_main.validate().unwrap_err()).0,
        "streams.bitrate"
    );
    vaapi_main.streams.bitrate = 10;
    assert!(vaapi_main.validate().is_ok());
    vaapi_main.streams.bitrate = 9;
    vaapi_main.streams.h264 = false;
    assert!(vaapi_main.validate().is_ok());

    let mut vaapi_sub = vaapi_main;
    vaapi_sub.streams.sub.enabled = true;
    vaapi_sub.streams.sub.frame_rate = 30;
    vaapi_sub.streams.sub.bitrate = 9;
    assert_eq!(
        validation(vaapi_sub.validate().unwrap_err()).0,
        "streams.sub.bitrate"
    );
    vaapi_sub.streams.sub.bitrate = 10;
    assert!(vaapi_sub.validate().is_ok());
    vaapi_sub.streams.sub.bitrate = 9;
    vaapi_sub.streams.sub.enabled = false;
    assert!(vaapi_sub.validate().is_ok());

    for encoder in [VideoEncoder::Software, VideoEncoder::Auto] {
        let mut cfg = base.clone();
        cfg.streams.encoder = encoder;
        cfg.streams.frame_rate = 30;
        cfg.streams.bitrate = 9;
        cfg.streams.sub.enabled = true;
        cfg.streams.sub.frame_rate = 30;
        cfg.streams.sub.bitrate = 9;
        assert!(cfg.validate().is_ok());
    }
}

#[test]
fn device_name_and_interface_reject_unprintable_and_overlong_values_without_mqtt() {
    let base = Config::generate().unwrap();
    assert!(!base.mqtt.enabled);

    let mut max_ok = base.clone();
    max_ok.device_name = "a".repeat(MAX_DEVICE_NAME_LEN);
    max_ok.interface = Some("eth0".into());
    assert!(max_ok.validate().is_ok());

    for too_long in [
        "a".repeat(MAX_DEVICE_NAME_LEN + 1),
        " ".repeat(MAX_DEVICE_NAME_LEN + 1),
    ] {
        let mut cfg = base.clone();
        cfg.device_name = too_long;
        let (key, val) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, "device_name");
        assert_eq!(val, "exceeds 256 bytes");
    }

    for bad_name in ["cam\0", "cam\x1f", "cam\n", "\n", "\u{2028}"] {
        let mut cfg = base.clone();
        cfg.device_name = bad_name.into();
        let (key, val) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, "device_name", "{bad_name:?}");
        assert_eq!(val, "contains unprintable characters", "{bad_name:?}");
    }

    for bad_iface in ["eth0\0", "eth0\x1f", "eth0\n", "\n", "\u{2028}"] {
        let mut cfg = base.clone();
        cfg.interface = Some(bad_iface.into());
        let (key, val) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, "interface", "{bad_iface:?}");
        assert_eq!(val, "contains unprintable characters", "{bad_iface:?}");
    }
}
