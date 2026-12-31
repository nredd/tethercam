//! Total live-view decoder for Canon EOS `GetViewFinderData` (`0x9153`).
//!
//! The response is not a bare JPEG: it is a sequence of segments, each a little-endian
//! `u32` length (including its own 8-byte header), a `u32` type, and `length - 8` payload bytes.
//! Types `1` and `11` carry the JPEG preview; other types (for example `9` movie-mode raw
//! and `17` histogram) are skipped. [`decode_live_view_frame`] walks the segments, returns the
//! first JPEG segment validated by [`validate_live_view_jpeg`] (`SOI`, `EOI`, trailing NUL
//! padding trimmed, [`MAX_LIVE_VIEW_BYTES`]), and never panics on any input.
//!
//! References:
//! - ITU-T T.81 (JPEG `SOI`/`EOI` markers)
//! - `libgphoto2` `camlibs/ptp2/library.c`, Canon EOS viewfinder capture (segment loop)

use super::error::LiveViewError;
use crate::ptp::Reader;

/// Upper bound on a single Canon EOS live-view JPEG frame (4 MiB).
pub const MAX_LIVE_VIEW_BYTES: usize = 4 * 1024 * 1024;

/// Budget for the whole response, including headers and non-image segments.
pub(super) const MAX_RESPONSE_BYTES: usize = 2 * MAX_LIVE_VIEW_BYTES;

/// Minimum length of a JPEG containing `SOI` and `EOI`.
const MIN_JPEG_LEN: usize = 4;

/// Size of a segment header: `u32` length plus `u32` type.
const SEGMENT_HEADER_LEN: usize = 8;

/// Segment type carrying a regular JPEG preview.
const SEGMENT_JPEG: u32 = 1;

/// Segment type carrying a JPEG preview on newer bodies.
const SEGMENT_JPEG_ALT: u32 = 11;

/// JPEG start-of-image marker (`0xFF 0xD8`).
const SOI: [u8; 2] = [0xFF, 0xD8];

/// JPEG end-of-image marker (`0xFF 0xD9`).
const EOI: [u8; 2] = [0xFF, 0xD9];

/// Decodes a `GetViewFinderData` response into a borrowed slice of the first JPEG segment's
/// validated bytes.
pub(super) fn decode_live_view_slice(data: &[u8]) -> Result<&[u8], LiveViewError> {
    if data.len() > MAX_RESPONSE_BYTES {
        return Err(LiveViewError::TooLarge {
            len: data.len(),
            limit: MAX_RESPONSE_BYTES,
        });
    }
    let mut rest = data;
    while !rest.is_empty() {
        let mut reader = Reader::new(rest);
        let (Ok(len), Ok(kind)) = (reader.u32(), reader.u32()) else {
            return Err(LiveViewError::SegmentHeaderTruncated {
                remaining: rest.len(),
            });
        };
        let segment_len = usize::try_from(len).unwrap_or(usize::MAX);
        if segment_len < SEGMENT_HEADER_LEN {
            return Err(LiveViewError::InvalidSegmentLength { len });
        }
        let Some((segment, tail)) = rest.split_at_checked(segment_len) else {
            return Err(LiveViewError::SegmentOverrun {
                len,
                remaining: rest.len(),
            });
        };
        if kind == SEGMENT_JPEG || kind == SEGMENT_JPEG_ALT {
            let payload = segment.get(SEGMENT_HEADER_LEN..).unwrap_or_default();
            return validated_jpeg(payload);
        }
        rest = tail;
    }
    Err(LiveViewError::NoJpegSegment)
}

/// Decodes a `GetViewFinderData` response into the first JPEG segment's validated bytes.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`LiveViewError::TooLarge`] when the supplied buffered response exceeds 8 MiB,
/// [`LiveViewError::SegmentHeaderTruncated`], [`LiveViewError::InvalidSegmentLength`] or
/// [`LiveViewError::SegmentOverrun`] for malformed framing before a JPEG segment is found,
/// [`LiveViewError::NoJpegSegment`] when none exists, or any [`validate_live_view_jpeg`] error
/// for the JPEG segment payload.
pub fn decode_live_view_frame(data: &[u8]) -> Result<Vec<u8>, LiveViewError> {
    decode_live_view_slice(data).map(<[u8]>::to_vec)
}

