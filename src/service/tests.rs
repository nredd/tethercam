//! Template, scope and protected-file tests; no daemon or device operations.
//!
//! References: docs/service.md.

use super::*;
use proptest::prelude::*;
use std::fs;
use std::os::unix::{
    ffi::OsStringExt,
    fs::{MetadataExt, PermissionsExt, symlink},
};

fn files(temp: &tempfile::TempDir) -> files::Files {
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    files::Files::new(temp.path().into(), fs::metadata(temp.path()).unwrap().uid())
}

#[test]
fn scopes_and_standard_paths() {
    let make = |platform, user, uid, home: &Path, bin: &Path| {
        Plan::new(platform, user, uid, home, bin, None)
    };
    for (platform, user, uid, suffix) in [
        (
            Platform::Mac,
            false,
            501,
            "Library/LaunchAgents/net.tethercam.agent.plist",
        ),
        (
            Platform::Linux,
            true,
            501,
            ".config/systemd/user/tethercam.service",
        ),
        (
            Platform::Linux,
            false,
            0,
            "/etc/systemd/system/tethercam.service",
        ),
    ] {
        let plan = make(
            platform,
            user,
            uid,
            Path::new("/synthetic/home"),
            Path::new("/usr/local/bin/tethercam"),
        )
        .unwrap();
        assert!(plan.unit().ends_with(suffix));
        assert_eq!(plan.files.len(), if plan.user { 1 } else { 3 });
    }
    let home = Path::new("/synthetic/home");
    assert!(
        make(
            Platform::Linux,
            false,
            501,
            Path::new("/home/test"),
            Path::new("/bin/test")
        )
        .is_err()
    );
    for path in [
        PathBuf::from("relative"),
        PathBuf::from("/a/../b"),
        PathBuf::from("/bad\npath"),
        PathBuf::from("/bad\u{fffe}"),
        PathBuf::from("/bad\u{ffff}"),
        PathBuf::from(std::ffi::OsString::from_vec(vec![b'/', 0xff])),
    ] {
        assert!(make(Platform::Mac, true, 501, &path, Path::new("/bin/test")).is_err());
        assert!(make(Platform::Mac, true, 501, Path::new("/home/test"), &path).is_err());
    }
    assert!(make(Platform::Linux, false, 0, home, Path::new("/usr/bad\npath")).is_err());
    assert!(
        make(
            Platform::Linux,
            false,
            0,
            home,
            Path::new("/home/test/tethercam")
        )
        .is_err()
    );
    assert!(
        make(
            Platform::Linux,
            false,
            0,
            home,
            Path::new("/opt/tethercam/bin/tethercam")
        )
        .is_ok()
    );
}

#[test]
fn instance_name_validation_rejects_disallowed_bytes() {
    for valid in ["a", "0", "cam-1", "cam_2", "a0-b_c", &"a".repeat(64)] {
        assert_eq!(validate_instance_name(valid).unwrap(), valid);
    }
    for invalid in [
        "",
        "-a",
        "_a",
        "A",
        "camA",
        "cam.1",
        "cam/1",
        "cam%1",
        "cam@1",
        "cam 1",
        "cam\n1",
        "cam\0",
        "café",
        &"a".repeat(65),
    ] {
        assert!(
            matches!(validate_instance_name(invalid), Err(Error::Invalid)),
            "{invalid:?}"
        );
        assert!(
            matches!(
                Plan::new(
                    Platform::Linux,
                    true,
                    501,
                    Path::new("/synthetic/home"),
                    Path::new("/usr/local/bin/tethercam"),
                    Some(invalid),
                ),
                Err(Error::Invalid)
            ),
            "{invalid:?}"
        );
    }
}

