//! Logical camera slot, legacy conflict, listener overlap, and redaction tests.
//!
//! References:
//! - `docs/architecture.md`, configuration and security model
//! - <https://toml.io/>

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use proptest::prelude::*;
use uuid::Uuid;

use super::slots::{ListenerEndpoint, ProcessConfigInput, SlotId, SlotInput};
use super::tests::{assert_variant, validation};
use super::{
    CameraBackend, CameraConfig, Config, Credentials, DetectConfig, Error, EventsConfig,
    IdleStreaming, MqttConfig, Secret, Streams, V4l2PixelFormat, V4l2StreamKind,
};

fn synthetic_uuid(byte: u8) -> Uuid {
    Uuid::from_bytes([
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x47, byte, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        byte,
    ])
}

fn slot_input(id: &str, uuid_byte: u8, rtsp_port: u16, onvif_port: u16) -> SlotInput {
    SlotInput {
        id: id.into(),
        rtsp_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        rtsp_port,
        onvif_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        onvif_port,
        interface: None,
        camera_backend: CameraBackend::Usb,
        camera_id: None,
        camera: CameraConfig::default(),
        device_name: format!("cam-{id}"),
        endpoint_uuid: synthetic_uuid(uuid_byte),
        streams: Streams::default(),
        credentials: Credentials {
            username: Secret::new(format!("user-{id}")),
            password: Secret::new(format!("pass-{id}-secret")),
        },
        detect: DetectConfig::default(),
        mqtt: MqttConfig::default(),
        events: EventsConfig::default(),
    }
}

fn empty_process_input() -> ProcessConfigInput {
    ProcessConfigInput {
        log_level: "info".into(),
        rtsp_address: None,
        rtsp_port: None,
        onvif_address: None,
        onvif_port: None,
        interface: None,
        camera_backend: None,
        camera_serial: None,
        camera_id: None,
        camera: None,
        device_name: None,
        endpoint_uuid: None,
        streams: None,
        credentials: None,
        detect: None,
        mqtt: None,
        events: None,
        cameras: None,
    }
}

fn valid_slot_toml(id: &str, uuid_byte: u8, rtsp_port: u16, onvif_port: u16) -> String {
    let uuid = synthetic_uuid(uuid_byte);
    format!(
        "[[cameras]]\n\
         id = \"{id}\"\n\
         rtsp_port = {rtsp_port}\n\
         onvif_port = {onvif_port}\n\
         device_name = \"cam-{id}\"\n\
         endpoint_uuid = \"{uuid}\"\n\
         [cameras.credentials]\n\
         username = \"user-{id}\"\n\
         password = \"pass-{id}-secret\"\n"
    )
}

#[test]
fn user_facing_config_load_still_rejects_unwired_cameras_syntax() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let existing = std::fs::read_to_string(&path).unwrap();
    let with_cameras = format!("{existing}\n{}", valid_slot_toml("cam-a", 1, 8556, 8082));
    std::fs::write(&path, with_cameras).unwrap();
    let err = Config::load(&path).unwrap_err();
    assert_variant(&err, &Error::Parse(String::new()));
    assert!(err.to_string().contains("cameras"), "{err}");
}

