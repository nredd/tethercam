//! H.264 Annex B byte stream: splitting into NAL units and reading the SPS header.
//!
//! An access unit leaves the encoder as `00 00 01` / `00 00 00 01` start codes followed by NAL
//! units. The RTP packetizer, the RTSP `DESCRIBE` response (`sprop-parameter-sets`) and the
//! tests all need to take that apart. Everything here is total: any byte slice yields a result,
//! never a panic.
//!
//! References:
//! - ITU-T H.264, Annex B "Byte stream format" and section 7.3.1 "NAL unit syntax"
//! - [RFC 6184 section 8.1](https://www.rfc-editor.org/rfc/rfc6184#section-8.1), `profile-level-id`

use std::fmt;

/// NAL unit type of a coded slice of a non-IDR picture.
pub const NAL_SLICE: u8 = 1;
/// NAL unit type of a coded slice of an IDR picture.
pub const NAL_IDR: u8 = 5;
/// NAL unit type of supplemental enhancement information.
pub const NAL_SEI: u8 = 6;
/// NAL unit type of a sequence parameter set.
pub const NAL_SPS: u8 = 7;
/// NAL unit type of a picture parameter set.
pub const NAL_PPS: u8 = 8;
/// NAL unit type of an access unit delimiter.
pub const NAL_AUD: u8 = 9;

/// Iterator over the NAL units of an Annex B byte stream, each without its start code.
///
/// Bytes before the first start code are ignored. Zero bytes that precede the next start code
/// (the leading zero of a four-byte start code, `trailing_zero_8bits`) are not part of the NAL
/// unit, and empty NAL units are skipped.
///
/// `Debug` omits the remaining bitstream bytes, reporting `remaining_bytes` instead.
#[derive(Clone)]
pub struct NalUnits<'a> {
    rest: &'a [u8],
}

impl fmt::Debug for NalUnits<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NalUnits")
            .field("remaining_bytes", &self.rest.len())
            .finish()
    }
}

/// Split `data` into NAL units. See [`NalUnits`].
#[must_use]
pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    let rest = split_at_start_code(data).map_or_else(Default::default, |(_, after)| after);
    NalUnits { rest }
}

/// Split `data` at its first `00 00 01` start code into the bytes before it and the bytes after
/// it. `None` when there is no start code.
fn split_at_start_code(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut pos = 0;
    let mut tail = data;
    loop {
        let off = crate::find_byte(tail, 0)?;
        match tail.get(off..) {
            Some([0, 0, 1, after @ ..]) => {
                return data
                    .split_at_checked(pos + off)
                    .map(|(before, _)| (before, after));
            }
            Some([0, rest @ ..]) if rest.len() >= 2 => {
                pos += off + 1;
                tail = rest;
            }
            _ => return None,
        }
    }
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        while !self.rest.is_empty() {
            let (nal, tail) =
                split_at_start_code(self.rest).unwrap_or((self.rest, <&[u8]>::default()));
            self.rest = tail;
            let end = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            if let Some(trimmed) = nal.get(..end).filter(|n| !n.is_empty()) {
                return Some(trimmed);
            }
        }
        None
    }
}

/// The `nal_unit_type` of a NAL unit, or `None` when it is empty or its forbidden bit is set.
#[must_use]
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    let header = *nal.first()?;
    (header & 0x80 == 0).then_some(header & 0x1F)
}

/// Whether the access unit in `data` contains an IDR slice.
#[must_use]
pub fn contains_idr(data: &[u8]) -> bool {
    let mut rest = data;
    while let Some((_, after)) = split_at_start_code(rest) {
        if nal_unit_type(after) == Some(NAL_IDR) {
            return true;
        }
        rest = after;
    }
    false
}