#[test]
fn instance_plans_isolate_linux_instances_and_reject_macos() {
    for user in [false, true] {
        assert!(matches!(
            Plan::new(
                Platform::Mac,
                user,
                501,
                Path::new("/synthetic/home"),
                Path::new("/usr/local/bin/tethercam"),
                Some("cam-1"),
            ),
            Err(Error::Unsupported)
        ));
    }

    let sys = Plan::new(
        Platform::Linux,
        false,
        0,
        Path::new("/synthetic/home"),
        Path::new("/usr/local/bin/tethercam"),
        Some("cam-1"),
    )
    .unwrap();
    assert_eq!(
        sys.unit(),
        Path::new("/etc/systemd/system/tethercam@cam-1.service")
    );
    assert_eq!(sys.unit_name(), "tethercam@cam-1.service");
    assert_eq!(sys.receipt_name(), "tethercam@cam-1.uninstall");
    assert_eq!(
        sys.config,
        Path::new("/var/lib/tethercam/cam-1/config.toml")
    );
    assert_eq!(
        sys.uninstall.0,
        Path::new("/etc/systemd/system/tethercam@cam-1.uninstall")
    );
    assert_eq!(sys.files.len(), 3);
    assert!(!sys.files[0].shared);
    assert!(sys.files[1].shared);
    assert!(sys.files[2].shared);
    assert_eq!(sys.legacy.len(), 3);
    for entry in &sys.legacy {
        assert_eq!(entry.0, Path::new("/etc/udev/rules.d/70-tethercam.rules"));
    }

    let usr = Plan::new(
        Platform::Linux,
        true,
        501,
        Path::new("/synthetic/home"),
        Path::new("/usr/local/bin/tethercam"),
        Some("cam_2"),
    )
    .unwrap();
    assert_eq!(
        usr.unit(),
        Path::new("/synthetic/home/.config/systemd/user/tethercam@cam_2.service")
    );
    assert_eq!(usr.unit_name(), "tethercam@cam_2.service");
    assert_eq!(usr.receipt_name(), "tethercam@cam_2.uninstall");
    assert_eq!(
        usr.config,
        Path::new("/synthetic/home/.config/tethercam/cam_2/config.toml")
    );
    assert_eq!(
        usr.uninstall.0,
        Path::new("/synthetic/home/.config/systemd/user/tethercam@cam_2.uninstall")
    );
    assert_eq!(usr.files.len(), 1);
    assert!(!usr.files[0].shared);
    assert_eq!(usr.legacy, Vec::new());
}

