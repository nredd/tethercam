//! Storage fault injection and publication durability regressions.
//!
//! References:
//! - <https://docs.rs/tempfile/latest/tempfile/struct.NamedTempFile.html#method.persist_noclobber>

use super::tests::assert_variant;
use super::{
    Config, Error, FileStorage, Storage, check_supported_permissions, config_parent,
    create_directories, default_path, sync_directory,
};
use std::io;
use std::path::{Path, PathBuf};

struct FailingStorage(u8);

impl Storage for FailingStorage {
    fn new_file(&mut self, parent: &Path) -> io::Result<tempfile::NamedTempFile> {
        if self.0 == 0 {
            Err(io::Error::other("synthetic"))
        } else {
            FileStorage.new_file(parent)
        }
    }
    fn serialize(&mut self, config: &Config) -> Result<String, toml::ser::Error> {
        if self.0 == 1 {
            Err(serde::ser::Error::custom("synthetic"))
        } else {
            FileStorage.serialize(config)
        }
    }
    fn write(&mut self, file: &mut tempfile::NamedTempFile, bytes: &[u8]) -> io::Result<()> {
        if self.0 == 2 {
            Err(io::Error::other("synthetic"))
        } else {
            FileStorage.write(file, bytes)
        }
    }
    fn sync(&mut self, file: &tempfile::NamedTempFile) -> io::Result<()> {
        if self.0 == 3 {
            Err(io::Error::other("synthetic"))
        } else {
            FileStorage.sync(file)
        }
    }
}

#[test]
fn storage_failures_are_propagated() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let config = Config::generate().unwrap();
    assert_variant(
        &config
            .create_with_storage(&path, &mut sync_directory, false, &mut FileStorage)
            .unwrap_err(),
        &Error::Permissions,
    );
    // Successful publication also exercises every storage method's non-failing side.
    config
        .create_with_storage(&path, &mut sync_directory, true, &mut FailingStorage(4))
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    for stage in 0..4 {
        assert!(
            config
                .create_with_storage(&path, &mut sync_directory, true, &mut FailingStorage(stage))
                .is_err()
        );
        assert!(!path.exists());
    }
}

/// Validate the would-be publication even when the test deliberately avoids disk writes.
fn created(config: &Config, _: &Path) -> Result<(), Error> {
    config.validate()
}

#[test]
fn first_run_success_calls_create_and_sync() {
    let config = Config::load_or_create_with(
        Path::new("config.toml"),
        &mut |_| Err(Error::Io(io::ErrorKind::NotFound.into())),
        &mut Config::generate,
        &mut created,
        &mut sync_directory,
    )
    .unwrap();
    config.validate().unwrap();
    let loaded = Config::load_or_create_with(
        Path::new("config.toml"),
        &mut |_| Ok(config.clone()),
        &mut Config::generate,
        &mut created,
        &mut sync_directory,
    )
    .unwrap();
    assert_eq!(loaded.endpoint_uuid, config.endpoint_uuid);
}

#[test]
fn first_run_loads_and_syncs_competing_publication() {
    let path = Path::new("config.toml");
    let winner = Config::generate().unwrap();
    let mut loads = 0;
    let mut syncs = 0;
    let loaded = Config::load_or_create_with(
        path,
        &mut |_| {
            loads += 1;
            if loads == 1 {
                Err(Error::Io(io::ErrorKind::NotFound.into()))
            } else {
                Ok(winner.clone())
            }
        },
        &mut Config::generate,
        &mut |_, _| Err(Error::Io(io::ErrorKind::AlreadyExists.into())),
        &mut |parent| {
            assert_eq!(parent, Path::new("."));
            syncs += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(loads, 2);
    assert_eq!(syncs, 1);
    assert_eq!(loaded.endpoint_uuid, winner.endpoint_uuid);
}

#[test]
fn first_run_failures_are_propagated() {
    let path = Path::new("config.toml");
    let missing = || Error::Io(io::ErrorKind::NotFound.into());
    let exists = || Error::Io(io::ErrorKind::AlreadyExists.into());
    let failure = || io::Error::other("synthetic failure");
    let result = Config::load_or_create_with(
        path,
        &mut |_| Err(missing()),
        &mut || Err(Error::Random),
        &mut created,
        &mut sync_directory,
    );
    assert_variant(&result.unwrap_err(), &Error::Random);
    let mut calls = 0;
    let result = Config::load_or_create_with(
        path,
        &mut |_| {
            calls += 1;
            if calls == 1 {
                Err(missing())
            } else {
                Err(Error::Permissions)
            }
        },
        &mut Config::generate,
        &mut |_, _| Err(exists()),
        &mut sync_directory,
    );
    assert_variant(&result.unwrap_err(), &Error::Permissions);
    let mut calls = 0;
    let result = Config::load_or_create_with(
        path,
        &mut |_| {
            calls += 1;
            if calls == 1 {
                Err(missing())
            } else {
                Config::generate()
            }
        },
        &mut Config::generate,
        &mut |_, _| Err(exists()),
        &mut |_| Err(failure()),
    );
    assert_variant(
        &result.unwrap_err(),
        &Error::Io(io::ErrorKind::Other.into()),
    );
    let result = Config::load_or_create_with(
        path,
        &mut |_| Config::generate(),
        &mut Config::generate,
        &mut created,
        &mut |_| Err(failure()),
    );
    assert_variant(
        &result.unwrap_err(),
        &Error::Io(io::ErrorKind::Other.into()),
    );
}

#[test]
fn random_failures_are_propagated() {
    let encoded = super::random_hex(1, &mut |bytes| {
        bytes.fill(0xfa);
        Ok(())
    });
    assert_eq!(encoded.unwrap(), "fa");
    let encoded = super::random_hex(1, &mut |bytes| {
        bytes.fill(0x09);
        Ok(())
    });
    assert_eq!(encoded.unwrap(), "09");
    for fail_at in 0..3 {
        let mut calls = 0;
        let result = Config::generate_with(&mut |bytes| {
            let fail = calls == fail_at;
            calls += 1;
            if fail {
                Err(getrandom::Error::UNSUPPORTED)
            } else {
                bytes.fill(42);
                Ok(())
            }
        });
        assert_variant(&result.unwrap_err(), &Error::Random);
    }
}

#[test]
fn covers_default_and_relative_paths() {
    let _ = default_path();
    assert!(check_supported_permissions(true).is_ok());
    assert_variant(
        &check_supported_permissions(false).unwrap_err(),
        &Error::Permissions,
    );
    assert_eq!(config_parent(Path::new("config.toml")), Path::new("."));
}

#[cfg(unix)]
#[test]
fn permission_metadata_failure_is_propagated() {
    assert_variant(
        &super::check_permission_metadata(&mut || Err(io::Error::other("synthetic"))).unwrap_err(),
        &Error::Io(io::ErrorKind::Other.into()),
    );
}

#[cfg(unix)]
#[test]
fn new_directories_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("new");
    let child = parent.join("nested");
    create_directories(&child, &mut sync_directory).unwrap();
    for path in [&parent, &child] {
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o077,
            0
        );
    }
}

