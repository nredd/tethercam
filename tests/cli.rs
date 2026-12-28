//! Runs the built `tethercam` binary.

use std::process::Command;

#[test]
fn binary_prints_the_banner_and_succeeds() {
    let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, tethercam::cli::BANNER.as_bytes());
    assert_eq!(output.stderr, b"");
}

#[cfg(unix)]
fn write_private_toml(path: &std::path::Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn write_private_toml(path: &std::path::Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

#[test]
fn setup_rejects_multi_camera_config_and_probe_sanitizes_validation_errors() {
    let dir = tempfile::tempdir().unwrap();
    let multi_path = dir.path().join("multi.toml");
    let multi_toml = "\
[[cameras]]
id = \"cam-a\"
camera_backend = \"usb\"
rtsp_address = \"127.0.0.1\"
rtsp_port = 18554
onvif_address = \"127.0.0.1\"
onvif_port = 18080
device_name = \"cam-a\"
endpoint_uuid = \"01020304-0506-4708-890a-000000000001\"
[cameras.credentials]
username = \"user-a\"
password = \"SECRET-PASS-A\"
[cameras.camera]
usb_port = \"1-1\"
[[cameras]]
id = \"cam-b\"
camera_backend = \"v4l2\"
rtsp_address = \"127.0.0.1\"
rtsp_port = 18555
onvif_address = \"127.0.0.1\"
onvif_port = 18081
device_name = \"cam-b\"
endpoint_uuid = \"01020304-0506-4708-890a-000000000002\"
[cameras.credentials]
username = \"user-b\"
password = \"SECRET-PASS-B\"
[cameras.camera]
device_path = \"/dev/video0\"
";
    write_private_toml(&multi_path, multi_toml);
    let setup = Command::new(env!("CARGO_BIN_EXE_tethercam"))
        .args(["setup", "--config"])
        .arg(&multi_path)
        .output()
        .unwrap();
    assert!(!setup.status.success());
    let setup_out = String::from_utf8(setup.stdout).unwrap();
    assert_eq!(
        setup_out,
        "Error: multi-camera `[[cameras]]` configuration is not supported by this command; use a single-camera config\n"
    );
    assert_eq!(setup.stderr, b"");

    let bad_path = dir.path().join("bad_port.toml");
    let bad_toml = "\
rtsp_address = \"127.0.0.1\"
rtsp_port = 0
onvif_address = \"127.0.0.1\"
onvif_port = 18080
device_name = \"cam\"
endpoint_uuid = \"01020304-0506-4708-890a-000000000003\"
[streams]
[credentials]
username = \"user\"
password = \"SECRET-DO-NOT-LEAK\"
";
    write_private_toml(&bad_path, bad_toml);
    let probe = Command::new(env!("CARGO_BIN_EXE_tethercam"))
        .args(["probe", "--config"])
        .arg(&bad_path)
        .output()
        .unwrap();
    assert!(!probe.status.success());
    let probe_out = String::from_utf8(probe.stdout).unwrap();
    assert_eq!(
        probe_out,
        "Error: configuration rejected: invalid value for `rtsp_port`\n"
    );
    assert!(!probe_out.contains("SECRET-DO-NOT-LEAK"));
    assert_eq!(probe.stderr, b"");
}
