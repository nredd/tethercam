//! The live-view object: a small Sony header in front of a baseline JPEG.
//!
//! `GetObject` on handle `0xFFFFC002` returns an object that starts with two little-endian
//! `u32`s, the offset and size of the JPEG inside the object. 3.00 bodies append the offset and
//! size of a focus-frame block to the header; the JPEG fields come first in both generations, so
//! one parser serves both. The frame is never decoded here.
//!
//! References:
//! - `watsonmw/alphawire` `src/aw/aw-control.c`, `PTP_GetLiveViewImage`
//! - libgphoto2 `camlibs/ptp2/library.c`, Sony live view (uses the offset, checks for `FFD8`)

use super::error::LiveViewError;
use crate::ptp::Reader;

/// Upper bound on a single Sony live-view `GetObject` (`0xFFFFC002`) response (8 MiB).
pub(super) const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Bytes of the header both generations share: JPEG offset and JPEG size.
const HEADER_LEN: usize = 8;

/// Minimum bytes of a `V300` live-view header: JPEG offset/size plus focus-frame offset/size.
const V300_HEADER_LEN: usize = 16;

/// The JPEG start-of-image marker.
const SOI: [u8; 2] = [0xFF, 0xD8];

/// Parsed header of a Sony live-view object (`0xFFFFC002`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LiveViewHeader {
    /// Byte offset of the JPEG payload from the start of the object.
    pub jpeg_offset: u32,
    /// Byte length of the JPEG payload.
    pub jpeg_size: u32,
    /// `V300` focus-frame block byte offset.
    pub focus_offset: u32,
    /// `V300` focus-frame block byte length (`0` when absent).
    pub focus_size: u32,
}

fn check_slice(
    bytes: &[u8], min_header: usize, offset: u32, size: u32,
) -> Result<(usize, usize, &[u8]), LiveViewError> {
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let length = usize::try_from(size).unwrap_or(usize::MAX);
    if start < min_header {
        return Err(LiveViewError::OffsetInsideHeader(offset));
    }
    let end = start.saturating_add(length);
    let slice = bytes.get(start..end).ok_or(LiveViewError::OutOfBounds {
        offset,
        size,
        len: bytes.len(),
    })?;
    Ok((start, end, slice))
}

fn check_jpeg(
    bytes: &[u8], min_header: usize, offset: u32, size: u32,
) -> Result<(usize, usize, &[u8]), LiveViewError> {
    let (start, end, slice) = check_slice(bytes, min_header, offset, size)?;
    if !slice.starts_with(&SOI) {
        return Err(LiveViewError::NotJpeg);
    }
    Ok((start, end, slice))
}

fn decode_live_view_parts(object: &[u8]) -> Result<(usize, usize, &[u8]), LiveViewError> {
    let len = object.len();
    if len > MAX_RESPONSE_BYTES {
        return Err(LiveViewError::TooLarge {
            len,
            limit: MAX_RESPONSE_BYTES,
        });
    }
    let mut reader = Reader::new(object);
    let (Ok(offset), Ok(size)) = (reader.u32(), reader.u32()) else {
        return Err(LiveViewError::Truncated(len));
    };
    check_jpeg(object, HEADER_LEN, offset, size)
}

/// Validates a Sony live-view object and returns the borrowed JPEG payload slice.
pub(super) fn decode_live_view_slice(object: &[u8]) -> Result<&[u8], LiveViewError> {
    decode_live_view_parts(object).map(|(_, _, slice)| slice)
}

/// Validates and decodes a Sony `V300` 16-byte live-view object header (`jpeg_offset`,
/// `jpeg_size`, `focus_offset`, `focus_size`) and checks payload bounds and JPEG `SOI`.
///
/// # Errors
///
/// [`LiveViewError`] when the header is shorter than 16 bytes, the JPEG or non-empty focus block
/// offset lies inside the header, either block exceeds the object, or the JPEG payload does
/// not begin with `0xFF 0xD8`. Never panics.
pub fn parse_v300_live_view_header(bytes: &[u8]) -> Result<LiveViewHeader, LiveViewError> {
    let len = bytes.len();
    let mut reader = Reader::new(bytes);
    let (Ok(jpeg_offset), Ok(jpeg_size), Ok(focus_offset), Ok(focus_size)) =
        (reader.u32(), reader.u32(), reader.u32(), reader.u32())
    else {
        return Err(LiveViewError::Truncated(len));
    };
    let _ = check_jpeg(bytes, V300_HEADER_LEN, jpeg_offset, jpeg_size)?;
    if focus_size > 0 {
        let _ = check_slice(bytes, V300_HEADER_LEN, focus_offset, focus_size)?;
    }
    Ok(LiveViewHeader {
        jpeg_offset,
        jpeg_size,
        focus_offset,
        focus_size,
    })
}

