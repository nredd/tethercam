//! Configuration validation and persistence regressions.
//!
//! References:
//! - <https://toml.io/>

use super::{
    CameraBackend, CaptureMode, Config, DetectClass, DetectConfig, DetectModelFormat, Error,
    EventsConfig, MqttConfig, Secret, ShutterStreamConsent,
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
                camera_serial: Some(String::new()),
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
    config.camera_serial = Some("SYNTHETIC-SERIAL".into());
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
    config.camera_serial = Some("SYNTHETIC-SERIAL".into());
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
    cfg.mqtt.username = "tethercam-mqtt".into();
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

    for bad_threads in [0, 65] {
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

    for bad_host in ["", " 192.0.2.20", "192.0.2.20\n"] {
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
        c.mqtt.username = bad_user.into();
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
            super::is_valid_tls_server_name(case),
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
            super::is_valid_tls_server_name(case.as_str()),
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
