//! Total live-view decoder for Nikon `GetLiveViewImg` (`0x9203`).
//!
//! Nikon bodies prepend a proprietary live-view status header (commonly 128 bytes on earlier
//! DSLRs or 384 bytes on newer bodies) in front of the JPEG payload returned by
//! `GetLiveViewImg` (`0x9203`), and USB bulk transfers may include trailing NUL padding.
//! [`decode_live_view_frame`] caps the full response at 8 MiB, locates the JPEG `SOI` marker
//! (`0xFF 0xD8`) within [`MAX_LIVE_VIEW_HEADER_BYTES`], and validates the frame with
//! [`validate_live_view_jpeg`] (`EOI` `0xFF 0xD9`, trailing NUL padding trimmed,
//! [`MAX_LIVE_VIEW_BYTES`]) without ever panicking.
//!
//! References:
//! - ITU-T T.81 (JPEG `SOI`/`EOI` markers)
//! - `libgphoto2` `camlibs/ptp2/library.c`, Nikon live-view preview extraction (`SOI` scan)

use super::error::LiveViewError;

/// Upper bound on a single Nikon live-view JPEG frame (4 MiB).
pub const MAX_LIVE_VIEW_BYTES: usize = 4 * 1024 * 1024;

/// Maximum permitted Nikon live-view metadata header preceding the JPEG `SOI` marker (4 KiB).
pub const MAX_LIVE_VIEW_HEADER_BYTES: usize = 4096;

/// Budget for the whole `GetLiveViewImg` response, including the Nikon header and padding.
pub(super) const MAX_RESPONSE_BYTES: usize = 2 * MAX_LIVE_VIEW_BYTES;

/// Minimum length of a JPEG containing `SOI` and `EOI`.
const MIN_JPEG_LEN: usize = 4;

/// JPEG start-of-image marker (`0xFF 0xD8`).
const SOI: [u8; 2] = [0xFF, 0xD8];

/// JPEG end-of-image marker (`0xFF 0xD9`).
const EOI: [u8; 2] = [0xFF, 0xD9];

/// Decodes a Nikon `GetLiveViewImg` (`0x9203`) response into a borrowed JPEG slice.
pub(super) fn decode_live_view_slice(data: &[u8]) -> Result<&[u8], LiveViewError> {
    if data.len() > MAX_RESPONSE_BYTES {
        return Err(LiveViewError::TooLarge {
            len: data.len(),
            limit: MAX_RESPONSE_BYTES,
        });
    }
    if data.len() < MIN_JPEG_LEN {
        return Err(LiveViewError::Truncated(data.len()));
    }
    let Some(soi_offset) = find_soi(data) else {
        return Err(LiveViewError::MissingSoi);
    };
    if soi_offset > MAX_LIVE_VIEW_HEADER_BYTES {
        return Err(LiveViewError::HeaderTooLarge {
            offset: soi_offset,
            limit: MAX_LIVE_VIEW_HEADER_BYTES,
        });
    }
    let payload = data.get(soi_offset..).unwrap_or_default();
    validated_jpeg(payload)
}

/// Decodes a Nikon `GetLiveViewImg` (`0x9203`) response by stripping the Nikon live-view
/// header and validating the bounded JPEG payload.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError::TooLarge`] when the response exceeds 8 MiB or the extracted JPEG exceeds
/// [`MAX_LIVE_VIEW_BYTES`], [`LiveViewError::Truncated`] when shorter than 4 bytes,
/// [`LiveViewError::MissingSoi`] when no `0xFF 0xD8` marker is present,
/// [`LiveViewError::HeaderTooLarge`] when `SOI` appears past [`MAX_LIVE_VIEW_HEADER_BYTES`],
/// or [`LiveViewError::MissingEoi`] when the JPEG lacks a trailing `0xFF 0xD9`.
pub fn decode_live_view_frame(data: &[u8]) -> Result<Vec<u8>, LiveViewError> {
    decode_live_view_slice(data).map(<[u8]>::to_vec)
}

/// Validates a bare Nikon live-view JPEG payload (`SOI` + `EOI`), trimming any trailing zero
/// padding. Inputs including padding may not exceed 8 MiB.
///
/// Total over arbitrary byte vectors: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError`] when the frame without padding exceeds [`MAX_LIVE_VIEW_BYTES`], is
/// shorter than 4 bytes, or lacks `SOI` or `EOI`.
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