/// Turns a live-view object into its JPEG, reusing the object's allocation.
///
/// # Errors
///
/// [`LiveViewError::TooLarge`] when the object exceeds 8 MiB, or another [`LiveViewError`] when
/// the header is missing, inconsistent with the object, or the payload is not a JPEG. Never
/// panics.
pub fn extract_jpeg(mut object: Vec<u8>) -> Result<Vec<u8>, LiveViewError> {
    let (start, end, _) = decode_live_view_parts(&object)?;
    object.truncate(end);
    object.drain(..start);
    Ok(object)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn object(offset: u32, size: u32, body: &[u8]) -> Vec<u8> {
        let mut out = offset.to_le_bytes().to_vec();
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn strips_a_minimal_header() {
        let jpeg = [0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let bytes = object(8, 7, &jpeg);
        assert_eq!(extract_jpeg(bytes).unwrap(), jpeg);
    }

    #[test]
    fn skips_a_longer_header_and_trailing_data() {
        let jpeg = [0xFF, 0xD8, 9, 0xFF, 0xD9];
        let mut body = vec![0xEE; 8];
        body.extend_from_slice(&jpeg);
        body.extend_from_slice(&[0xAA; 6]);
        assert_eq!(extract_jpeg(object(16, 5, &body)).unwrap(), jpeg);
    }

    #[test]
    fn rejects_malformed_objects() {
        assert_eq!(
            extract_jpeg(vec![1, 2, 3]),
            Err(LiveViewError::Truncated(3))
        );
        assert_eq!(
            extract_jpeg(object(4, 2, &[0xFF, 0xD8])),
            Err(LiveViewError::OffsetInsideHeader(4))
        );
        assert_eq!(
            extract_jpeg(object(8, 9, &[0xFF, 0xD8])),
            Err(LiveViewError::OutOfBounds {
                offset: 8,
                size: 9,
                len: 10
            })
        );
        assert_eq!(
            extract_jpeg(object(u32::MAX, u32::MAX, &[0xFF, 0xD8])),
            Err(LiveViewError::OutOfBounds {
                offset: u32::MAX,
                size: u32::MAX,
                len: 10
            })
        );
        assert_eq!(
            extract_jpeg(object(8, 2, &[0x00, 0x01])),
            Err(LiveViewError::NotJpeg)
        );
        assert_eq!(extract_jpeg(object(8, 0, &[])), Err(LiveViewError::NotJpeg));
    }

    #[test]
    fn rejects_oversized_objects_and_accepts_exact_limit() {
        let jpeg = [0xFF, 0xD8, 1, 2, 0xFF, 0xD9];
        let mut at_limit = object(8, 6, &jpeg);
        at_limit.resize(MAX_RESPONSE_BYTES, 0);
        assert_eq!(extract_jpeg(at_limit).unwrap(), jpeg);

        let oversized = vec![0u8; MAX_RESPONSE_BYTES + 1];
        let err = extract_jpeg(oversized).unwrap_err();
        assert_eq!(
            err,
            LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            }
        );
        let msg = err.to_string();
        assert!(msg.contains(&(MAX_RESPONSE_BYTES + 1).to_string()));
        assert!(msg.contains(&MAX_RESPONSE_BYTES.to_string()));
    }

    proptest! {
        #[test]
        fn never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = extract_jpeg(bytes.clone());
            let _ = parse_v300_live_view_header(&bytes);
        }
    }

    fn v300_object(
        jpeg_offset: u32, jpeg_size: u32, focus_offset: u32, focus_size: u32, body: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&jpeg_offset.to_le_bytes());
        out.extend_from_slice(&jpeg_size.to_le_bytes());
        out.extend_from_slice(&focus_offset.to_le_bytes());
        out.extend_from_slice(&focus_size.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn parses_v300_header_with_and_without_focus_block() {
        let jpeg = [0xFF, 0xD8, 1, 2, 0xFF, 0xD9];
        let empty_focus = v300_object(16, 6, 22, 0, &jpeg);
        assert_eq!(
            parse_v300_live_view_header(&empty_focus),
            Ok(LiveViewHeader {
                jpeg_offset: 16,
                jpeg_size: 6,
                focus_offset: 22,
                focus_size: 0,
            })
        );
        assert_eq!(extract_jpeg(empty_focus).unwrap(), jpeg);

        let mut body = jpeg.to_vec();
        body.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        let with_focus = v300_object(16, 6, 22, 4, &body);
        assert_eq!(
            parse_v300_live_view_header(&with_focus),
            Ok(LiveViewHeader {
                jpeg_offset: 16,
                jpeg_size: 6,
                focus_offset: 22,
                focus_size: 4,
            })
        );
        assert_eq!(extract_jpeg(with_focus).unwrap(), jpeg);
    }

    #[test]
    fn rejects_malformed_v300_headers() {
        assert_eq!(
            parse_v300_live_view_header(&[0; 15]),
            Err(LiveViewError::Truncated(15))
        );
        assert_eq!(
            parse_v300_live_view_header(&v300_object(8, 2, 0, 0, &[0xFF, 0xD8])),
            Err(LiveViewError::OffsetInsideHeader(8))
        );
        assert_eq!(
            parse_v300_live_view_header(&v300_object(16, 10, 0, 0, &[0xFF, 0xD8])),
            Err(LiveViewError::OutOfBounds {
                offset: 16,
                size: 10,
                len: 18
            })
        );
        assert_eq!(
            parse_v300_live_view_header(&v300_object(16, 2, 0, 0, &[0x00, 0x01])),
            Err(LiveViewError::NotJpeg)
        );
        assert_eq!(
            parse_v300_live_view_header(&v300_object(16, 2, 12, 4, &[0xFF, 0xD8, 0, 0])),
            Err(LiveViewError::OffsetInsideHeader(12))
        );
        assert_eq!(
            parse_v300_live_view_header(&v300_object(16, 2, 18, 9, &[0xFF, 0xD8])),
            Err(LiveViewError::OutOfBounds {
                offset: 18,
                size: 9,
                len: 18
            })
        );
    }
}