type MissingFieldCase = (&'static str, fn(&mut ProcessConfigInput));

#[test]
fn legacy_single_camera_config_resolves_to_one_slot_preserving_identity_and_credentials() {
    let mut cfg = Config::generate().unwrap();
    cfg.interface = Some("eth0".into());
    cfg.camera.vendor_id = Some("054c".into());
    cfg.camera.product_id = Some("0c34".into());
    cfg.camera.usb_port = Some("2-1".into());
    cfg.camera_serial = Some(Secret::new("SYNTHETIC-LEGACY-SERIAL".into()));

    let resolved = cfg.resolve_slots().unwrap();
    assert_eq!(resolved.log_level(), "info");
    assert_eq!(resolved.slots().len(), 1);
    assert!(resolved.slot("missing").is_none());

    let slot = resolved.slot("default").unwrap();
    assert_eq!(slot.id(), &SlotId::legacy_default());
    assert_eq!(slot.id().as_str(), "default");
    assert_eq!(slot.id().to_string(), "default");
    assert_eq!(slot.endpoint_uuid(), cfg.endpoint_uuid);
    assert_eq!(slot.listeners().rtsp.address, cfg.rtsp_address);
    assert_eq!(slot.listeners().rtsp.port, cfg.rtsp_port);
    assert_eq!(slot.listeners().onvif.address, cfg.onvif_address);
    assert_eq!(slot.listeners().onvif.port, cfg.onvif_port);
    assert_eq!(slot.interface(), Some("eth0"));
    assert_eq!(slot.camera_backend(), CameraBackend::Usb);
    assert_eq!(
        slot.effective_camera_serial().map(Secret::expose),
        Some("SYNTHETIC-LEGACY-SERIAL")
    );
    assert!(slot.camera_id().is_none());
    assert_eq!(slot.camera().vendor_id_u16(), Some(0x054c));
    assert_eq!(slot.device_name(), cfg.device_name);
    assert_eq!(slot.streams().frame_rate, cfg.streams.frame_rate);
    assert!(
        slot.credentials()
            .username
            .constant_time_eq(&cfg.credentials.username)
    );
    assert!(
        slot.credentials()
            .password
            .constant_time_eq(&cfg.credentials.password)
    );
    assert_eq!(slot.detect(), &cfg.detect);
    assert!(!slot.mqtt().enabled);
    assert_eq!(slot.events(), cfg.events);

    // Equivalent ProcessConfigInput without `cameras` preserves legacy single-camera behavior.
    let mut legacy_input = empty_process_input();
    legacy_input.rtsp_address = Some(cfg.rtsp_address);
    legacy_input.rtsp_port = Some(cfg.rtsp_port);
    legacy_input.onvif_address = Some(cfg.onvif_address);
    legacy_input.onvif_port = Some(cfg.onvif_port);
    legacy_input.interface.clone_from(&cfg.interface);
    legacy_input.camera_backend = Some(cfg.camera_backend);
    legacy_input.camera_serial.clone_from(&cfg.camera_serial);
    legacy_input.camera = Some(cfg.camera.clone());
    legacy_input.device_name = Some(cfg.device_name.clone());
    legacy_input.endpoint_uuid = Some(cfg.endpoint_uuid);
    legacy_input.streams = Some(cfg.streams.clone());
    legacy_input.credentials = Some(cfg.credentials.clone());
    let from_input = legacy_input.validate().unwrap();
    assert_eq!(from_input.slots().len(), 1);
    assert_eq!(from_input.slots()[0].endpoint_uuid(), cfg.endpoint_uuid);
    assert_eq!(
        from_input.slots()[0]
            .effective_camera_serial()
            .map(Secret::expose),
        Some("SYNTHETIC-LEGACY-SERIAL")
    );

    // Missing required legacy fields when `cameras` is absent fail cleanly.
    let missing_fields: [MissingFieldCase; 8] = [
        ("rtsp_address", |c| c.rtsp_address = None),
        ("rtsp_port", |c| c.rtsp_port = None),
        ("onvif_address", |c| c.onvif_address = None),
        ("onvif_port", |c| c.onvif_port = None),
        ("device_name", |c| c.device_name = None),
        ("endpoint_uuid", |c| c.endpoint_uuid = None),
        ("streams", |c| c.streams = None),
        ("credentials", |c| c.credentials = None),
    ];
    for (expected_key, clear) in missing_fields {
        let mut incomplete = legacy_input.clone();
        clear(&mut incomplete);
        let (key, value) = validation(incomplete.validate().unwrap_err());
        assert_eq!(key, expected_key);
        assert!(value.contains("missing"), "{expected_key}: {value}");
    }

    // Invalid legacy single-camera `Config` fails closed through `resolve_slots`.
    let mut bad_cfg = cfg;
    bad_cfg.rtsp_port = 0;
    assert_eq!(
        validation(bad_cfg.resolve_slots().unwrap_err()).0,
        "rtsp_port"
    );
}

type LegacyConflictCase = (
    &'static str,
    fn(&mut ProcessConfigInput, &Config),
    Option<String>,
);

#[test]
fn conflicting_legacy_and_multi_camera_inputs_are_rejected_without_guessing() {
    let valid_cfg = Config::generate().unwrap();
    let mut base_multi = empty_process_input();
    base_multi.cameras = Some(vec![slot_input("cam-a", 1, 8554, 8080)]);
    assert!(base_multi.validate().is_ok());

    let cases: Vec<LegacyConflictCase> = vec![
        (
            "rtsp_address",
            |c, g| c.rtsp_address = Some(g.rtsp_address),
            None,
        ),
        ("rtsp_port", |c, _| c.rtsp_port = Some(8554), None),
        (
            "onvif_address",
            |c, g| c.onvif_address = Some(g.onvif_address),
            None,
        ),
        ("onvif_port", |c, _| c.onvif_port = Some(8080), None),
        ("interface", |c, _| c.interface = Some("eth0".into()), None),
        (
            "camera_backend",
            |c, _| c.camera_backend = Some(CameraBackend::V4l2),
            None,
        ),
        (
            "camera_serial",
            |c, _| c.camera_serial = Some(Secret::new("SYNTH-LEGACY-SECRET".into())),
            Some("SYNTH-LEGACY-SECRET".into()),
        ),
        (
            "camera_id",
            |c, _| c.camera_id = Some(Secret::new("SYNTH-LEGACY-ICC-ID".into())),
            Some("SYNTH-LEGACY-ICC-ID".into()),
        ),
        (
            "camera",
            |c, _| {
                c.camera = Some(CameraConfig {
                    vendor_id: Some("054c".into()),
                    serial: Some(Secret::new("SYNTH-CAM-SER".into())),
                    ..CameraConfig::default()
                });
            },
            Some("SYNTH-CAM-SER".into()),
        ),
        (
            "device_name",
            |c, _| c.device_name = Some("legacy-name".into()),
            None,
        ),
        (
            "endpoint_uuid",
            |c, _| c.endpoint_uuid = Some(synthetic_uuid(99)),
            None,
        ),
        ("streams", |c, _| c.streams = Some(Streams::default()), None),
        (
            "credentials",
            |c, g| c.credentials = Some(g.credentials.clone()),
            Some(valid_cfg.credentials.password.expose().to_owned()),
        ),
        (
            "detect",
            |c, _| c.detect = Some(DetectConfig::default()),
            None,
        ),
        ("mqtt", |c, _| c.mqtt = Some(MqttConfig::default()), None),
        (
            "events",
            |c, _| c.events = Some(EventsConfig { enabled: true }),
            None,
        ),
    ];

    for (expected_key, mutate, secret_needle) in cases {
        let mut mixed = base_multi.clone();
        mutate(&mut mixed, &valid_cfg);
        let err = mixed.validate().unwrap_err();
        let shown = format!("{err} {err:?}");
        if let Some(needle) = secret_needle {
            assert!(!shown.contains(&needle), "{expected_key}: {shown}");
        }
        let (key, value) = validation(err);
        assert_eq!(key, expected_key);
        assert!(value.contains("cannot be combined"), "{value}");
    }
}

#[test]
fn empty_cameras_and_mixed_toml_are_rejected() {
    let mut empty_slots = empty_process_input();
    empty_slots.cameras = Some(Vec::new());
    assert_eq!(validation(empty_slots.validate().unwrap_err()).0, "cameras");

    let mixed_toml = format!(
        "camera_serial = \"SYNTH-SECRET-MIX\"\n{}",
        valid_slot_toml("cam-a", 1, 8554, 8080)
    );
    let err = ProcessConfigInput::parse_toml(&mixed_toml).unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("SYNTH-SECRET-MIX"), "{shown}");
    assert_eq!(validation(err).0, "camera_serial");
}

