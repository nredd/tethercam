//! Bounded systemd drop-in inspection for VA-API DRM render-node access.
//!
//! References:
//! - `systemd.unit(5)`
//! - `systemd.exec(5)`
//! - `systemd.resource-control(5)`
//! - `systemd.syntax(7)`

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{MAX_UNIT_DIR_ENTRIES, is_tethercam_service_unit};

/// Maximum directory entries inspected inside a single systemd drop-in `.d/` directory
/// (non-hidden `*.conf` files parsed).
const MAX_SYSTEMD_DROPIN_FILES: usize = 64;

/// Maximum size in bytes of a single systemd drop-in `.conf` file read during diagnostics.
const MAX_SYSTEMD_DROPIN_BYTES: usize = 65_535;

/// Readiness status for systemd drop-ins granting DRM render-node access under VA-API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VaapiSystemdDropin {
    /// Every discovered `tethercam.service` and `tethercam@*.service` unit across
    /// `/etc/systemd/system` and `/usr/lib/systemd/system` ends with both `render` or `video`
    /// supplementary group and `char-drm` `rw` access after merging basename-ordered drop-ins
    /// (with instance and `/etc` drop-ins masking matching basenames) and without read errors or
    /// truncation.
    Present,
    /// At least one unit lacks effective `render`/`video` or `char-drm` `rw` access, or scanning,
    /// metadata, parsing, or bounded reads failed or truncated.
    Missing,
    /// No `tethercam.service` or `tethercam@*.service` unit exists across either systemd
    /// directory and no scan error or truncation occurred.
    NotApplicable,
}

impl VaapiSystemdDropin {
    /// Short allowlisted report token for this readiness status.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Missing => "missing",
            Self::NotApplicable => "n_a",
        }
    }
}

/// Result of inspecting systemd unit directories for VA-API DRM drop-ins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SystemdDropinReport {
    /// Aggregated drop-in readiness status across discovered units.
    pub(crate) status: VaapiSystemdDropin,
    /// Whether any unit or drop-in directory scan hit its entry bound.
    pub(crate) truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScanFlags {
    had_err: bool,
    truncated: bool,
}

impl ScanFlags {
    fn merge(&mut self, other: Self) {
        self.had_err |= other.had_err;
        self.truncated |= other.truncated;
    }
}

fn collect_bounded_entries<I, T, E>(entries: I, max: usize, mut accept: impl FnMut(T)) -> ScanFlags
where
    I: IntoIterator<Item = Result<T, E>>,
{
    let mut flags = ScanFlags::default();
    for (idx, entry) in entries.into_iter().enumerate() {
        if idx >= max {
            flags.truncated = true;
            break;
        }
        match entry {
            Ok(item) => accept(item),
            Err(_) => flags.had_err = true,
        }
    }
    flags
}

fn is_concrete_instance_unit(unit: &OsStr) -> bool {
    let b = unit.as_encoded_bytes();
    b.starts_with(b"tethercam@")
        && b.ends_with(b".service")
        && b.len() > b"tethercam@.service".len()
}

fn unit_dropin_dir(systemd_root: &Path, unit: &OsStr) -> PathBuf {
    let mut name = unit.to_os_string();
    name.push(".d");
    systemd_root.join(name)
}

fn is_char_drm_rw_allow(value: &str) -> bool {
    let mut parts = value.split_whitespace();
    let (Some(specifier), Some(mode), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    specifier == "char-drm"
        && mode.bytes().all(|b| matches!(b, b'r' | b'w' | b'm'))
        && mode.contains('r')
        && mode.contains('w')
}

fn apply_dropin_file(path: &Path, has_drm_group: &mut bool, has_device_allow: &mut bool) -> bool {
    let Ok(bytes) = crate::bounded_file::read_regular_file(path, MAX_SYSTEMD_DROPIN_BYTES) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let mut in_service = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.ends_with('\\') {
            return false;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_service = trimmed == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return false;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "SupplementaryGroups" => {
                if value.is_empty() {
                    *has_drm_group = false;
                } else if value
                    .split_whitespace()
                    .any(|group| matches!(group, "render" | "video"))
                {
                    *has_drm_group = true;
                }
            }
            "DeviceAllow" => {
                if value.is_empty() {
                    *has_device_allow = false;
                } else if is_char_drm_rw_allow(value) {
                    *has_device_allow = true;
                }
            }
            _ => {}
        }
    }
    true
}