#[test]
fn directory_created_by_competitor_is_synced() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("new");
    let mut created = false;
    create_directories(&directory, &mut |path| {
        if !created {
            std::fs::create_dir(&directory).unwrap();
            created = true;
        }
        sync_directory(path)
    })
    .unwrap();
    assert!(directory.is_dir());
}

#[test]
fn directory_errors_are_propagated() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    std::fs::write(&file, b"").unwrap();
    assert!(create_directories(&file, &mut sync_directory).is_err());
    assert!(sync_directory(&temp.path().join("missing")).is_err());
    let mut fail = |_: &Path| Err(io::Error::other("synthetic failure"));
    assert!(create_directories(Path::new("relative"), &mut fail).is_err());
}

#[test]
fn load_or_create_propagates_io_and_validation_failures() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let mut config = Config::generate().unwrap();
    config.device_name.clear();
    assert_variant(
        &config.create(&path).unwrap_err(),
        &Error::Validation {
            key: "device_name",
            value: String::new(),
        },
    );
    let config = Config::generate().unwrap();
    config.create(&path).unwrap();
    std::fs::write(&path, "invalid = [").unwrap();
    assert_variant(
        &Config::load_or_create(&path).unwrap_err(),
        &Error::Parse(String::new()),
    );
    let blocked = temp.path().join("missing").join("config.toml");
    std::fs::write(temp.path().join("missing"), b"").unwrap();
    assert_variant(
        &Config::load_or_create(&blocked).unwrap_err(),
        &Error::Io(io::ErrorKind::Other.into()),
    );
    let long_path = temp.path().join("new").join("a".repeat(300));
    assert_variant(
        &Config::load_or_create(&long_path).unwrap_err(),
        &Error::Io(io::ErrorKind::Other.into()),
    );
    let mut invalid = Config::generate().unwrap();
    invalid.device_name.clear();
    std::fs::write(&path, toml::to_string_pretty(&invalid).unwrap()).unwrap();
    assert_variant(
        &Config::load(&path).unwrap_err(),
        &Error::Validation {
            key: "device_name",
            value: String::new(),
        },
    );
}

#[test]
fn syncs_each_new_directory_parent_and_published_file_parent() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first");
    let second = first.join("second");
    let path = second.join("config.toml");
    let mut synced = Vec::new();
    Config::generate()
        .unwrap()
        .create_with_sync(&path, &mut |directory| {
            synced.push(directory.to_path_buf());
            sync_directory(directory)
        })
        .unwrap();
    let temp_parent = temp.path().parent().unwrap();
    assert_eq!(
        synced,
        vec![
            temp_parent.to_path_buf(),
            temp.path().to_path_buf(),
            first,
            second
        ]
    );
    Config::load(&path).unwrap();
}

#[test]
fn propagates_parent_sync_failure_after_publication() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let error = Config::generate()
        .unwrap()
        .create_with_sync(&path, &mut |dir| {
            if dir == temp.path() {
                Err(io::Error::other("synthetic sync failure"))
            } else {
                sync_directory(dir)
            }
        });
    let error = error.unwrap_err();
    assert_variant(&error, &Error::Io(io::ErrorKind::Other.into()));
    assert!(error.to_string().contains("synthetic sync failure"));
    assert!(path.is_file());
    Config::load(&path).unwrap();
}

#[test]
fn propagates_new_directory_sync_failure_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("new").join("config.toml");
    let mut synced = Vec::<PathBuf>::new();
    let error = Config::generate()
        .unwrap()
        .create_with_sync(&path, &mut |dir| {
            synced.push(dir.to_path_buf());
            if dir == temp.path() {
                Err(io::Error::other("synthetic sync failure"))
            } else {
                sync_directory(dir)
            }
        });
    assert_variant(&error.unwrap_err(), &Error::Io(io::ErrorKind::Other.into()));
    assert_eq!(synced.last().map(PathBuf::as_path), Some(temp.path()));
    assert!(!path.exists());
}