fn find_soi(data: &[u8]) -> Option<usize> {
    let mut offset = 0;
    while let Some(rel) = data
        .get(offset..)
        .and_then(|tail| crate::find_byte(tail, 0xFF))
    {
        let pos = offset + rel;
        if matches!(
            data.get(pos..pos + 4),
            Some(&[0xFF, 0xD8, 0xFF, d]) if !matches!(d, 0x00 | 0xFF)
        ) {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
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
        let img = jpeg();
        assert_eq!(validate_live_view_jpeg(img.clone()), Ok(img.clone()));

        let mut padded = img.clone();
        padded.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert_eq!(validate_live_view_jpeg(padded), Ok(img));
    }

    #[test]
    fn standalone_padding_does_not_pin_allocation() {
        let mut padded = jpeg();
        padded.resize(MAX_RESPONSE_BYTES + 1, 0);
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
    fn strips_nikon_headers_including_false_soi_and_trailing_nul_padding() {
        for header_len in [0, 128, 384, MAX_LIVE_VIEW_HEADER_BYTES] {
            let mut payload = vec![0x22; header_len];
            payload.extend_from_slice(&jpeg());
            payload.extend_from_slice(&[0, 0, 0]);
            assert_eq!(decode_live_view_frame(&payload), Ok(jpeg()));
        }

        // False `0xFF 0xD8` bytes in the Nikon metadata header without a following JPEG marker
        // (`0xFF <type>`) must be skipped so the real JPEG frame is extracted cleanly.
        let mut with_false_soi = vec![
            0xFF, 0xD8, 0x12, 0x34, 0xFF, 0xD8, 0xFF, 0x00, 0xFF, 0xD8, 0xFF, 0xFF,
        ];
        with_false_soi.extend_from_slice(&jpeg());
        with_false_soi.extend_from_slice(&[0, 0]);
        assert_eq!(decode_live_view_frame(&with_false_soi), Ok(jpeg()));
    }

    #[test]
    fn soi_scan_handles_false_ff_markers_trailing_ff_and_deep_headers() {
        let mut preceded = vec![
            0x01, 0xFF, 0x00, 0xFF, 0xFF, 0xFF, 0xD8, 0xFF, 0x00, 0xFF, 0xD8, 0xFF, 0xFF,
        ];
        preceded.extend_from_slice(&jpeg());
        assert_eq!(decode_live_view_frame(&preceded), Ok(jpeg()));

        // Overlapping `0xFF` bytes: the final `0xFF` of `0xFF 0xD8 0xFF 0xFF` starts the real SOI.
        let mut overlapping = vec![0xFF, 0xD8, 0xFF];
        overlapping.extend_from_slice(&jpeg());
        assert_eq!(decode_live_view_frame(&overlapping), Ok(jpeg()));

        // False `0xFF` markers and trailing `0xFF` bytes with no valid SOI return `MissingSoi`.
        for missing in [
            vec![0xFF, 0x00, 0xFF, 0xFF],
            vec![0xFF, 0xD8, 0xFF, 0x00, 0xFF, 0xD8, 0xFF, 0xFF],
            vec![0x00, 0x00, 0x00, 0xFF],
            vec![0x00, 0xFF, 0xD8, 0xFF],
            vec![0xFF, 0x00, 0xFF, 0xFF, 0xFF],
            vec![0xFF; MAX_LIVE_VIEW_HEADER_BYTES + 16],
        ] {
            assert_eq!(
                decode_live_view_frame(&missing),
                Err(LiveViewError::MissingSoi)
            );
        }

        // Valid SOI past `MAX_LIVE_VIEW_HEADER_BYTES` preceded by `0xFF` bytes reports
        // `HeaderTooLarge`.
        let mut deep_ff = vec![0xFF; MAX_LIVE_VIEW_HEADER_BYTES + 1];
        deep_ff.extend_from_slice(&jpeg());
        assert_eq!(
            decode_live_view_frame(&deep_ff),
            Err(LiveViewError::HeaderTooLarge {
                offset: MAX_LIVE_VIEW_HEADER_BYTES + 1,
                limit: MAX_LIVE_VIEW_HEADER_BYTES,
            })
        );
    }

    #[test]
    fn rejects_oversized_truncated_and_malformed_frames() {
        assert_eq!(
            decode_live_view_frame(&vec![0; MAX_RESPONSE_BYTES + 1]),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );
        assert_eq!(
            decode_live_view_frame(&[0xFF, 0xD8, 0xFF]),
            Err(LiveViewError::Truncated(3))
        );
        assert_eq!(
            decode_live_view_frame(&[0x00, 0x01, 0x02, 0x03]),
            Err(LiveViewError::MissingSoi)
        );

        let mut deep_header = vec![0x11; MAX_LIVE_VIEW_HEADER_BYTES + 1];
        deep_header.extend_from_slice(&jpeg());
        assert_eq!(
            decode_live_view_frame(&deep_header),
            Err(LiveViewError::HeaderTooLarge {
                offset: MAX_LIVE_VIEW_HEADER_BYTES + 1,
                limit: MAX_LIVE_VIEW_HEADER_BYTES,
            })
        );

        assert_eq!(
            decode_live_view_frame(&[0x00, 0x00, 0xFF, 0xD8, 0xFF, 0xE0]),
            Err(LiveViewError::MissingEoi)
        );
        assert_eq!(
            decode_live_view_frame(&[0xFF, 0xD8, 0x12, 0x34]),
            Err(LiveViewError::MissingSoi)
        );

        assert_eq!(
            validate_live_view_jpeg(vec![0xFF; MAX_LIVE_VIEW_BYTES + 1]),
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
    }

    #[test]
    fn jpeg_and_response_have_independent_limits() {
        let mut image = vec![0xFF, 0xD8, 0xFF, 0xDB];
        image.resize(MAX_LIVE_VIEW_BYTES - 2, 1);
        image.extend(EOI);
        let mut response = vec![0xAA; 384];
        response.extend_from_slice(&image);
        response.resize(MAX_RESPONSE_BYTES, 0);
        assert_eq!(decode_live_view_frame(&response), Ok(image));
        response.push(0);
        assert_eq!(
            decode_live_view_frame(&response),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );

        let mut oversized_jpeg = vec![0xFF, 0xD8, 0xFF, 0xDB];
        oversized_jpeg.resize(MAX_LIVE_VIEW_BYTES - 1, 1);
        oversized_jpeg.extend(EOI);
        assert_eq!(
            decode_live_view_frame(&oversized_jpeg),
            Err(LiveViewError::TooLarge {
                len: oversized_jpeg.len(),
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

        #[test]
        fn never_panics_with_header_and_jpeg(
            header in proptest::collection::vec(any::<u8>(), 0..600),
            body in proptest::collection::vec(any::<u8>(), 0..128),
            tail in proptest::collection::vec(any::<u8>(), 0..32),
        ) {
            let mut buf = header;
            buf.extend_from_slice(&SOI);
            buf.extend_from_slice(&body);
            buf.extend_from_slice(&EOI);
            buf.extend_from_slice(&tail);
            let _ = decode_live_view_frame(&buf);
        }
    }
}
