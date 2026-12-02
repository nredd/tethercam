//! Configuration diagnostics and secret-redaction regressions.
//!
//! References:
//! - <https://toml.io/>

use super::tests::assert_variant;
use super::{Config, Error, resolve_path};
use std::fs;

#[test]
fn path_resolution_isolated_from_environment() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let xdg = dir.path().join("xdg");
    assert_eq!(
        resolve_path(Some(home.clone()), Some(xdg.clone()), false).unwrap(),
        xdg.join("tethercam/config.toml")
    );
    assert_eq!(
        resolve_path(Some(home.clone()), Some("relative".into()), false).unwrap(),
        home.join(".config/tethercam/config.toml")
    );
    assert_eq!(
        resolve_path(Some(home.clone()), None, true).unwrap(),
        home.join("Library/Application Support/tethercam/config.toml")
    );
    assert!(resolve_path(None, None, false).is_err());
}

#[test]
fn nested_unknown_keys_and_secret_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let original = fs::read_to_string(&path).unwrap();
    let nested = original.replace("[streams]", "[streams]\nunexpected = true");
    fs::write(&path, nested).unwrap();
    assert_variant(
        &Config::load(&path).unwrap_err(),
        &Error::Parse(String::new()),
    );
    let malformed = original.replace(
        "[credentials]",
        "[credentials]\nunexpected = \"synthetic-secret\"",
    );
    fs::write(&path, malformed).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("synthetic-secret"));
}

#[test]
fn bad_address_names_key_and_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let contents = fs::read_to_string(&path)
        .unwrap()
        .replace("rtsp_address = \"0.0.0.0\"", "rtsp_address = \"not-an-ip\"");
    fs::write(&path, contents).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert_variant(&error, &Error::Parse(String::new()));
    let error = error.to_string();
    assert!(error.contains("rtsp_address"), "{error}");
    assert!(error.contains("not-an-ip"), "{error}");
}

#[test]
fn bad_port_names_key_and_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let contents = fs::read_to_string(&path)
        .unwrap()
        .replace("rtsp_port = 8554", "rtsp_port = 999999");
    fs::write(&path, contents).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert_variant(&error, &Error::Parse(String::new()));
    let error = error.to_string();
    assert!(error.contains("rtsp_port"), "{error}");
    assert!(error.contains("999999"), "{error}");
}