fn collect_dropin_conf_paths(
    dir: &Path, max_files: usize, by_name: &mut BTreeMap<OsString, PathBuf>,
) -> ScanFlags {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ScanFlags::default();
        }
        Ok(_) | Err(_) => {
            return ScanFlags {
                had_err: true,
                truncated: false,
            };
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return ScanFlags {
            had_err: true,
            truncated: false,
        };
    };
    collect_bounded_entries(entries, max_files, |entry| {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".")
            || Path::new(&name).extension().is_none_or(|ext| ext != "conf")
        {
            return;
        }
        by_name.insert(name, entry.path());
    })
}

fn scan_systemd_units(dir: &Path, max_entries: usize, units: &mut BTreeSet<OsString>) -> ScanFlags {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ScanFlags::default(),
        Err(_) => {
            return ScanFlags {
                had_err: true,
                truncated: false,
            };
        }
    };
    collect_bounded_entries(entries, max_entries, |entry| {
        let name = entry.file_name();
        if is_tethercam_service_unit(&name) {
            units.insert(name);
        }
    })
}

fn unit_grants_vaapi(
    systemd_root: &Path, systemd_vendor_root: &Path, unit: &OsStr, max_files: usize,
) -> (bool, bool) {
    let mut by_name = BTreeMap::new();
    let mut flags = ScanFlags::default();
    if is_concrete_instance_unit(unit) {
        flags.merge(collect_dropin_conf_paths(
            &systemd_vendor_root.join("tethercam@.service.d"),
            max_files,
            &mut by_name,
        ));
        flags.merge(collect_dropin_conf_paths(
            &systemd_root.join("tethercam@.service.d"),
            max_files,
            &mut by_name,
        ));
    }
    flags.merge(collect_dropin_conf_paths(
        &unit_dropin_dir(systemd_vendor_root, unit),
        max_files,
        &mut by_name,
    ));
    flags.merge(collect_dropin_conf_paths(
        &unit_dropin_dir(systemd_root, unit),
        max_files,
        &mut by_name,
    ));
    let mut has_drm_group = false;
    let mut has_device_allow = false;
    let mut read_ok = true;
    for path in by_name.into_values() {
        if !apply_dropin_file(&path, &mut has_drm_group, &mut has_device_allow) {
            read_ok = false;
        }
    }
    (
        !flags.had_err && read_ok && has_drm_group && has_device_allow,
        flags.truncated,
    )
}

/// Inspect `systemd_root` and `systemd_vendor_root` with explicit bounds for unit drop-ins
/// granting `[Service]` `DeviceAllow=char-drm rw` and `SupplementaryGroups=render` (or `video`).
fn inspect_vaapi_systemd_dropin_bounded(
    systemd_root: &Path, systemd_vendor_root: &Path, max_unit_entries: usize,
    max_dropin_files: usize,
) -> SystemdDropinReport {
    let mut units = BTreeSet::new();
    let mut scan_flags = scan_systemd_units(systemd_root, max_unit_entries, &mut units);
    scan_flags.merge(scan_systemd_units(
        systemd_vendor_root,
        max_unit_entries,
        &mut units,
    ));
    let mut truncated = scan_flags.truncated;
    if scan_flags.had_err {
        return SystemdDropinReport {
            status: VaapiSystemdDropin::Missing,
            truncated,
        };
    }
    if units.is_empty() {
        return SystemdDropinReport {
            status: if truncated {
                VaapiSystemdDropin::Missing
            } else {
                VaapiSystemdDropin::NotApplicable
            },
            truncated,
        };
    }
    let mut all_present = true;
    for unit in &units {
        let (granted, unit_trunc) =
            unit_grants_vaapi(systemd_root, systemd_vendor_root, unit, max_dropin_files);
        truncated |= unit_trunc;
        all_present &= granted;
    }
    SystemdDropinReport {
        status: if all_present && !truncated {
            VaapiSystemdDropin::Present
        } else {
            VaapiSystemdDropin::Missing
        },
        truncated,
    }
}