#[test]
fn valid_multi_camera_slots_across_backends_and_addresses_succeed() {
    let mut sony = slot_input("sony_a7", 1, 8554, 8080);
    sony.interface = Some("eth0".into());
    sony.camera.vendor_id = Some("054c".into());
    sony.camera.product_id = Some("0c34".into());
    sony.camera.usb_port = Some("1-2.1".into());
    sony.camera.serial = Some(Secret::new("SYNTH-SONY-SER".into()));

    let mut brio = slot_input("Brio-Desk", 2, 8554, 8080);
    brio.rtsp_address = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    brio.onvif_address = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    brio.camera_backend = CameraBackend::V4l2;
    brio.camera.device_path = Some(PathBuf::from("/dev/video0"));
    brio.camera.stream = V4l2StreamKind::Rgb;
    brio.camera.width = Some(1_280);
    brio.camera.height = Some(720);
    brio.camera.pixel_format = V4l2PixelFormat::Mjpeg;
    brio.camera.idle_streaming = IdleStreaming::KeepWarm;
    brio.events = EventsConfig { enabled: true };

    let mut icc = slot_input("icc-cam", 3, 8554, 8080);
    icc.rtsp_address = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    icc.onvif_address = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
    icc.onvif_port = 8082;
    icc.camera_backend = CameraBackend::Icc;
    icc.camera_id = Some(Secret::new("SYNTH-ICC-ID-0001".into()));

    // Wait: `sony` uses 0.0.0.0:8554/8080 which overlaps `brio`'s 192.0.2.10:8554/8080 in IPv4,
    // so give `sony` a specific IPv4 192.0.2.11 to test distinct IPv4s sharing ports 8554/8080!
    sony.rtsp_address = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11));
    sony.onvif_address = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11));

    let mut input = empty_process_input();
    input.log_level = "debug".into();
    input.cameras = Some(vec![sony, brio, icc]);

    let validated = input.validate().unwrap();
    assert_eq!(validated.log_level(), "debug");
    assert_eq!(validated.slots().len(), 3);
    let sony_slot = validated.slot("sony_a7").unwrap();
    assert_eq!(
        sony_slot.effective_camera_serial().map(Secret::expose),
        Some("SYNTH-SONY-SER")
    );
    assert_eq!(
        validated.slot("Brio-Desk").unwrap().camera_backend(),
        CameraBackend::V4l2
    );
    assert_eq!(
        validated
            .slot("icc-cam")
            .unwrap()
            .camera_id()
            .map(Secret::expose),
        Some("SYNTH-ICC-ID-0001")
    );

    // Valid multi-slot TOML round-trips cleanly.
    let toml = format!(
        "log_level = \"warn\"\n{}{}",
        valid_slot_toml("cam-1", 10, 8554, 8080),
        valid_slot_toml("cam-2", 11, 8556, 8082),
    );
    let parsed = ProcessConfigInput::parse_toml(&toml).unwrap();
    assert_eq!(parsed.log_level(), "warn");
    assert_eq!(parsed.slots().len(), 2);
}

