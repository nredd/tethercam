//! JPEG marker-structure check, run before decoding.
//!
//! `zune-jpeg` decodes a stream that ends inside the last MCUs of the entropy-coded scan, filling
//! the missing blocks, even in strict mode. For live view a truncated frame must be dropped, not
//! shown, so the scan must be seen to end: this walks the marker structure and requires an `EOI`.
//! It also rejects undefined marker codes inside the scan (a corrupted `0xFF` escape). It does not
//! decode anything; it is total over arbitrary bytes. Known limit: a forged `FF D9` inside the scan
//! reads as an early end of image, and bytes after `EOI` are ignored, so such a frame passes.
//!
//! References:
//! - ITU-T T.81 B.1.1.2 (markers), B.1.1.5 (entropy-coded segments, byte stuffing)

use thiserror::Error;

/// Why the marker structure is not a complete JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub(crate) enum StructureError {
    /// The data does not start with `SOI` (`FF D8`).
    #[error("missing SOI marker")]
    NoSoi,
    /// The data ends before `EOI`: truncated.
    #[error("data ends at byte '{0}' before the EOI marker")]
    Truncated(usize),
    /// A marker code that cannot appear at this point.
    #[error("invalid marker 'FF {marker:02X}' at byte '{at}'")]
    BadMarker {
        /// Offset of the `0xFF`.
        at: usize,
        /// The code byte after it.
        marker: u8,
    },
    /// A segment length shorter than its own two length bytes.
    #[error("invalid segment length at byte '{0}'")]
    BadLength(usize),
}

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;

/// Verify that `jpeg` starts with `SOI` (`FF D8`) and return the offset immediately after it.
pub(crate) fn expect_soi(jpeg: &[u8]) -> Result<usize, StructureError> {
    if jpeg.get(..2) != Some(&[0xFF, SOI]) {
        return Err(StructureError::NoSoi);
    }
    Ok(2)
}

/// Advance past a marker (`FF`, optional fill `FF`s, then the code byte), returning its starting
/// offset and code byte while leaving `pos` immediately after the code byte.
pub(crate) fn next_marker(jpeg: &[u8], pos: &mut usize) -> Result<(usize, u8), StructureError> {
    let at = *pos;
    match jpeg.get(*pos) {
        Some(0xFF) => {}
        Some(&other) => return Err(StructureError::BadMarker { at, marker: other }),
        None => return Err(StructureError::Truncated(*pos)),
    }
    *pos += 1;
    let code = loop {
        match jpeg.get(*pos) {
            Some(0xFF) => *pos += 1,
            Some(&code) => break code,
            None => return Err(StructureError::Truncated(*pos)),
        }
    };
    *pos += 1;
    Ok((at, code))
}

/// Read and bounds-check a length-prefixed marker segment starting at `pos` (the 2-byte big-endian
/// length field), returning its body slice and the offset immediately after the segment.
pub(crate) fn read_segment(jpeg: &[u8], pos: usize) -> Result<(&[u8], usize), StructureError> {
    let Some((&length, after)) = jpeg.get(pos..).and_then(<[u8]>::split_first_chunk::<2>) else {
        return Err(StructureError::Truncated(pos));
    };
    let len = usize::from(u16::from_be_bytes(length));
    let Some(body_len) = len.checked_sub(2) else {
        return Err(StructureError::BadLength(pos));
    };
    let Some((body, _)) = after.split_at_checked(body_len) else {
        return Err(StructureError::Truncated(jpeg.len()));
    };
    Ok((body, pos + len))
}

/// Check that `jpeg` is `SOI`, well-formed segments and scans, then `EOI`. Bytes after `EOI` are
/// ignored.
pub(crate) fn validate(jpeg: &[u8]) -> Result<(), StructureError> {
    let mut pos = expect_soi(jpeg)?;
    loop {
        let (at, code) = next_marker(jpeg, &mut pos)?;
        match code {
            EOI => return Ok(()),
            // Standalone markers without a length: TEM, RSTn, SOI.
            0x01 | 0xD0..=0xD8 => {}
            // Everything from SOF0 to COM carries a length. Below 0xC0 (and 0x00) nothing is defined.
            0xC0..=0xFE => {
                let (_, next) = read_segment(jpeg, pos)?;
                pos = next;
                if code == SOS {
                    (_, pos) = split_entropy_data(jpeg, pos, true)?;
                }
            }
            marker => return Err(StructureError::BadMarker { at, marker }),
        }
    }
}

