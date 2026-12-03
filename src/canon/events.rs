//! Total parser for Canon EOS `GetEventData` (`0x9116`) record streams.
//!
//! Canon EOS bodies queue vendor events internally and return them as a flat little-endian
//! sequence of length-prefixed records in the data phase of `GetEventData` (`0x9116`):
//!
//! ```text
//! ┌──────────────┬──────────────────┬─────────────────────────────┐
//! │ size: u32 LE │ event_code: u32  │ payload: [u8; size - 8]     │
//! └──────────────┴──────────────────┴─────────────────────────────┘
//! ```
//!
//! A `size` of `0` (commonly followed by a zero `event_code` sentinel) or the end of the buffer
//! terminates the stream cleanly. Any non-zero `size < 8`, oversized record, truncated header,
//! truncated record, or truncated payload for a known event returns a typed [`EventStreamError`]
//! and never panics.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp-pack.c`, `ptp_unpack_CANON_changes`

use super::codes::event;
use super::error::EventStreamError;
use crate::ptp::{DevicePropCode, Reader};

/// Size of the `(size: u32, event_code: u32)` record header in bytes.
const RECORD_HEADER_LEN: usize = 8;

/// Minimum payload bytes for `PropValueChanged` (`0xC189`): `prop_code: u32` + `value: u32`.
const PROP_CHANGED_MIN_PAYLOAD: usize = 8;

/// Minimum payload bytes for `ObjectAddedEx` (`0xC181`) and `ObjectAddedEx64` (`0xC1A7`):
/// `handle: u32` + `storage_id: u32` + `format: u16`.
const OBJECT_ADDED_MIN_PAYLOAD: usize = 10;

/// Maximum permitted byte length of a single Canon EOS event record (64 KiB).
pub const MAX_EVENT_RECORD_BYTES: usize = 64 * 1024;

/// Maximum permitted number of event records decoded from a single `GetEventData` response.
pub const MAX_EVENT_RECORDS: usize = 1024;

/// A single decoded record from a Canon EOS `GetEventData` (`0x9116`) stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonEvent {
    /// A newly captured object is available on the camera (`0xC181` or `0xC1A7`).
    ObjectAdded {
        /// PTP object handle to download via `GetObject`.
        handle: u32,
        /// PTP object format code (for example `0x3801` for EXIF/JPEG).
        format: u16,
    },
    /// A Canon EOS device property changed (`0xC189`).
    PropertyChanged {
        /// Property code that changed.
        code: DevicePropCode,
        /// New 32-bit value of the property.
        value: u32,
    },
    /// Any other Canon EOS event record type.
    Unknown {
        /// Raw 32-bit Canon EOS event code.
        code: u32,
        /// Payload length in bytes (excluding the 8-byte record header).
        payload_len: usize,
    },
}

/// Decodes a Canon EOS `GetEventData` (`0x9116`) record stream.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`EventStreamError`] when any record header, size, or known-event payload is truncated,
/// malformed, oversized, or exceeds [`MAX_EVENT_RECORDS`].
pub fn parse_events(bytes: &[u8]) -> Result<Vec<CanonEvent>, EventStreamError> {
    let mut reader = Reader::new(bytes);
    let mut events = Vec::new();
    while !reader.is_empty() {
        let available_at_start = reader.remaining();
        let Ok(size) = reader.u32() else {
            return Err(EventStreamError::TruncatedHeader {
                available: available_at_start,
            });
        };
        if size == 0 {
            break;
        }
        let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
        if size_usize < RECORD_HEADER_LEN {
            return Err(EventStreamError::InvalidRecordSize { size });
        }
        if size_usize > MAX_EVENT_RECORD_BYTES {
            return Err(EventStreamError::RecordTooLarge {
                size,
                limit: MAX_EVENT_RECORD_BYTES,
            });
        }
        if events.len() >= MAX_EVENT_RECORDS {
            return Err(EventStreamError::TooManyRecords {
                limit: MAX_EVENT_RECORDS,
            });
        }
        let payload_len = size_usize - RECORD_HEADER_LEN;
        let (Ok(event_code), Ok(payload)) = (reader.u32(), reader.take(payload_len)) else {
            return Err(EventStreamError::TruncatedRecord {
                declared: size,
                available: available_at_start,
            });
        };
        events.push(parse_record(event_code, Reader::new(payload))?);
    }
    Ok(events)
}