#[test]
fn slot_identifiers_and_endpoint_uuids_validate_and_reject_duplicates() {
    for valid in ["a", "cam-1", "cam_02", "A9-b_c", &"x".repeat(64)] {
        assert_eq!(SlotId::parse(valid).unwrap().as_str(), valid);
    }
    for bad in [
        "",
        "-cam",
        "_cam",
        "cam 1",
        "cam/1",
        "cam.1",
        "cam+1",
        "cam#1",
        "cam\n",
        "cam\u{202E}",
        &"x".repeat(65),
    ] {
        let mut input = empty_process_input();
        input.cameras = Some(vec![slot_input(bad, 1, 8554, 8080)]);
        assert_eq!(
            validation(input.validate().unwrap_err()).0,
            "cameras.id",
            "{bad:?}"
        );
    }

    // Duplicate slot identifier rejected.
    let mut dup_id = empty_process_input();
    dup_id.cameras = Some(vec![
        slot_input("cam-a", 1, 8554, 8080),
        slot_input("cam-a", 2, 8556, 8082),
    ]);
    let (key, value) = validation(dup_id.validate().unwrap_err());
    assert_eq!(key, "cameras.id");
    assert!(value.contains("duplicate"), "{value}");
    assert!(value.contains("cam-a"), "{value}");

    // Nil endpoint_uuid rejected.
    let mut nil_uuid = empty_process_input();
    let mut s = slot_input("cam-a", 1, 8554, 8080);
    s.endpoint_uuid = Uuid::nil();
    nil_uuid.cameras = Some(vec![s]);
    let (key, value) = validation(nil_uuid.validate().unwrap_err());
    assert_eq!(key, "endpoint_uuid");
    assert!(value.contains("slot 'cam-a'"), "{value}");

    // Duplicate endpoint_uuid rejected.
    let mut dup_uuid = empty_process_input();
    dup_uuid.cameras = Some(vec![
        slot_input("cam-a", 7, 8554, 8080),
        slot_input("cam-b", 7, 8556, 8082),
    ]);
    let (key, value) = validation(dup_uuid.validate().unwrap_err());
    assert_eq!(key, "cameras.endpoint_uuid");
    assert!(
        value.contains("cam-a") && value.contains("cam-b"),
        "{value}"
    );
}