/// Validates a Canon EOS live-view payload as a bounded JPEG (`SOI` + `EOI`), trimming any
/// trailing zero padding. Inputs including padding may not exceed 8 MiB.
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

    use super::super::sim::encode_segment;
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
    fn standalone_padding_does_not_pin_allocation() {
        let mut padded = jpeg();
        padded.resize(MAX_RESPONSE_BYTES + 1, 0);
        assert_eq!(
            validate_live_view_jpeg(padded.clone()),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES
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

    fn jpeg() -> Vec<u8> {
        vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x02, 0xFF, 0xD9]
    }

    #[test]
    fn decodes_first_jpeg_segment_skipping_other_types() {
        for kind in [1, 11] {
            let mut data = encode_segment(17, &[0; 4]);
            data.extend(encode_segment(9, &[1, 2, 3]));
            let mut padded = jpeg();
            padded.extend_from_slice(&[0, 0]);
            data.extend(encode_segment(kind, &padded));
            data.extend(encode_segment(1, &[0xFF]));
            data.extend_from_slice(&[0xEE; 3]);
            assert_eq!(decode_live_view_frame(&data), Ok(jpeg()));
        }
    }

    #[test]
    fn rejects_malformed_segment_framing() {
        assert_eq!(
            decode_live_view_frame(&vec![0; MAX_RESPONSE_BYTES + 1]),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );
        assert_eq!(
            decode_live_view_frame(&[]),
            Err(LiveViewError::NoJpegSegment)
        );
        assert_eq!(
            decode_live_view_frame(&encode_segment(17, &[0; 4])),
            Err(LiveViewError::NoJpegSegment)
        );
        let mut trailing = encode_segment(17, &[0; 4]);
        trailing.extend_from_slice(&[0, 0, 0]);
        assert_eq!(
            decode_live_view_frame(&trailing),
            Err(LiveViewError::SegmentHeaderTruncated { remaining: 3 })
        );
        let mut short = Vec::new();
        short.extend_from_slice(&7u32.to_le_bytes());
        short.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            decode_live_view_frame(&short),
            Err(LiveViewError::InvalidSegmentLength { len: 7 })
        );
        let mut overrun = encode_segment(1, &jpeg());
        overrun.truncate(overrun.len() - 1);
        assert_eq!(
            decode_live_view_frame(&overrun),
            Err(LiveViewError::SegmentOverrun {
                len: 16,
                remaining: 15,
            })
        );
        let mut huge = Vec::new();
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        huge.extend_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            decode_live_view_frame(&huge),
            Err(LiveViewError::SegmentOverrun {
                len: u32::MAX,
                remaining: 8,
            })
        );
    }

    #[test]
    fn jpeg_and_response_have_independent_limits() {
        let mut image = SOI.to_vec();
        image.resize(MAX_LIVE_VIEW_BYTES - 2, 1);
        image.extend(EOI);
        let mut padded = image.clone();
        padded.resize(MAX_RESPONSE_BYTES - SEGMENT_HEADER_LEN, 0);
        let mut response = encode_segment(1, &padded);
        assert_eq!(decode_live_view_frame(&response), Ok(image));
        response.push(0);
        assert_eq!(
            decode_live_view_frame(&response),
            Err(LiveViewError::TooLarge {
                len: MAX_RESPONSE_BYTES + 1,
                limit: MAX_RESPONSE_BYTES,
            })
        );

        let mut image = SOI.to_vec();
        image.resize(MAX_LIVE_VIEW_BYTES - 1, 1);
        image.extend(EOI);
        assert_eq!(
            decode_live_view_frame(&encode_segment(11, &image)),
            Err(LiveViewError::TooLarge {
                len: image.len(),
                limit: MAX_LIVE_VIEW_BYTES
            })
        );
    }

    #[test]
    fn rejects_invalid_jpeg_inside_segment() {
        assert_eq!(
            decode_live_view_frame(&encode_segment(1, &[0, 1, 2, 3])),
            Err(LiveViewError::MissingSoi)
        );
        assert_eq!(
            decode_live_view_frame(&encode_segment(1, &[])),
            Err(LiveViewError::Truncated(0))
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = decode_live_view_frame(&bytes);
            let _ = validate_live_view_jpeg(bytes);
        }

        #[test]
        fn never_panics_on_arbitrary_segments(
            segments in proptest::collection::vec(
                (prop_oneof![Just(1u32), Just(11), any::<u32>()], prop_oneof![Just(jpeg()), proptest::collection::vec(any::<u8>(), 0..64)]),
                0..8,
            ),
        ) {
            let data: Vec<u8> = segments
                .iter()
                .flat_map(|(kind, payload)| encode_segment(*kind, payload))
                .collect();
            let _ = decode_live_view_frame(&data);
        }
    }
}