/// The three bytes after the NAL header of an SPS: `profile_idc`, the constraint flags byte and
/// `level_idc`. Hex-encoded they are the RFC 6184 `profile-level-id` parameter.
///
/// Returns `None` when `sps` is not an SPS NAL unit or is shorter than four bytes.
#[must_use]
pub fn sps_profile_level_id(sps: &[u8]) -> Option<[u8; 3]> {
    if nal_unit_type(sps)? != NAL_SPS {
        return None;
    }
    match sps {
        [_, profile, constraints, level, ..] => Some([*profile, *constraints, *level]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn start_code_scan_handles_overlapping_false_starts_and_trailing_zeros() {
        assert_eq!(
            split_at_start_code(&[0, 0, 0, 1, 0x67]),
            Some((&[0][..], &[0x67][..]))
        );
        assert_eq!(
            split_at_start_code(&[0, 0, 2, 0, 0, 1, 0x68]),
            Some((&[0, 0, 2][..], &[0x68][..]))
        );
        assert_eq!(split_at_start_code(&[0, 0]), None);
        assert_eq!(split_at_start_code(&[1, 2, 0]), None);
        assert_eq!(split_at_start_code(&[0]), None);
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 1, 0x68, 3, // PPS
            0, 0, 0, 1, 0x65, 4, 5, 6, // IDR
        ];
        let nals: Vec<_> = nal_units(&stream).collect();
        assert_eq!(
            nals,
            [&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5, 6][..]]
        );
        let types: Vec<_> = nals.iter().map(|n| nal_unit_type(n)).collect();
        assert_eq!(types, [Some(NAL_SPS), Some(NAL_PPS), Some(NAL_IDR)]);
    }

    #[test]
    fn ignores_leading_garbage_trailing_zeros_and_empty_nals() {
        let stream = [
            9, 9, 0, 0, 1, 0, 0, 1, 0x41, 7, 0, 0, 0, 0, 0, 1, 0x41, 8, 0, 0,
        ];
        let nals: Vec<_> = nal_units(&stream).collect();
        assert_eq!(nals, [&[0x41, 7][..], &[0x41, 8][..]]);
    }

    #[test]
    fn no_start_code_means_no_nals() {
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
        assert_eq!(nal_units(&[0, 0, 0, 0]).count(), 0);
    }

    #[test]
    fn forbidden_bit_has_no_type() {
        assert_eq!(nal_unit_type(&[0x80 | 5]), None);
        assert_eq!(nal_unit_type(&[]), None);
        assert_eq!(nal_unit_type(&[0x65]), Some(NAL_IDR));
    }

    #[test]
    fn contains_idr_finds_type_five_only() {
        assert!(contains_idr(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 2]));
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 1, 0, 0, 1, 0x41, 2]));
    }

    #[test]
    fn profile_level_id_reads_sps_bytes() {
        assert_eq!(
            sps_profile_level_id(&[0x67, 0x42, 0xC0, 0x1F, 0xAA]),
            Some([0x42, 0xC0, 0x1F])
        );
        assert_eq!(sps_profile_level_id(&[0x67, 0x42, 0xC0]), None);
        assert_eq!(sps_profile_level_id(&[0x68, 0x42, 0xC0, 0x1F]), None);
        assert_eq!(sps_profile_level_id(&[]), None);
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            for nal in nal_units(&data) {
                prop_assert!(!nal.is_empty());
                prop_assert_ne!(nal.last(), Some(&0));
                let _ = nal_unit_type(nal);
                let _ = sps_profile_level_id(nal);
            }
            let _ = contains_idr(&data);
        }

        #[test]
        fn contains_idr_matches_nal_units_scan(
            data in proptest::collection::vec(
                prop_oneof![
                    Just(0x00_u8),
                    Just(0x01_u8),
                    Just(0x05_u8),
                    Just(0x41_u8),
                    Just(0x65_u8),
                    Just(0x67_u8),
                    Just(0x85_u8),
                    any::<u8>(),
                ],
                0..256,
            )
        ) {
            prop_assert_eq!(
                contains_idr(&data),
                nal_units(&data).any(|n| nal_unit_type(n) == Some(NAL_IDR))
            );
        }

        #[test]
        fn nals_roundtrip_through_start_codes(
            bodies in proptest::collection::vec(
                proptest::collection::vec(1_u8..=255, 1..32), 0..8
            )
        ) {
            let mut stream = Vec::new();
            for body in &bodies {
                stream.extend_from_slice(&[0, 0, 0, 1]);
                stream.extend_from_slice(body);
            }
            let split: Vec<Vec<u8>> = nal_units(&stream).map(<[u8]>::to_vec).collect();
            prop_assert_eq!(split, bodies);
        }
    }
}