/// Inspect `systemd_root` and `systemd_vendor_root` for `tethercam` drop-ins granting VA-API
/// DRM access.
pub(crate) fn inspect_vaapi_systemd_dropin(
    systemd_root: &Path, systemd_vendor_root: &Path,
) -> SystemdDropinReport {
    inspect_vaapi_systemd_dropin_bounded(
        systemd_root,
        systemd_vendor_root,
        MAX_UNIT_DIR_ENTRIES,
        MAX_SYSTEMD_DROPIN_FILES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vaapi_systemd_dropin_matches_units_vendor_and_split_files() {
        assert_eq!(VaapiSystemdDropin::Present.as_str(), "present");
        assert_eq!(VaapiSystemdDropin::Missing.as_str(), "missing");
        assert_eq!(VaapiSystemdDropin::NotApplicable.as_str(), "n_a");

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        let absent_rep = inspect_vaapi_systemd_dropin(&root, &vendor);
        assert_eq!(
            absent_rep,
            SystemdDropinReport {
                status: VaapiSystemdDropin::NotApplicable,
                truncated: false,
            }
        );

        // Even a matching drop-in directory is `NotApplicable` without a unit file.
        let default_dropin = root.join("tethercam.service.d");
        std::fs::create_dir_all(&default_dropin).unwrap();
        std::fs::write(
            default_dropin.join("vaapi.conf"),
            "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\n\
             SupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::NotApplicable
        );

        // A vendor-only unit triggers inspection against `systemd_root` drop-ins.
        std::fs::create_dir_all(&vendor).unwrap();
        std::fs::write(vendor.join("tethercam.service"), "[Service]\n").unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );

        // Directives split across two `.conf` files in the same drop-in dir satisfy `Present`.
        std::fs::remove_file(default_dropin.join("vaapi.conf")).unwrap();
        std::fs::write(
            default_dropin.join("10-group.conf"),
            "[Service]\nSupplementaryGroups=video render\n",
        )
        .unwrap();
        std::fs::write(
            default_dropin.join("20-drm.conf"),
            "[Service]\nDeviceAllow=char-drm rwm\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
    }

    #[test]
    fn vaapi_systemd_dropin_merges_template_and_instance_override() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("tethercam@cam-1.service"), "[Service]\n").unwrap();
        let tpl_dropin = root.join("tethercam@.service.d");
        let inst_dropin = root.join("tethercam@cam-1.service.d");
        std::fs::create_dir_all(&tpl_dropin).unwrap();
        std::fs::create_dir_all(&inst_dropin).unwrap();
        std::fs::write(
            tpl_dropin.join("10-group.conf"),
            "[Service]\nSupplementaryGroups=render\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(
            inst_dropin.join("05-drm.conf"),
            "[Service]\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
        // Interleaved basenames apply lexicographically across template and instance drop-in dirs.
        std::fs::remove_file(tpl_dropin.join("10-group.conf")).unwrap();
        std::fs::remove_file(inst_dropin.join("05-drm.conf")).unwrap();
        std::fs::write(
            inst_dropin.join("10-vaapi.conf"),
            "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        std::fs::write(
            tpl_dropin.join("99-reset.conf"),
            "[Service]\nSupplementaryGroups=\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );

        // Same basename in the instance drop-in dir masks the template drop-in file.
        std::fs::remove_file(tpl_dropin.join("99-reset.conf")).unwrap();
        std::fs::write(
            tpl_dropin.join("10-vaapi.conf"),
            "[Service]\nSupplementaryGroups=audio\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
    }

    #[test]
    fn vaapi_systemd_dropin_vendor_masking_dotfiles_and_parse_errors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        let root_dropin = root.join("tethercam.service.d");
        let vendor_dropin = vendor.join("tethercam.service.d");
        std::fs::create_dir_all(&root_dropin).unwrap();
        std::fs::create_dir_all(&vendor_dropin).unwrap();
        std::fs::write(vendor.join("tethercam.service"), "[Service]\n").unwrap();

        // Hidden dotfile drop-in is skipped even when it grants both directives.
        std::fs::write(
            root_dropin.join(".vaapi.conf"),
            "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::remove_file(root_dropin.join(".vaapi.conf")).unwrap();

        // `/etc` basename masks vendor basename; later vendor basename still interleaves after it.
        std::fs::write(
            vendor_dropin.join("10-vaapi.conf"),
            "[Service]\nSupplementaryGroups=audio\nDeviceAllow=char-drm r\n",
        )
        .unwrap();
        std::fs::write(
            root_dropin.join("10-vaapi.conf"),
            "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
        std::fs::write(
            vendor_dropin.join("99-reset.conf"),
            "[Service]\nSupplementaryGroups=\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::remove_file(vendor_dropin.join("99-reset.conf")).unwrap();

        // Trailing backslash line continuation and standalone malformed lines fail closed.
        let bad = root_dropin.join("99-bad.conf");
        std::fs::write(&bad, "[Service]\nDescription=note \\\n").unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(
            &bad,
            "[Service]\nDescription=note \\\nSupplementaryGroups=render\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(&bad, "[Service]\nmalformed_line\n").unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
    }

    #[test]
    fn vaapi_systemd_dropin_enforces_sections_modes_and_resets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        let dropin = root.join("tethercam.service.d");
        std::fs::create_dir_all(&dropin).unwrap();
        std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();

        // Unrelated `tethercam@brio.service.d` never satisfies `tethercam.service`.
        let brio_dropin = root.join("tethercam@brio.service.d");
        std::fs::create_dir_all(&brio_dropin).unwrap();
        std::fs::write(
            brio_dropin.join("vaapi.conf"),
            "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\n\
             SupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );

        // Section-less, `[Unit]`, `[service]`, and invalid `DeviceAllow=` specs are rejected.
        std::fs::write(
            dropin.join("10-bad.conf"),
            "\n# comment\n; comment\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
             [Unit]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
             [service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
             [Service]\nSupplementaryGroups=audio renderer\n\
             DeviceAllow=char-drm r\nDeviceAllow=char-drm w\nDeviceAllow=char-drm\n\
             DeviceAllow=char-drm2 rw\nDeviceAllow=char-drm rwx\nDeviceAllow=char-drm rw extra\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );

        // Same-file empty resets flip previously enabled directives back to `false`.
        std::fs::write(
            dropin.join("20-same-file-reset.conf"),
            "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\nDeviceAllow=\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );

        // Valid grant followed by `99-reset.conf` in filename-sorted order yields `Missing`.
        std::fs::write(
            dropin.join("20-same-file-reset.conf"),
            "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\n\
             SupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
        std::fs::write(
            dropin.join("99-reset.conf"),
            "[Service]\nSupplementaryGroups =\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(dropin.join("99-reset.conf"), "[Service]\nDeviceAllow =\n").unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(
            dropin.join("99-reset.conf"),
            "[Service]\nSupplementaryGroups = video\nDeviceAllow = char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
        std::fs::write(
            dropin.join("99-reset.conf"),
            "[Service]\nSupplementaryGroups = render\nDeviceAllow = char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );
    }

    #[test]
    fn vaapi_systemd_dropin_fails_closed_on_later_bad_files_and_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        let dropin = root.join("tethercam.service.d");
        std::fs::create_dir_all(&dropin).unwrap();
        std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();
        std::fs::write(
            dropin.join("10-vaapi.conf"),
            "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\n\
             SupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Present
        );

        // Later invalid UTF-8 and oversized `.conf` files flip an earlier valid grant to `Missing`.
        let later = dropin.join("99-override.conf");
        std::fs::write(&later, [0xff, 0xfe]).unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::write(&later, vec![b'a'; 65_536]).unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        // Truncated drop-in scan fails closed even when the first file granted access.
        std::fs::write(&later, "[Service]\n").unwrap();
        let trunc_dropin = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1024, 1);
        assert!(trunc_dropin.truncated);
        assert_eq!(trunc_dropin.status, VaapiSystemdDropin::Missing);
        std::fs::remove_file(&later).unwrap();

        // Non-empty truncated unit scan fails closed even if the scanned unit had a valid grant.
        std::fs::write(root.join("tethercam@cam-2.service"), "[Service]\n").unwrap();
        let trunc_unit = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1, 64);
        assert!(trunc_unit.truncated);
        assert_eq!(trunc_unit.status, VaapiSystemdDropin::Missing);
        std::fs::remove_file(root.join("tethercam@cam-2.service")).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Later unreadable `.conf` file fails closed to `Missing`.
            std::fs::write(&later, "[Service]\n").unwrap();
            std::fs::set_permissions(&later, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = inspect_vaapi_systemd_dropin(&root, &vendor).status;
            std::fs::set_permissions(&later, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(unreadable, VaapiSystemdDropin::Missing);
            std::fs::remove_file(&later).unwrap();

            // Later symlink `.conf` file fails closed to `Missing`.
            let other = temp.path().join("other.conf");
            std::fs::write(&other, "[Service]\n").unwrap();
            std::os::unix::fs::symlink(&other, &later).unwrap();
            assert_eq!(
                inspect_vaapi_systemd_dropin(&root, &vendor).status,
                VaapiSystemdDropin::Missing
            );
            std::fs::remove_file(&later).unwrap();

            // Symlinked instance drop-in dir fails closed despite valid `tethercam@.service.d`.
            let tpl_dropin = root.join("tethercam@.service.d");
            std::fs::create_dir_all(&tpl_dropin).unwrap();
            std::fs::write(
                tpl_dropin.join("10-vaapi.conf"),
                "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
            )
            .unwrap();
            std::fs::write(root.join("tethercam@cam-3.service"), "[Service]\n").unwrap();
            std::os::unix::fs::symlink(&dropin, root.join("tethercam@cam-3.service.d")).unwrap();
            assert_eq!(
                inspect_vaapi_systemd_dropin(&root, &vendor).status,
                VaapiSystemdDropin::Missing
            );
        }
    }

    #[test]
    fn vaapi_systemd_dropin_collect_bounded_and_metadata_errors() {
        let mut accepted = Vec::new();
        let flags = collect_bounded_entries([Ok::<_, ()>(1), Err(()), Ok(2), Ok(3)], 3, |item| {
            accepted.push(item);
        });
        assert_eq!(accepted, vec![1, 2]);
        assert_eq!(
            flags,
            ScanFlags {
                had_err: true,
                truncated: true,
            }
        );

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let mut by_name = BTreeMap::new();
        let meta_flags = collect_dropin_conf_paths(&file.join("dropin.d"), 64, &mut by_name);
        assert_eq!(by_name.len(), 0);
        assert_eq!(
            meta_flags,
            ScanFlags {
                had_err: true,
                truncated: false,
            }
        );
    }

    #[test]
    fn vaapi_systemd_dropin_handles_symlinks_errors_and_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("systemd");
        let vendor = temp.path().join("vendor");
        let dropin = root.join("tethercam.service.d");
        let other_dropin = root.join("other.service.d");
        std::fs::create_dir_all(&dropin).unwrap();
        std::fs::create_dir_all(&other_dropin).unwrap();
        std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();
        std::fs::write(
            dropin.join("notes.txt"),
            "[Service]\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        std::fs::write(dropin.join("binary.conf"), [0xff, 0xfe]).unwrap();
        std::fs::write(
            other_dropin.join("vaapi.conf"),
            "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\n\
             SupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();

        // Unit scan truncation reports `Missing` + `truncated: true` even when no unit matched.
        let trunc_empty = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 0, 64);
        assert!(trunc_empty.truncated);
        assert_eq!(trunc_empty.status, VaapiSystemdDropin::Missing);
        let trunc_files = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1024, 1);
        assert!(trunc_files.truncated);
        assert_eq!(trunc_files.status, VaapiSystemdDropin::Missing);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Symlink drop-in directory and symlink `.conf` file are ignored (never followed).
            std::fs::write(root.join("tethercam@sym.service"), "[Service]\n").unwrap();
            std::os::unix::fs::symlink(&other_dropin, root.join("tethercam@sym.service.d"))
                .unwrap();
            std::os::unix::fs::symlink(other_dropin.join("vaapi.conf"), dropin.join("link.conf"))
                .unwrap();
            assert_eq!(
                inspect_vaapi_systemd_dropin(&root, &vendor).status,
                VaapiSystemdDropin::Missing
            );
            std::fs::remove_file(root.join("tethercam@sym.service.d")).unwrap();
            std::fs::remove_file(dropin.join("link.conf")).unwrap();

            // Unreadable template or unit drop-in directory fails closed to `Missing`.
            let tpl_dropin = root.join("tethercam@.service.d");
            std::fs::create_dir_all(&tpl_dropin).unwrap();
            std::fs::set_permissions(&tpl_dropin, std::fs::Permissions::from_mode(0o000)).unwrap();
            let tpl_err = inspect_vaapi_systemd_dropin(&root, &vendor);
            std::fs::set_permissions(&tpl_dropin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(tpl_err.status, VaapiSystemdDropin::Missing);

            std::fs::set_permissions(&dropin, std::fs::Permissions::from_mode(0o000)).unwrap();
            let dropin_err = inspect_vaapi_systemd_dropin(&root, &vendor);
            std::fs::set_permissions(&dropin, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(dropin_err.status, VaapiSystemdDropin::Missing);

            // Unreadable `systemd_root` (`0o000`) returns `Missing`, never `NotApplicable`.
            let locked = temp.path().join("locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let locked_rep = inspect_vaapi_systemd_dropin(&locked, &vendor);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(locked_rep.status, VaapiSystemdDropin::Missing);
        }
    }
}
