//! Total live-view JPEG validator and decoder for Fujifilm `GetThumb` / `GetObject`
//! (`0x80000001`) responses.
//!
//! Fujifilm X-series bodies serve live-view frames on virtual handle `0x80000001` as a JPEG
//! (`SOI` `0xFF 0xD8` .. `EOI` `0xFF 0xD9`), optionally followed by trailing NUL (`0x00`) padding.
//! [`decode_live_view_frame`] and [`validate_live_view_jpeg`] validate `SOI`/`EOI`, trim trailing
//! zero padding, and enforce [`MAX_LIVE_VIEW_BYTES`] (4 MiB) and the 8 MiB receive cap without
//! ever panicking on any input.
//!
//! References:
//! - ITU-T T.81 (JPEG `SOI`/`EOI` markers)
//! - `libgphoto2` `camlibs/ptp2/library.c` (`preview_object = 0x80000001`, Fujifilm live view)

use super::error::LiveViewError;

/// Upper bound on a single Fujifilm live-view JPEG frame (4 MiB).
pub const MAX_LIVE_VIEW_BYTES: usize = 4 * 1024 * 1024;

/// Budget for the received response, including trailing zero padding.
pub(super) const MAX_RESPONSE_BYTES: usize = 2 * MAX_LIVE_VIEW_BYTES;

/// Minimum length of a JPEG containing `SOI` and `EOI`.
const MIN_JPEG_LEN: usize = 4;

/// JPEG start-of-image marker (`0xFF 0xD8`).
const SOI: [u8; 2] = [0xFF, 0xD8];

/// JPEG end-of-image marker (`0xFF 0xD9`).
const EOI: [u8; 2] = [0xFF, 0xD9];

/// Decodes a borrowed Fujifilm live-view response into a validated JPEG slice.
pub(super) fn decode_live_view_slice(data: &[u8]) -> Result<&[u8], LiveViewError> {
    if data.len() > MAX_RESPONSE_BYTES {
        return Err(LiveViewError::TooLarge {
            len: data.len(),
            limit: MAX_RESPONSE_BYTES,
        });
    }
    validated_jpeg(data)
}

/// Decodes a borrowed Fujifilm live-view response into validated JPEG bytes.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError::TooLarge`] when the buffered input exceeds 8 MiB or the unpadded JPEG exceeds
/// [`MAX_LIVE_VIEW_BYTES`], [`LiveViewError::Truncated`] when shorter than 4 bytes, or
/// [`LiveViewError::MissingSoi`] / [`LiveViewError::MissingEoi`] when JPEG markers are absent.
pub fn decode_live_view_frame(data: &[u8]) -> Result<Vec<u8>, LiveViewError> {
    decode_live_view_slice(data).map(<[u8]>::to_vec)
}

/// Validates an owned Fujifilm live-view payload as a bounded JPEG (`SOI` + `EOI`), trimming any
/// trailing zero padding and compacting spare capacity. Inputs including padding may not exceed
/// 8 MiB.
///
/// Total over arbitrary byte vectors: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError`] when the frame exceeds limits, is shorter than 4 bytes, or lacks `SOI` or
/// `EOI`.
pub fn validate_live_view_jpeg(mut bytes: Vec<u8>) -> Result<Vec<u8>, LiveViewError> {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(LiveViewError::TooLarge {
            len: bytes.len(),
            limit: MAX_RESPONSE_BYTES,
        });
    }
    bytes.truncate(validated_jpeg(&bytes)?.len());
    if bytes.capacity() == bytes.len() {
        Ok(bytes)
    } else {
        Ok(bytes.as_slice().to_vec())
    }
}

fn validated_jpeg(mut bytes: &[u8]) -> Result<&[u8], LiveViewError> {
    let received_len = bytes.len();
    while let Some(prefix) = bytes.strip_suffix(&[0]) {
        bytes = prefix;
    }
    if bytes.len() > MAX_LIVE_VIEW_BYTES {
        return Err(LiveViewError::TooLarge {
            len: bytes.len(),
            limit: MAX_LIVE_VIEW_BYTES,
        });
    }
    if received_len < MIN_JPEG_LEN {
        return Err(LiveViewError::Truncated(received_len));
    }
    if !bytes.starts_with(&SOI) {
        return Err(LiveViewError::MissingSoi);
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

    fn jpeg() -> Vec<u8> {
        vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x02, 0xFF, 0xD9]
    }

    #[test]
    fn accepts_valid_and_zero_padded_jpegs() {
        let frame = jpeg();
        assert_eq!(decode_live_view_frame(&frame), Ok(frame.clone()));
        assert_eq!(validate_live_view_jpeg(frame.clone()), Ok(frame.clone()));

        let mut padded = frame.clone();
        padded.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert_eq!(decode_live_view_frame(&padded), Ok(frame.clone()));
        assert_eq!(validate_live_view_jpeg(padded), Ok(frame));
    }

    #[test]
    fn standalone_padding_does_not_pin_allocation() {
        let mut padded = jpeg();
        padded.resize(MAX_RESPONSE_BYTES + 1, 0);
        assert_eq!(
            decode_live_view_frame(&padded),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );
        assert_eq!(
            validate_live_view_jpeg(padded.clone()),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );
        padded.pop();
        let result = validate_live_view_jpeg(padded).unwrap();
        assert_eq!(result, jpeg());
        assert_eq!(result.capacity(), result.len());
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
            decode_live_view_frame(&[0xFF, 0xD8, 0xFF]),
            Err(LiveViewError::Truncated(3))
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

    #[test]
    fn jpeg_and_response_have_independent_limits() {
        let mut image = SOI.to_vec();
        image.resize(MAX_LIVE_VIEW_BYTES - 2, 1);
        image.extend(EOI);
        let mut padded = image.clone();
        padded.resize(MAX_RESPONSE_BYTES, 0);
        assert_eq!(decode_live_view_frame(&padded), Ok(image));

        let mut too_big_jpeg = SOI.to_vec();
        too_big_jpeg.resize(MAX_LIVE_VIEW_BYTES - 1, 1);
        too_big_jpeg.extend(EOI);
        assert_eq!(
            decode_live_view_frame(&too_big_jpeg),
            Err(LiveViewError::TooLarge {
                len: too_big_jpeg.len(),
                limit: MAX_LIVE_VIEW_BYTES,
            })
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = decode_live_view_frame(&bytes);
            let _ = validate_live_view_jpeg(bytes);
        }
    }
}