#[test]
fn structural_errors_name_the_key_without_leaking_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let original = fs::read_to_string(&path).unwrap();

    // Unknown key at the root: the message names it.
    fs::write(&path, format!("mystery_key = true\n{original}")).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert!(error.to_string().contains("mystery_key"), "{error}");

    // Missing required key under `credentials`: the message names it.
    let without_password = original
        .lines()
        .filter(|line| !line.trim_start().starts_with("password"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_ne!(without_password, original);
    fs::write(&path, without_password).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert!(error.to_string().contains("password"), "{error}");

    // Unknown key under `credentials`: reported, but what the user typed is not echoed.
    let misplaced = original.replace("[credentials]", "[credentials]\nsynthetic-secret = true");
    assert_ne!(misplaced, original);
    fs::write(&path, misplaced).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("unknown key"), "{shown}");
    assert!(!shown.contains("synthetic-secret"), "{shown}");

    // Wrong type for a credential: the value must not be echoed.
    let wrong_type = original
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("password") {
                "password = [\"synthetic-secret\"]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, wrong_type).unwrap();
    let error = Config::load(&path).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("synthetic-secret"));

    // Wrong type for `mqtt`, `mqtt.username`, or `mqtt.password`: values must not be echoed.
    let mqtt_wrong_pass = original.replacen(
        "[mqtt]\nenabled = false\nbroker_host = \"\"\nbroker_port = 1883\ntls = false\nusername = \"\"\npassword = \"\"",
        "[mqtt]\nenabled = false\nbroker_host = \"\"\nbroker_port = 1883\ntls = false\nusername = \"\"\npassword = [\"synthetic-mqtt-secret\"]",
        1,
    );
    assert_ne!(mqtt_wrong_pass, original);
    fs::write(&path, mqtt_wrong_pass).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("mqtt.password"), "{shown}");
    assert!(!shown.contains("synthetic-mqtt-secret"), "{shown}");

    let mqtt_wrong_user = original.replacen(
        "[mqtt]\nenabled = false\nbroker_host = \"\"\nbroker_port = 1883\ntls = false\nusername = \"\"",
        "[mqtt]\nenabled = false\nbroker_host = \"\"\nbroker_port = 1883\ntls = false\nusername = [\"synthetic-mqtt-user\"]",
        1,
    );
    assert_ne!(mqtt_wrong_user, original);
    fs::write(&path, mqtt_wrong_user).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("mqtt.username"), "{shown}");
    assert!(!shown.contains("synthetic-mqtt-user"), "{shown}");

    let mqtt_wrong_table = format!(
        "mqtt = \"synthetic-mqtt-table\"\n{}",
        original.split("[mqtt]").next().unwrap()
    );
    fs::write(&path, mqtt_wrong_table).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("`mqtt`: [REDACTED]"), "{shown}");
    assert!(!shown.contains("synthetic-mqtt-table"), "{shown}");

    // Unknown key under `[mqtt]`: reported without echoing what the user typed.
    let mqtt_unknown = original.replacen("[mqtt]", "[mqtt]\nsynthetic-mqtt-typo = true", 1);
    assert_ne!(mqtt_unknown, original);
    fs::write(&path, mqtt_unknown).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("invalid `mqtt`: unknown key"), "{shown}");
    assert!(!shown.contains("synthetic-mqtt-typo"), "{shown}");
}

#[test]
fn camera_parse_errors_are_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::generate().unwrap().create(&path).unwrap();
    let original = fs::read_to_string(&path).unwrap();

    // Wrong type for `camera.serial`, `camera_serial`, `camera_id`, or `camera`: values redacted.
    let bad_camera_serial = original.replacen(
        "[camera]",
        "[camera]\nserial = [\"synthetic-cam-serial\"]",
        1,
    );
    assert_ne!(bad_camera_serial, original);
    fs::write(&path, bad_camera_serial).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("camera.serial"), "{shown}");
    assert!(!shown.contains("synthetic-cam-serial"), "{shown}");

    let bad_legacy_serial = format!("camera_serial = [\"synthetic-legacy-ser\"]\n{original}");
    fs::write(&path, bad_legacy_serial).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("camera_serial"), "{shown}");
    assert!(!shown.contains("synthetic-legacy-ser"), "{shown}");

    let bad_camera_id = format!("camera_id = [\"synthetic-cam-id\"]\n{original}");
    fs::write(&path, bad_camera_id).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("camera_id"), "{shown}");
    assert!(!shown.contains("synthetic-cam-id"), "{shown}");

    let camera_wrong_table = format!(
        "camera = \"synthetic-camera-table\"\n{}",
        original
            .lines()
            .take_while(|line| *line != "[camera]")
            .chain(
                original
                    .lines()
                    .skip_while(|line| *line != "[camera]")
                    .skip(1)
                    .skip_while(|line| !line.starts_with('['))
            )
            .collect::<Vec<_>>()
            .join("\n")
    );
    fs::write(&path, camera_wrong_table).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("`camera`: [REDACTED]"), "{shown}");
    assert!(!shown.contains("synthetic-camera-table"), "{shown}");

    let camera_unknown = original.replacen("[camera]", "[camera]\nsynthetic-camera-typo = true", 1);
    assert_ne!(camera_unknown, original);
    fs::write(&path, camera_unknown).unwrap();
    let error = Config::load(&path).unwrap_err();
    let shown = format!("{error} {error:?}");
    assert!(shown.contains("invalid `camera`: unknown key"), "{shown}");
    assert!(!shown.contains("synthetic-camera-typo"), "{shown}");
}
