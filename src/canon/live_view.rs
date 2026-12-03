//! Total live-view JPEG validator for Canon EOS `GetViewFinderData` (`0x9153`).
//!
//! Unlike Sony's wrapped live-view object, Canon EOS `GetViewFinderData` returns raw JPEG bytes
//! directly, optionally padded with trailing NUL bytes after the `EOI` marker (`0xFF 0xD9`).
//! [`validate_live_view_jpeg`] enforces [`MAX_LIVE_VIEW_BYTES`], checks `SOI` (`0xFF 0xD8`) and
//! `EOI` (`0xFF 0xD9`), trims any trailing zero padding in place, and never panics on any input.
//!
//! References:
//! - ITU-T T.81 (JPEG `SOI`/`EOI` markers)
//! - `libgphoto2` `camlibs/ptp2/library.c`, Canon EOS viewfinder capture

use super::error::LiveViewError;

/// Upper bound on a single Canon EOS live-view JPEG frame (4 MiB).
pub const MAX_LIVE_VIEW_BYTES: usize = 4 * 1024 * 1024;

/// Minimum length of a JPEG containing `SOI` and `EOI`.
const MIN_JPEG_LEN: usize = 4;

/// JPEG start-of-image marker (`0xFF 0xD8`).
const SOI: [u8; 2] = [0xFF, 0xD8];

/// JPEG end-of-image marker (`0xFF 0xD9`).
const EOI: [u8; 2] = [0xFF, 0xD9];

/// Validates a Canon EOS live-view payload as a bounded JPEG (`SOI` + `EOI`), trimming any
/// trailing zero padding in place.
///
/// Total over arbitrary byte vectors: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError`] when the frame exceeds [`MAX_LIVE_VIEW_BYTES`], is shorter than 4 bytes,
/// or lacks `SOI` or `EOI`.
pub fn validate_live_view_jpeg(mut bytes: Vec<u8>) -> Result<Vec<u8>, LiveViewError> {
    if bytes.len() > MAX_LIVE_VIEW_BYTES {
        return Err(LiveViewError::TooLarge {
            len: bytes.len(),
            limit: MAX_LIVE_VIEW_BYTES,
        });
    }
    if bytes.len() < MIN_JPEG_LEN {
        return Err(LiveViewError::Truncated(bytes.len()));
    }
    if !bytes.starts_with(&SOI) {
        return Err(LiveViewError::MissingSoi);
    }
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.len() < MIN_JPEG_LEN || !bytes.ends_with(&EOI) {
        return Err(LiveViewError::MissingEoi);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn accepts_valid_and_zero_padded_jpegs() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x02, 0xFF, 0xD9];
        assert_eq!(validate_live_view_jpeg(jpeg.clone()), Ok(jpeg.clone()));

        let mut padded = jpeg.clone();
        padded.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert_eq!(validate_live_view_jpeg(padded), Ok(jpeg));
    }

    #[test]
    fn rejects_oversized_truncated_and_markerless_frames() {
        let oversized = vec![0xFF; MAX_LIVE_VIEW_BYTES + 1];
        assert_eq!(
            validate_live_view_jpeg(oversized),
            Err(LiveViewError::TooLarge {
                len: MAX_LIVE_VIEW_BYTES + 1,
                limit: MAX_LIVE_VIEW_BYTES,
            })
        );
        assert_eq!(
            validate_live_view_jpeg(vec![0xFF, 0xD8, 0xFF]),
            Err(LiveViewError::Truncated(3))
        );
        assert_eq!(
            validate_live_view_jpeg(vec![0x00, 0xD8, 0xFF, 0xD9]),
            Err(LiveViewError::MissingSoi)
        );
        assert_eq!(
            validate_live_view_jpeg(vec![0xFF, 0xD8, 0x00, 0x00]),
            Err(LiveViewError::MissingEoi)
        );
        assert_eq!(
            validate_live_view_jpeg(vec![0xFF, 0xD8, 0x12, 0x34]),
            Err(LiveViewError::MissingEoi)
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = validate_live_view_jpeg(bytes);
        }
    }
}