#[test]
fn templates_escape_each_language_not_a_shell() {
    let binary = Path::new("/opt/a &<>\"' %$\\ tool");
    let config = Path::new("/synthetic/a &<>\"' %$\\ config");
    let logs = Path::new("/synthetic/logs");
    let plist = templates::launchd(binary, config, logs).unwrap();
    let doc = roxmltree::Document::parse_with_options(
        &plist,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .unwrap();
    let strings: Vec<_> = doc
        .descendants()
        .filter(|node| node.has_tag_name("string"))
        .filter_map(|node| node.text())
        .collect();
    assert!(strings.contains(&binary.to_str().unwrap()));
    assert!(strings.contains(&config.to_str().unwrap()));
    assert!(plist.contains("<key>ExitTimeOut</key><integer>0</integer>"));
    let executable = Path::new("/opt/a &<> %$ tool");
    let unit = templates::systemd(executable, config, false, None).unwrap();
    assert!(unit.contains(
        "ExecStart=\"/opt/a &<> %%$ tool\" run --config \"/synthetic/a &<>\\\"' %%$$\\\\ config\""
    ));
    for unsupported in ["/opt/a\"tool", "/opt/a'tool", "/opt/a\\tool"] {
        assert!(templates::systemd(Path::new(unsupported), config, false, None).is_err());
    }
    for required in [
        "Description=Tethercam ONVIF bridge\n",
        "User=tethercam",
        "Group=tethercam",
        "ProtectSystem=strict",
        "ReadWritePaths=\"/var/lib/tethercam\"",
        "DeviceAllow=char-usb_device rw",
        "DeviceAllow=char-video4linux rw",
        "TimeoutStopSec=infinity",
        "Restart=on-failure",
        "NoNewPrivileges=yes",
    ] {
        assert!(unit.contains(required));
    }
    let templated = templates::package_templated_systemd("\"/usr/bin/tethercam\"");
    assert!(templated.contains("Description=Tethercam ONVIF bridge (%i)"));
    assert!(
        templated.contains("ExecStart=\"/usr/bin/tethercam\" run --config /etc/tethercam/%i.toml")
    );
    assert!(templated.contains("SyslogIdentifier=tethercam-%i"));
    assert!(templated.contains("DeviceAllow=char-usb_device rw"));
    assert!(templated.contains("DeviceAllow=char-video4linux rw"));
    let user = templates::systemd(executable, config, true, None).unwrap();
    for unsupported in ["ProtectSystem=", "DeviceAllow=", "User=", "Group="] {
        assert!(!user.contains(unsupported));
    }
    assert!(user.contains("WantedBy=default.target"));
    let sys_inst = templates::systemd(
        executable,
        Path::new("/var/lib/tethercam/cam-1/config.toml"),
        false,
        Some("cam-1"),
    )
    .unwrap();
    for required in [
        "Description=Tethercam ONVIF bridge (cam-1)\n",
        "ExecStart=\"/opt/a &<> %%$ tool\" run --config \"/var/lib/tethercam/cam-1/config.toml\"",
        "User=tethercam",
        "Group=tethercam",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "ReadWritePaths=\"/var/lib/tethercam/cam-1\"",
        "DevicePolicy=closed",
        "DeviceAllow=char-usb_device rw",
        "DeviceAllow=char-video4linux rw",
    ] {
        assert!(sys_inst.contains(required), "{required}");
    }
    let user_inst = templates::systemd(
        executable,
        Path::new("/synthetic/home/.config/tethercam/cam-1/config.toml"),
        true,
        Some("cam-1"),
    )
    .unwrap();
    assert!(user_inst.contains("Description=Tethercam ONVIF bridge (cam-1)\n"));
    assert!(user_inst.contains("WantedBy=default.target"));
    assert!(!user_inst.contains("ReadWritePaths="));
    assert!(templates::systemd(executable, config, false, Some("BAD")).is_err());
    assert!(templates::launchd(Path::new("relative"), config, logs).is_err());
    assert!(templates::launchd(binary, Path::new("relative"), logs).is_err());
    assert!(templates::launchd(binary, config, Path::new("relative")).is_err());
    assert!(templates::systemd(Path::new("relative"), config, true, None).is_err());
    assert!(templates::systemd(executable, Path::new("relative"), true, None).is_err());
}

#[test]
fn udev_rules_cover_supported_vendors_and_uvc() {
    for required in [
        "ATTR{idVendor}==\"054c\"",
        "ATTR{idVendor}==\"04a9\", ENV{ID_USB_INTERFACES}==\"*:060101:*\"",
        "ATTR{idVendor}==\"04b0\", ENV{ID_USB_INTERFACES}==\"*:060101:*\"",
        "ATTR{idVendor}==\"04cb\", ENV{ID_USB_INTERFACES}==\"*:060101:*\"",
        "SUBSYSTEM==\"video4linux\", KERNEL==\"video[0-9]*\", DRIVERS==\"uvcvideo\", GROUP=\"tethercam\", MODE=\"0660\", TAG+=\"uaccess\"",
        "ENV{DEVTYPE}==\"usb_device\", ATTR{idVendor}==\"046d\", ATTR{idProduct}==\"085e\", TEST==\"power/control\", ATTR{power/control}=\"on\"",
        "ENV{DEVTYPE}==\"usb_device\", ATTR{idVendor}==\"046d\", ATTR{idProduct}==\"086b\", TEST==\"power/control\", ATTR{power/control}=\"on\"",
    ] {
        assert!(templates::UDEV.contains(required), "{required}");
    }
}

#[test]
fn native_template_validator() {
    let temp = tempfile::tempdir().unwrap();
    #[cfg(target_os = "macos")]
    {
        let path = temp.path().join("agent.plist");
        fs::write(
            &path,
            templates::launchd(
                Path::new("/usr/bin/true"),
                Path::new("/synthetic/config"),
                Path::new("/synthetic/logs"),
            )
            .unwrap(),
        )
        .unwrap();
        let result = std::process::Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{diagnostic}");
    }
    #[cfg(target_os = "linux")]
    {
        // Verify the actual first-token path against an existing executable. Unlike later
        // argv, systemd does not environment-expand this token, so `$` must stay single.
        let executable = temp.path().join("native $ & % tool");
        fs::copy("/usr/bin/true", &executable).unwrap();
        for (filename, user, instance) in [
            ("tethercam.service", false, None),
            ("tethercam.service", true, None),
            ("tethercam@cam-1.service", false, Some("cam-1")),
            ("tethercam@cam-1.service", true, Some("cam-1")),
        ] {
            let path = temp.path().join(filename);
            fs::write(
                &path,
                templates::systemd(
                    &executable,
                    Path::new("/synthetic/config $ &\"' %\\ file"),
                    user,
                    instance,
                )
                .unwrap(),
            )
            .unwrap();
            let result = std::process::Command::new("/usr/bin/systemd-analyze")
                .args(["verify", "--man=no"])
                .arg(&path)
                .output()
                .unwrap();
            let diagnostic = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{diagnostic}");
        }
        let templated_path = temp.path().join("tethercam@.service");
        fs::write(
            &templated_path,
            templates::package_templated_systemd("\"/usr/bin/true\""),
        )
        .unwrap();
        let result = std::process::Command::new("/usr/bin/systemd-analyze")
            .args(["verify", "--man=no"])
            .arg(&templated_path)
            .output()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{diagnostic}");
    }
}

#[test]
fn file_lifecycle_preserves_identity_and_unrelated_files() {
    let temp = tempfile::tempdir().unwrap();
    let files = files(&temp);
    let unit = Path::new("/standard/deep/unit");
    assert_eq!(files.read(unit).unwrap(), None);
    files.publish(unit, b"generated").unwrap();
    files.publish(unit, b"generated").unwrap();
    assert_eq!(files.read(unit).unwrap().unwrap(), b"generated");
    assert!(files.publish(unit, b"changed").is_err());
    assert!(files.remove(unit, b"unrelated").is_err());
    files.remove(unit, b"generated").unwrap();
    files.remove(unit, b"generated").unwrap();
    files.log(unit).unwrap();
    fs::write(files.resolve(unit), b"retained log").unwrap();
    files.log(unit).unwrap();
    assert_eq!(files.read(unit).unwrap().unwrap(), b"retained log");
    let cfg = Path::new("/standard/credentials/config.toml");
    files.protect_config(cfg).unwrap();
    let first = crate::config::Config::load(&files.resolve(cfg)).unwrap();
    files.protect_config(cfg).unwrap();
    let second = crate::config::Config::load(&files.resolve(cfg)).unwrap();
    assert_eq!(first.endpoint_uuid, second.endpoint_uuid);
    assert!(
        first
            .credentials
            .password
            .constant_time_eq(&second.credentials.password)
    );
    let meta = fs::metadata(files.resolve(cfg)).unwrap();
    files.chown(cfg, meta.uid(), meta.gid(), false).unwrap();
    assert_eq!(meta.permissions().mode() & 0o077, 0);
}

#[test]
fn protect_config_supports_multi_camera_and_fails_closed_on_invalid() {
    let temp = tempfile::tempdir().unwrap();
    let files = files(&temp);

    // Missing config still creates a default mode-0600 single-camera config.
    let default_cfg = Path::new("/service/default/config.toml");
    files.protect_config(default_cfg).unwrap();
    let default_resolved = files.resolve(default_cfg);
    let default_meta = fs::metadata(&default_resolved).unwrap();
    assert_eq!(default_meta.permissions().mode() & 0o777, 0o600);
    let default_loaded = crate::config::Config::load(&default_resolved).unwrap();
    assert!(!default_loaded.endpoint_uuid.is_nil());

    // Pre-staged valid `[[cameras]]` config succeeds and preserves permissions and contents.
    let multi_cfg = Path::new("/service/multi/config.toml");
    let multi_toml = concat!(
        "log_level = \"info\"\n\n",
        "[[cameras]]\n",
        "id = \"cam-a\"\n",
        "camera_backend = \"usb\"\n",
        "rtsp_address = \"192.0.2.10\"\n",
        "rtsp_port = 8554\n",
        "onvif_address = \"192.0.2.10\"\n",
        "onvif_port = 8080\n",
        "device_name = \"Camera A\"\n",
        "endpoint_uuid = \"01020304-0506-4708-890a-0b0c0d0e0f10\"\n",
        "[cameras.credentials]\n",
        "username = \"synthetic-user-a\"\n",
        "password = \"synthetic-password-a\"\n",
        "[cameras.camera]\n",
        "usb_port = \"1-1\"\n\n",
        "[[cameras]]\n",
        "id = \"cam-b\"\n",
        "camera_backend = \"v4l2\"\n",
        "rtsp_address = \"192.0.2.10\"\n",
        "rtsp_port = 8556\n",
        "onvif_address = \"192.0.2.10\"\n",
        "onvif_port = 8082\n",
        "device_name = \"Camera B\"\n",
        "endpoint_uuid = \"11121314-1516-4718-891a-1b1c1d1e1f20\"\n",
        "[cameras.credentials]\n",
        "username = \"synthetic-user-b\"\n",
        "password = \"synthetic-password-b\"\n",
        "[cameras.camera]\n",
        "device_path = \"/dev/video0\"\n",
    );
    files.publish(multi_cfg, multi_toml.as_bytes()).unwrap();
    files.protect_config(multi_cfg).unwrap();
    let multi_resolved = files.resolve(multi_cfg);
    let multi_meta = fs::metadata(&multi_resolved).unwrap();
    assert_eq!(multi_meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&multi_resolved).unwrap(), multi_toml);

    // Pre-staged invalid `[[cameras]]` config (duplicate RTSP port) fails closed.
    let invalid_cfg = Path::new("/service/invalid/config.toml");
    let invalid_toml = multi_toml.replace("rtsp_port = 8556", "rtsp_port = 8554");
    files.publish(invalid_cfg, invalid_toml.as_bytes()).unwrap();
    let err = files.protect_config(invalid_cfg).unwrap_err();
    assert_eq!(
        std::mem::discriminant(&err),
        std::mem::discriminant(&Error::Config(crate::config::Error::Permissions))
    );
}