#[test]
fn listener_ports_and_cross_slot_overlaps_are_rejected_before_startup() {
    // Port 0 rejected per slot.
    let mut zero_rtsp = empty_process_input();
    zero_rtsp.cameras = Some(vec![slot_input("cam-a", 1, 0, 8080)]);
    assert_eq!(
        validation(zero_rtsp.validate().unwrap_err()).0,
        "cameras.rtsp_port"
    );

    let mut zero_onvif = empty_process_input();
    zero_onvif.cameras = Some(vec![slot_input("cam-a", 1, 8554, 0)]);
    assert_eq!(
        validation(zero_onvif.validate().unwrap_err()).0,
        "cameras.onvif_port"
    );

    // Intra-slot RTSP/ONVIF overlap rejected.
    let mut intra = empty_process_input();
    intra.cameras = Some(vec![slot_input("cam-a", 1, 8554, 8554)]);
    let (key, value) = validation(intra.validate().unwrap_err());
    assert_eq!(key, "cameras.listeners");
    assert!(value.contains("cam-a"), "{value}");

    // Cross-slot overlaps: identical IP:port and wildcard overlaps on rtsp/onvif pairs.
    let v4_a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    let v4_wild = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let v6_a = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let v6_wild = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

    for (a_rtsp, a_onvif, b_rtsp, b_onvif) in [
        // Same RTSP port on 0.0.0.0
        (
            (v4_wild, 8554),
            (v4_wild, 8080),
            (v4_wild, 8554),
            (v4_wild, 8082),
        ),
        // Same ONVIF port on 0.0.0.0
        (
            (v4_wild, 8554),
            (v4_wild, 8080),
            (v4_wild, 8556),
            (v4_wild, 8080),
        ),
        // Cross RTSP vs ONVIF same IP:port
        ((v4_a, 8554), (v4_a, 8080), (v4_a, 8556), (v4_a, 8554)),
        // Wildcard 0.0.0.0 overlaps specific IPv4 in both orders
        ((v4_wild, 8554), (v4_wild, 8080), (v4_a, 8554), (v4_a, 8082)),
        ((v4_a, 8554), (v4_a, 8080), (v4_wild, 8556), (v4_wild, 8554)),
        // Wildcard :: overlaps specific IPv6
        ((v6_wild, 8554), (v6_wild, 8080), (v6_a, 8556), (v6_a, 8554)),
    ] {
        let mut s1 = slot_input("cam-1", 1, a_rtsp.1, a_onvif.1);
        s1.rtsp_address = a_rtsp.0;
        s1.onvif_address = a_onvif.0;
        let mut s2 = slot_input("cam-2", 2, b_rtsp.1, b_onvif.1);
        s2.rtsp_address = b_rtsp.0;
        s2.onvif_address = b_onvif.0;
        let mut cfg = empty_process_input();
        cfg.cameras = Some(vec![s1, s2]);
        let (key, value) = validation(cfg.validate().unwrap_err());
        assert_eq!(key, "cameras.listeners");
        assert!(
            value.contains("cam-1") && value.contains("cam-2"),
            "{value}"
        );
    }

    // Direct ListenerEndpoint::overlaps checks.
    assert!(ListenerEndpoint::new(v4_a, 8554).overlaps(ListenerEndpoint::new(v4_wild, 8554)));
    assert!(!ListenerEndpoint::new(v4_wild, 8554).overlaps(ListenerEndpoint::new(v6_wild, 8554)));

    // Invalid log_level rejected before slot resolution.
    let mut bad_log = empty_process_input();
    bad_log.log_level = "verbose".into();
    bad_log.cameras = Some(vec![slot_input("cam-a", 1, 8554, 8080)]);
    assert_eq!(validation(bad_log.validate().unwrap_err()).0, "log_level");
}

