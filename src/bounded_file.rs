//! Bounded no-follow reader for local regular files (configuration files, simulator fixtures,
//! ONNX models and TLS CA bundles).
//!
//! Opens files with `O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK` on Unix, verifies via
//! `fstat` that the opened descriptor is a regular file within the caller's byte limit, and caps
//! the allocation to `max_bytes` bytes. A one-byte stack probe proves EOF after a full read.
//!
//! References:
//! - POSIX `open(2)` (`O_NOFOLLOW`, `O_NONBLOCK`, `O_CLOEXEC`) and `fstat(2)`
//! - `docs/architecture.md`, object detection core contract

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::Path;

/// Errors returned while safely opening or reading a bounded local regular file.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FileReadError {
    /// Underlying filesystem or stream I/O failed.
    #[error("file I/O failed: {0}")]
    Io(io::Error),
    /// The path resolved to a symlink, directory, FIFO, or other non-regular file.
    #[error("not a regular file")]
    NonRegularFile,
    /// The file or byte stream exceeded `max_bytes`.
    #[error("file exceeds {max_bytes} bytes")]
    TooLarge {
        /// Configured upper bound in bytes.
        max_bytes: usize,
    },
}

/// Safely open and read a local regular non-symlink file up to `max_bytes`.
pub(crate) fn read_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, FileReadError> {
    let file = open_regular_nofollow(path)?;
    read_opened_regular_file(&file, max_bytes)
}

/// Verify via `fstat` that an opened descriptor is a regular file and read up to `max_bytes`.
pub(crate) fn read_opened_regular_file(
    file: &File, max_bytes: usize,
) -> Result<Vec<u8>, FileReadError> {
    read_opened_file(file, max_bytes, File::metadata)
}

fn regular_file_metadata(
    file: &File, metadata: fn(&File) -> io::Result<Metadata>,
) -> Result<Metadata, FileReadError> {
    let meta = metadata(file).map_err(FileReadError::Io)?;
    if !meta.is_file() {
        return Err(FileReadError::NonRegularFile);
    }
    Ok(meta)
}

fn read_opened_file(
    mut file: &File, max_bytes: usize, metadata: fn(&File) -> io::Result<Metadata>,
) -> Result<Vec<u8>, FileReadError> {
    let meta = regular_file_metadata(file, metadata)?;
    if meta.len() > u64::try_from(max_bytes).unwrap_or(u64::MAX) {
        return Err(FileReadError::TooLarge { max_bytes });
    }
    read_bounded(&mut file, max_bytes)
}

/// Open a local regular file without following symlinks or blocking on FIFOs.
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, FileReadError> {
    let file: File = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, open};
            match open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => fd.into(),
                Err(rustix::io::Errno::LOOP) => return Err(FileReadError::NonRegularFile),
                Err(err) => return Err(FileReadError::Io(io::Error::from(err))),
            }
        }
        #[cfg(not(unix))]
        {
            let meta = std::fs::symlink_metadata(path).map_err(FileReadError::Io)?;
            if !meta.is_file() {
                return Err(FileReadError::NonRegularFile);
            }
            File::open(path).map_err(FileReadError::Io)?
        }
    };
    let _ = regular_file_metadata(&file, File::metadata)?;
    Ok(file)
}

/// Read up to `max_bytes` from `reader`, failing if the stream yields more bytes (for example a
/// file that grew after `fstat`). Partial reads are zeroized on error.
fn read_bounded(reader: &mut dyn Read, max_bytes: usize) -> Result<Vec<u8>, FileReadError> {
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    reader
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(FileReadError::Io)?;
    if bytes.len() == max_bytes {
        let mut probe = [0_u8; 1];
        if reader.read(&mut probe).map_err(FileReadError::Io)? != 0 {
            return Err(FileReadError::TooLarge { max_bytes });
        }
    }
    Ok(std::mem::take(&mut *bytes))
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn reads_to_eof_when_file_changes_after_stat() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(5).unwrap();
        let result = read_opened_file(&file, 5, |file| {
            let before = file.metadata().unwrap();
            file.set_len(6).unwrap();
            Ok(before)
        });
        assert!(matches!(
            result,
            Err(FileReadError::TooLarge { max_bytes: 5 })
        ));

        let file = tempfile::tempfile().unwrap();
        file.set_len(5).unwrap();
        let bytes = read_opened_file(&file, 5, |file| {
            let before = file.metadata().unwrap();
            file.set_len(3).unwrap();
            Ok(before)
        })
        .unwrap();
        assert_eq!(bytes, [0; 3]);
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }

    struct ProbeFailure(bool);

    impl Read for ProbeFailure {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 {
                return Err(io::Error::other("probe failed"));
            }
            self.0 = true;
            buf.fill(0);
            Ok(buf.len())
        }
    }

    #[test]
    fn reads_regular_file_and_rejects_oversized_nonregular_and_io_errors() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("sample.bin");
        std::fs::write(&file_path, b"abcdef").unwrap();

        assert_eq!(read_regular_file(&file_path, 6).unwrap(), b"abcdef");
        assert!(matches!(
            read_regular_file(&file_path, 5),
            Err(FileReadError::TooLarge { max_bytes: 5 })
        ));
        assert!(matches!(
            read_regular_file(dir.path(), 64),
            Err(FileReadError::NonRegularFile)
        ));
        assert!(matches!(
            read_regular_file(&dir.path().join("missing.bin"), 64),
            Err(FileReadError::Io(_))
        ));

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.bin");
            std::os::unix::fs::symlink(&file_path, &link_path).unwrap();
            assert!(matches!(
                read_regular_file(&link_path, 64),
                Err(FileReadError::NonRegularFile)
            ));

            let fifo_path = dir.path().join("pipe.fifo");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo_path)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(matches!(
                read_regular_file(&fifo_path, 64),
                Err(FileReadError::NonRegularFile)
            ));
        }

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"abc").unwrap();
        let opened = File::open(tmp.path()).unwrap();
        assert!(matches!(
            read_opened_file(&opened, 10, |_| Err(io::Error::other("fstat"))),
            Err(FileReadError::Io(_))
        ));
        let mut growing = Cursor::new(b"123456");
        assert!(matches!(
            read_bounded(&mut growing, 5),
            Err(FileReadError::TooLarge { max_bytes: 5 })
        ));
        assert_eq!(growing.position(), 6);
        assert_eq!(
            read_bounded(&mut Cursor::new(b"12345"), 5).unwrap(),
            b"12345"
        );
        assert_eq!(read_bounded(&mut Cursor::new(b"123"), 5).unwrap(), b"123");
        assert!(matches!(
            read_bounded(&mut ProbeFailure(false), 5),
            Err(FileReadError::Io(_))
        ));
        assert!(matches!(
            read_bounded(&mut FailingReader, 10),
            Err(FileReadError::Io(_))
        ));

        let io_err = FileReadError::Io(io::Error::other("boom"));
        assert!(io_err.to_string().contains("boom"));
        assert!(std::error::Error::source(&io_err).is_none());
        assert_eq!(
            FileReadError::NonRegularFile.to_string(),
            "not a regular file"
        );
        assert_eq!(
            FileReadError::TooLarge { max_bytes: 5 }.to_string(),
            "file exceeds 5 bytes"
        );
    }
}