#[test]
fn files_fail_closed_on_unsafe_paths_and_io() {
    let temp = tempfile::tempdir().unwrap();
    let files = files(&temp);
    let path = Path::new("/data/file");
    files.publish(path, b"unit").unwrap();
    fs::set_permissions(files.resolve(path), fs::Permissions::from_mode(0o666)).unwrap();
    assert!(files.read(path).is_err());
    fs::set_permissions(files.resolve(path), fs::Permissions::from_mode(0o600)).unwrap();
    let hard = files.resolve(Path::new("/data/hard"));
    fs::hard_link(files.resolve(path), &hard).unwrap();
    assert!(files.read(path).is_err());
    fs::remove_file(hard).unwrap();
    let link = Path::new("/data/link");
    symlink(files.resolve(path), files.resolve(link)).unwrap();
    assert!(files.read(link).is_err());
    assert!(files.directory(link, true).is_err());
    assert!(files.directory(path, true).is_err());
    assert!(files.read(Path::new("/data")).is_err());
    assert!(files.directory(Path::new("relative"), true).is_err());
    assert!(files::parent(Path::new("/")).is_err());
    assert!(files.read(Path::new("/data/file/child")).is_err());
    assert!(files.protect_config(Path::new("/data/file/child")).is_err());
    assert!(files.protect_config(path).is_err());
    assert!(files.chown(Path::new("/missing"), 0, 0, false).is_err());
    assert!(files.executable(Path::new("/missing"), false).is_err());
    assert!(files.executable(Path::new("/data"), false).is_err());
    assert!(files.executable(path, false).is_err());
    fs::set_permissions(files.resolve(path), fs::Permissions::from_mode(0o700)).unwrap();
    files.executable(path, false).unwrap();
    fs::set_permissions(
        files.resolve(Path::new("/data")),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    assert!(files.directory(Path::new("/data"), false).is_err());
}

#[cfg(feature = "test-support")]
#[test]
fn test_support_package_templates_match_service() {
    assert_eq!(crate::service::udev_rules(), templates::UDEV_RULES);
    assert!(templates::UDEV.ends_with(templates::UDEV_RULES));
    let pkg = crate::service::package_templates();
    assert!(pkg.systemd_unit.contains(
        "ExecStart=\"/usr/bin/tethercam\" run --config \"/var/lib/tethercam/config.toml\""
    ));
    assert!(pkg.systemd_unit.contains("DeviceAllow=char-video4linux rw"));
    assert!(pkg.systemd_unit.contains("StateDirectory=tethercam"));
    assert!(
        pkg.systemd_templated_unit
            .contains("ExecStart=\"/usr/bin/tethercam\" run --config /etc/tethercam/%i.toml")
    );
    assert!(
        pkg.systemd_templated_unit
            .contains("SyslogIdentifier=tethercam-%i")
    );
    assert!(!pkg.systemd_templated_unit.contains("ReadWritePaths="));
    assert!(!pkg.systemd_templated_unit.contains("StateDirectory="));
    assert!(pkg.sysusers.ends_with(templates::SYSUSERS_BODY));
    assert!(pkg.udev_rules_file.ends_with(templates::UDEV_RULES));
}

proptest! {
    #[test]
    fn arbitrary_path_bytes_are_total(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        let value = PathBuf::from(std::ffi::OsString::from_vec(bytes));
        let _ = templates::path(&value);
        let _ = templates::launchd(&value, &value, &value);
        let _ = templates::systemd(&value, &value, true, None);
    }

    #[test]
    fn arbitrary_instance_names_are_total(name in prop_oneof![".*", "[a-z0-9][a-z0-9_-]{1,63}"]) {
        let result = validate_instance_name(&name);
        if let Ok(validated) = result {
            assert_eq!(validated, name);
            assert!(!name.is_empty() && name.len() <= 64);
            assert!(name.is_ascii());
            let mut bytes = name.bytes();
            let first = bytes.next().unwrap();
            assert!(first.is_ascii_lowercase() || first.is_ascii_digit());
            assert!(bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')));
        }
    }
}