#[test]
fn selectors_and_credentials_stay_out_of_slot_debug_diagnostics() {
    let mut s = slot_input("cam-secret", 1, 8554, 8080);
    s.camera_backend = CameraBackend::V4l2;
    s.camera.vendor_id = Some("046d".into());
    s.camera.product_id = Some("085e".into());
    s.camera.usb_port = Some("2-1.4".into());
    s.camera.device_path = Some(PathBuf::from("/dev/video9"));
    s.camera.serial = Some(Secret::new("SYNTH-SECRET-SERIAL".into()));
    s.mqtt.enabled = true;
    s.detect.enabled = true;
    s.detect.model_path = Some(PathBuf::from("/var/lib/tethercam/model.onnx"));
    s.detect.model_sha256 = Some("0123456789abcdef".repeat(4));
    s.mqtt.broker_host = "192.0.2.25".into();
    s.mqtt.username = "SYNTH-MQTT-USER".into();
    s.mqtt.password = Secret::new("SYNTH-MQTT-PASS".into());

    let mut input = empty_process_input();
    input.mqtt = Some(s.mqtt.clone());
    let input_with_mqtt_debug = format!("{input:?}");
    input.mqtt = None;
    input.cameras = Some(vec![s.clone()]);
    let validated = input.validate().unwrap();
    let slot = validated.slot("cam-secret").unwrap();

    let debug_dump = format!("{s:?} {input:?} {input_with_mqtt_debug} {validated:?} {slot:?}");
    for sensitive in [
        "046d",
        "085e",
        "2-1.4",
        "/dev/video9",
        "SYNTH-SECRET-SERIAL",
        "user-cam-secret",
        "pass-cam-secret-secret",
        "SYNTH-MQTT-USER",
        "SYNTH-MQTT-PASS",
    ] {
        assert!(
            !debug_dump.contains(sensitive),
            "leaked {sensitive}: {debug_dump}"
        );
    }

    // Invalid selectors and credentials in a slot never echo raw values in validation errors.
    let mut bad_hex = slot_input("cam-hex", 2, 8554, 8080);
    bad_hex.camera.vendor_id = Some("zzzz".into());
    let mut cfg = empty_process_input();
    cfg.cameras = Some(vec![bad_hex]);
    let err = cfg.validate().unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("zzzz"), "{shown}");
    assert_eq!(validation(err).0, "camera.vendor_id");
}

#[test]
fn slot_toml_parse_errors_redact_secrets_and_selectors() {
    assert!(ProcessConfigInput::parse_toml("not = [valid toml").is_err());

    let base_toml = valid_slot_toml("cam-a", 1, 8554, 8080);
    let parse_cases: Vec<(&str, String, &str)> = vec![
        (
            "cameras-scalar",
            "cameras = \"SYNTH-RAW-CAMERAS\"\n".into(),
            "SYNTH-RAW-CAMERAS",
        ),
        (
            "slot-scalar",
            "cameras = [\"SYNTH-RAW-SLOT\"]\n".into(),
            "SYNTH-RAW-SLOT",
        ),
        (
            "slot-missing-field",
            base_toml
                .lines()
                .filter(|line| !line.starts_with("endpoint_uuid"))
                .collect::<Vec<_>>()
                .join("\n"),
            "pass-cam-a-secret",
        ),
        (
            "slot-unknown-key",
            base_toml.replacen("rtsp_port", "SYNTH_UNKNOWN_KEY = 1\nrtsp_port", 1),
            "SYNTH_UNKNOWN_KEY",
        ),
        (
            "slot-credentials-unknown",
            base_toml.replacen(
                "[cameras.credentials]",
                "[cameras.credentials]\nSYNTH_CRED_TYPO = 1",
                1,
            ),
            "SYNTH_CRED_TYPO",
        ),
        (
            "slot-credentials-type",
            base_toml.replacen(
                "password = \"pass-cam-a-secret\"",
                "password = [\"SYNTH-BAD-PASS\"]",
                1,
            ),
            "SYNTH-BAD-PASS",
        ),
        (
            "slot-camera-id-type",
            format!("{base_toml}camera_id = [\"SYNTH-BAD-ID\"]\n"),
            "SYNTH-BAD-ID",
        ),
        (
            "slot-camera-serial-type",
            format!("{base_toml}[cameras.camera]\nserial = [\"SYNTH-BAD-SER\"]\n"),
            "SYNTH-BAD-SER",
        ),
        (
            "slot-camera-unknown",
            format!("{base_toml}[cameras.camera]\nSYNTH_CAM_TYPO = true\n"),
            "SYNTH_CAM_TYPO",
        ),
        (
            "slot-mqtt-unknown",
            format!("{base_toml}[cameras.mqtt]\nSYNTH_MQTT_TYPO = true\n"),
            "SYNTH_MQTT_TYPO",
        ),
        (
            "slot-mqtt-pass-type",
            format!("{base_toml}[cameras.mqtt]\npassword = [\"SYNTH-MQTT-BAD\"]\n"),
            "SYNTH-MQTT-BAD",
        ),
        (
            "slot-port-type",
            base_toml.replacen("rtsp_port = 8554", "rtsp_port = \"bad-port\"", 1),
            "pass-cam-a-secret",
        ),
    ];

    for (label, toml, forbidden) in parse_cases {
        let err = ProcessConfigInput::parse_toml(&toml).unwrap_err();
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(forbidden), "{label}: {shown}");
    }
}

proptest! {
    #[test]
    fn arbitrary_process_config_toml_never_panics(input in ".*") {
        let _ = ProcessConfigInput::parse_toml(&input);
    }
}