fn parse_record(event_code: u32, mut payload: Reader<'_>) -> Result<CanonEvent, EventStreamError> {
    let available = payload.remaining();
    match event_code {
        event::OBJECT_ADDED_EX | event::OBJECT_ADDED_EX64 => {
            let (Ok(handle), Ok(_storage_id), Ok(format)) =
                (payload.u32(), payload.u32(), payload.u16())
            else {
                return Err(EventStreamError::TruncatedPayload {
                    event_code,
                    needed: OBJECT_ADDED_MIN_PAYLOAD,
                    available,
                });
            };
            Ok(CanonEvent::ObjectAdded { handle, format })
        }
        event::PROP_VALUE_CHANGED => {
            let (Ok(raw_code), Ok(value)) = (payload.u32(), payload.u32()) else {
                return Err(EventStreamError::TruncatedPayload {
                    event_code,
                    needed: PROP_CHANGED_MIN_PAYLOAD,
                    available,
                });
            };
            let code = u16::try_from(raw_code)
                .map(DevicePropCode)
                .map_err(|_| EventStreamError::InvalidPropertyCode(raw_code))?;
            Ok(CanonEvent::PropertyChanged { code, value })
        }
        code => Ok(CanonEvent::Unknown {
            code,
            payload_len: available,
        }),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::canon::codes::prop;

    fn push_record(out: &mut Vec<u8>, event_code: u32, payload: &[u8]) {
        let size = u32::try_from(8 + payload.len()).unwrap();
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&event_code.to_le_bytes());
        out.extend_from_slice(payload);
    }

    #[test]
    fn parses_empty_and_zero_terminated_streams() {
        assert_eq!(parse_events(&[]), Ok(Vec::new()));
        assert_eq!(parse_events(&0u32.to_le_bytes()), Ok(Vec::new()));
        assert_eq!(parse_events(&[0; 8]), Ok(Vec::new()));
    }

    #[test]
    fn parses_mixed_object_property_and_unknown_records() {
        let mut buf = Vec::new();
        let mut prop_payload = Vec::new();
        prop_payload.extend_from_slice(&u32::from(prop::BATTERY_LEVEL.0).to_le_bytes());
        prop_payload.extend_from_slice(&85u32.to_le_bytes());
        prop_payload.extend_from_slice(&[0xEE, 0xFF]); // trailing extra bytes tolerated
        push_record(&mut buf, event::PROP_VALUE_CHANGED, &prop_payload);

        let mut obj32 = Vec::new();
        obj32.extend_from_slice(&0x0001_0001u32.to_le_bytes());
        obj32.extend_from_slice(&0x0001_0001u32.to_le_bytes());
        obj32.extend_from_slice(&0x3801u16.to_le_bytes());
        obj32.extend_from_slice(&[0; 6]);
        push_record(&mut buf, event::OBJECT_ADDED_EX, &obj32);

        let mut obj64 = Vec::new();
        obj64.extend_from_slice(&0x0002_0002u32.to_le_bytes());
        obj64.extend_from_slice(&0x0001_0001u32.to_le_bytes());
        obj64.extend_from_slice(&0xB108u16.to_le_bytes());
        obj64.extend_from_slice(&[0; 10]);
        push_record(&mut buf, event::OBJECT_ADDED_EX64, &obj64);

        push_record(&mut buf, 0xC18A, &[1, 2, 3, 4]);
        // Standard 8-byte zero sentinel terminates the stream; trailing bytes after it are ignored.
        buf.extend_from_slice(&[0; 8]);
        buf.extend_from_slice(&[0xFF, 0xFF]);

        let events = parse_events(&buf).unwrap();
        assert_eq!(
            events,
            vec![
                CanonEvent::PropertyChanged {
                    code: prop::BATTERY_LEVEL,
                    value: 85,
                },
                CanonEvent::ObjectAdded {
                    handle: 0x0001_0001,
                    format: 0x3801,
                },
                CanonEvent::ObjectAdded {
                    handle: 0x0002_0002,
                    format: 0xB108,
                },
                CanonEvent::Unknown {
                    code: 0xC18A,
                    payload_len: 4,
                },
            ]
        );
    }

    #[test]
    fn rejects_malformed_headers_sizes_and_payloads() {
        assert_eq!(
            parse_events(&[1, 2, 3]),
            Err(EventStreamError::TruncatedHeader { available: 3 })
        );
        for bad_size in 1..8u32 {
            assert_eq!(
                parse_events(&bad_size.to_le_bytes()),
                Err(EventStreamError::InvalidRecordSize { size: bad_size })
            );
        }
        let oversized = u32::try_from(MAX_EVENT_RECORD_BYTES + 1).unwrap();
        assert_eq!(
            parse_events(&oversized.to_le_bytes()),
            Err(EventStreamError::RecordTooLarge {
                size: oversized,
                limit: MAX_EVENT_RECORD_BYTES,
            })
        );
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&16u32.to_le_bytes());
        truncated.extend_from_slice(&event::PROP_VALUE_CHANGED.to_le_bytes());
        truncated.extend_from_slice(&[0; 4]);
        assert_eq!(
            parse_events(&truncated),
            Err(EventStreamError::TruncatedRecord {
                declared: 16,
                available: 12,
            })
        );

        let mut short_obj = Vec::new();
        push_record(&mut short_obj, event::OBJECT_ADDED_EX, &[0; 9]);
        assert_eq!(
            parse_events(&short_obj),
            Err(EventStreamError::TruncatedPayload {
                event_code: event::OBJECT_ADDED_EX,
                needed: OBJECT_ADDED_MIN_PAYLOAD,
                available: 9,
            })
        );

        let mut short_prop = Vec::new();
        push_record(&mut short_prop, event::PROP_VALUE_CHANGED, &[0; 4]);
        assert_eq!(
            parse_events(&short_prop),
            Err(EventStreamError::TruncatedPayload {
                event_code: event::PROP_VALUE_CHANGED,
                needed: PROP_CHANGED_MIN_PAYLOAD,
                available: 4,
            })
        );

        let mut bad_prop_code = Vec::new();
        let mut bad_payload = Vec::new();
        bad_payload.extend_from_slice(&0x0001_0000u32.to_le_bytes());
        bad_payload.extend_from_slice(&1u32.to_le_bytes());
        push_record(&mut bad_prop_code, event::PROP_VALUE_CHANGED, &bad_payload);
        assert_eq!(
            parse_events(&bad_prop_code),
            Err(EventStreamError::InvalidPropertyCode(0x0001_0000))
        );
    }

    #[test]
    fn rejects_streams_exceeding_max_records() {
        let mut buf = Vec::new();
        for _ in 0..=MAX_EVENT_RECORDS {
            push_record(&mut buf, 0xC1FF, &[]);
        }
        assert_eq!(
            parse_events(&buf),
            Err(EventStreamError::TooManyRecords {
                limit: MAX_EVENT_RECORDS,
            })
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_events(&bytes);
        }
    }
}