/// Split entropy-coded data starting at `pos` from the `FF` of the next real marker.
///
/// `FF 00` (single `FF` stuffed byte) and, when `allow_restarts` is true, `FF D0..=D7` (restart
/// markers, optionally preceded by `FF` fill bytes) stay inside the scan. Fill `FF` bytes before
/// `0x00` (`FF FF 00`) or restart markers when `allow_restarts` is false fail with
/// [`StructureError::BadMarker`]. Any other marker, after optional `FF` fill bytes, ends the scan
/// and returns `(scan, start)` where `start` is the offset of the leading `FF`.
pub(crate) fn split_entropy_data(
    jpeg: &[u8], pos: usize, allow_restarts: bool,
) -> Result<(&[u8], usize), StructureError> {
    let mut cursor = pos;
    loop {
        let Some(scan) = jpeg
            .get(cursor..)
            .and_then(|tail| crate::find_byte(tail, 0xFF))
            .and_then(|off| jpeg.get(pos..cursor + off))
        else {
            return Err(StructureError::Truncated(jpeg.len()));
        };
        let start = pos + scan.len();
        let mut marker_at = start + 1;
        while jpeg.get(marker_at) == Some(&0xFF) {
            marker_at += 1;
        }
        match jpeg.get(marker_at) {
            None => return Err(StructureError::Truncated(marker_at)),
            Some(0x00) if marker_at == start + 1 => cursor = marker_at + 1,
            Some(0x00) => {
                return Err(StructureError::BadMarker {
                    at: start,
                    marker: 0x00,
                });
            }
            Some(0xD0..=0xD7) if allow_restarts => cursor = marker_at + 1,
            Some(&marker @ 0xD0..=0xD7) => {
                return Err(StructureError::BadMarker { at: start, marker });
            }
            Some(_) => return Ok((scan, start)),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::media::jpeg::fixtures::QUADRANTS_420;

    #[test]
    fn accepts_the_fixture_and_ignores_trailing_bytes() {
        assert_eq!(validate(&QUADRANTS_420), Ok(()));
        let mut padded = QUADRANTS_420.to_vec();
        padded.extend_from_slice(&[0, 0, 0xAB]);
        assert_eq!(validate(&padded), Ok(()));
    }

    #[test]
    fn reports_the_failure_kind() {
        assert_eq!(validate(&[]), Err(StructureError::NoSoi));
        assert_eq!(validate(&[0xFF, 0xD8]), Err(StructureError::Truncated(2)));
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF]),
            Err(StructureError::Truncated(3))
        );
        assert_eq!(
            validate(&[0xFF, 0xD8, 0x12]),
            Err(StructureError::BadMarker {
                at: 2,
                marker: 0x12
            })
        );
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF, 0x7F]),
            Err(StructureError::BadMarker {
                at: 2,
                marker: 0x7F
            })
        );
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF, 0xFE]),
            Err(StructureError::Truncated(4))
        );
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF, 0xFE, 0, 1]),
            Err(StructureError::BadLength(4))
        );
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF, 0xFE, 0, 9, 1]),
            Err(StructureError::Truncated(7))
        );
        assert_eq!(validate(&[0xFF, 0xD8, 0xFF, 0xD9]), Ok(()));
        assert_eq!(
            validate(&[0xFF, 0xD8, 0xFF, 0xFF, 0x01, 0xFF, 0xD9]),
            Ok(())
        );
    }

    #[test]
    fn stuffing_restarts_and_fill_stay_inside_the_scan() {
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, // SOS, empty header
            0x12, 0xFF, 0x00, 0xFF, 0xD0, 0x34, // data: stuffed byte, RST0
            0xFF, 0xFF, 0xFF, 0xD9, // fill bytes, EOI
        ];
        assert_eq!(validate(&jpeg), Ok(()));
        let mut bad = jpeg;
        bad[8] = 0x7F; // `FF 7F` is not a marker
        assert_eq!(
            validate(&bad),
            Err(StructureError::BadMarker {
                at: 7,
                marker: 0x7F
            })
        );
    }

    #[test]
    fn truncated_scan_endings_report_exact_offset() {
        let no_ff = [
            0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, // SOS
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09,
        ];
        assert_eq!(
            validate(&no_ff),
            Err(StructureError::Truncated(no_ff.len()))
        );

        let trailing_stuffed = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF, 0x00];
        assert_eq!(
            validate(&trailing_stuffed),
            Err(StructureError::Truncated(trailing_stuffed.len()))
        );

        let trailing_rst = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF, 0xD0];
        assert_eq!(
            validate(&trailing_rst),
            Err(StructureError::Truncated(trailing_rst.len()))
        );

        let trailing_ff = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF];
        assert_eq!(
            validate(&trailing_ff),
            Err(StructureError::Truncated(trailing_ff.len()))
        );

        let trailing_fill = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF, 0xFF];
        assert_eq!(
            validate(&trailing_fill),
            Err(StructureError::Truncated(trailing_fill.len()))
        );
    }

    #[test]
    fn fill_before_zero_bad_marker_offset_and_restart_gating() {
        // Fill 0xFF bytes may precede a marker code, never stuffed 0x00 (ITU-T T.81 B.1.1.2).
        let fill_zero = [
            0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF, 0xFF, 0x00, 0xFF, 0xD9,
        ];
        assert_eq!(
            validate(&fill_zero),
            Err(StructureError::BadMarker {
                at: 7,
                marker: 0x00
            })
        );

        // Fill 0xFF bytes before an invalid marker report the offset of the leading 0xFF.
        let fill_bad = [
            0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x12, 0xFF, 0xFF, 0x7F, 0xFF, 0xD9,
        ];
        assert_eq!(
            validate(&fill_bad),
            Err(StructureError::BadMarker {
                at: 7,
                marker: 0x7F
            })
        );

        // Fill 0xFF bytes before a restart marker stay in the scan only when restarts are allowed.
        let fill_rst = [0x12, 0xFF, 0xFF, 0xD0, 0x34, 0xFF, 0xFF, 0xD9];
        assert_eq!(
            split_entropy_data(&fill_rst, 0, true),
            Ok((&[0x12, 0xFF, 0xFF, 0xD0, 0x34][..], 5))
        );
        assert_eq!(
            split_entropy_data(&fill_rst, 0, false),
            Err(StructureError::BadMarker {
                at: 1,
                marker: 0xD0
            })
        );
        assert_eq!(
            split_entropy_data(&[0x12, 0xFF, 0xD7, 0xFF, 0xD9], 0, false),
            Err(StructureError::BadMarker {
                at: 1,
                marker: 0xD7
            })
        );
        assert_eq!(
            split_entropy_data(&[0x12], 5, true),
            Err(StructureError::Truncated(1))
        );
    }

    #[test]
    fn read_segment_validates_lengths_and_bounds() {
        assert_eq!(read_segment(&[0x00, 0x02], 0), Ok((&[][..], 2)));
        assert_eq!(
            read_segment(&[0xFF, 0xFE, 0x00, 0x04, 0xAA, 0xBB, 0xCC], 2),
            Ok((&[0xAA, 0xBB][..], 6))
        );
        assert_eq!(read_segment(&[0x00], 0), Err(StructureError::Truncated(0)));
        assert_eq!(read_segment(&[0x00], 5), Err(StructureError::Truncated(5)));
        assert_eq!(
            read_segment(&[0x00, 0x00], 0),
            Err(StructureError::BadLength(0))
        );
        assert_eq!(
            read_segment(&[0x00, 0x01], 0),
            Err(StructureError::BadLength(0))
        );
        assert_eq!(
            read_segment(&[0x00, 0x05, 0xAA, 0xBB], 0),
            Err(StructureError::Truncated(4))
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(
            data in proptest::collection::vec(any::<u8>(), 0..512),
            allow_restarts: bool,
        ) {
            let _ = validate(&data);
            let _ = read_segment(&data, 0);
            let _ = split_entropy_data(&data, 0, allow_restarts);
        }

        #[test]
        fn never_panics_with_a_valid_prefix(tail in proptest::collection::vec(any::<u8>(), 0..64)) {
            let mut data = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02];
            data.extend(tail);
            let _ = validate(&data);
        }
    }
}
