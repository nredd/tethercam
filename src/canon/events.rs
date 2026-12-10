//! Total parser for Canon EOS `GetEventData` (`0x9116`) record streams.
//!
//! Canon EOS bodies queue vendor events internally and return them as a flat little-endian
//! sequence of length-prefixed records in the data phase of `GetEventData` (`0x9116`):
//!
//! ```text
//! +--------------+------------------+-----------------------------+
//! | size: u32 LE | event_code: u32  | payload: [u8; size - 8]     |
//! +--------------+------------------+-----------------------------+
//! ```
//!
//! The stream ends at the end of the buffer or at the 8-byte terminator record
//! `08 00 00 00 00 00 00 00` (`size == 8 && event_code == 0`); bytes after it are ignored.
//! A `size` below `8` is malformed, as are oversized, truncated, and too-many records.
//!
//! The camera's queue is destructively read, so a framing error never discards what was already
//! decoded: [`parse_events`] returns an [`EventBatch`] holding the events decoded before the
//! error plus the [`EventStreamError`] that stopped decoding. A well-framed record whose
//! payload is too short for its known event code decodes as [`CanonEvent::Unknown`] and parsing
//! continues, matching `libgphoto2`.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp-pack.c`, `ptp_unpack_EOS_events` (terminator, size checks,
//!   `PTP_cee_*` field offsets)

use std::fmt;

use super::codes::event;
use super::error::EventStreamError;
use crate::ptp::{DevicePropCode, Reader};

/// Size of the `(size: u32, event_code: u32)` record header in bytes.
const RECORD_HEADER_LEN: usize = 8;

/// Minimum payload bytes for `PropValueChanged` (`0xC189`): the `prop_code: u32` alone. The
/// value bytes after it may be absent, and their width depends on the property.
const PROP_CHANGED_MIN_PAYLOAD: usize = 4;

/// Payload offsets for `ObjectAddedEx` (`0xC181`): `handle`, `storage_id`, `format: u16`, then
/// `size: u32` and a NUL-terminated filename (`PTP_cee_OA_*` minus the 8-byte header).
const OBJECT_ADDED_SIZE_OFFSET: usize = 0x14;
const OBJECT_ADDED_NAME_OFFSET: usize = 0x20;

/// Payload filename offset for `ObjectAddedEx64` (`0xC1A7`, `PTP_cee_OA64_Name`).
const OBJECT_ADDED_64_NAME_OFFSET: usize = 0x24;

/// Payload offsets for `RequestObjectTransfer` (`0xC186`): `handle`, `format: u16` at `4`,
/// `size: u32`, then a NUL-terminated filename (`PTP_cee_OI_*` minus the 8-byte header).
const REQUEST_FORMAT_OFFSET: usize = 0x04;
const REQUEST_SIZE_OFFSET: usize = 0x0C;
const REQUEST_NAME_OFFSET: usize = 0x14;

/// Maximum permitted byte length of a single Canon EOS event record (64 KiB).
pub const MAX_EVENT_RECORD_BYTES: usize = 64 * 1024;

/// Maximum permitted number of event records decoded from a single `GetEventData` response.
pub const MAX_EVENT_RECORDS: usize = 1024;

/// A single decoded record from a Canon EOS `GetEventData` (`0x9116`) stream.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CanonEvent {
    /// A new object exists on the camera (`0xC181` or `0xC1A7`).
    ObjectAdded {
        /// PTP object handle.
        handle: u32,
        /// Storage the object lives on.
        storage_id: u32,
        /// PTP object format code (for example `0x3801` for EXIF/JPEG).
        format: u16,
        /// Object size in bytes as reported by the 32-bit size field.
        size: u32,
        /// File name (lossily decoded, up to the first NUL).
        filename: String,
    },
    /// The camera asks the host to pull an object (`0xC186`), as for a still captured to host
    /// memory.
    RequestObjectTransfer {
        /// PTP object handle to transfer.
        handle: u32,
        /// PTP object format code.
        format: u16,
        /// Object size in bytes.
        size: u32,
        /// File name (lossily decoded, up to the first NUL).
        filename: String,
    },
    /// A Canon EOS device property changed (`0xC189`).
    PropertyChanged {
        /// Property code that changed.
        code: DevicePropCode,
        /// Raw little-endian value bytes following the property code. The width and type
        /// depend on the property (`u16`, `u32`, string, array) and may be empty; decode with
        /// the property's known type.
        value: Vec<u8>,
    },
    /// Any other Canon EOS event record type, or a known type whose payload was too short.
    Unknown {
        /// Raw 32-bit Canon EOS event code.
        code: u32,
        /// Payload length in bytes (excluding the 8-byte record header).
        payload_len: usize,
    },
}

impl fmt::Debug for CanonEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ObjectAdded {
                handle,
                storage_id,
                format,
                size,
                ..
            } => f
                .debug_struct("ObjectAdded")
                .field("handle", handle)
                .field("storage_id", storage_id)
                .field("format", format)
                .field("size", size)
                .field("filename", &"[REDACTED]")
                .finish(),
            Self::RequestObjectTransfer {
                handle,
                format,
                size,
                ..
            } => f
                .debug_struct("RequestObjectTransfer")
                .field("handle", handle)
                .field("format", format)
                .field("size", size)
                .field("filename", &"[REDACTED]")
                .finish(),
            Self::PropertyChanged { code, .. } => f
                .debug_struct("PropertyChanged")
                .field("code", code)
                .field("value", &"[REDACTED]")
                .finish(),
            Self::Unknown { code, payload_len } => f
                .debug_struct("Unknown")
                .field("code", code)
                .field("payload_len", payload_len)
                .finish(),
        }
    }
}

/// The result of decoding one `GetEventData` response: everything decoded before any framing
/// error, plus that error.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct EventBatch {
    /// Events decoded in stream order.
    pub events: Vec<CanonEvent>,
    /// Why decoding stopped early, if the stream was malformed.
    pub error: Option<EventStreamError>,
}

/// Decodes a Canon EOS `GetEventData` (`0x9116`) record stream.
///
/// Total over arbitrary byte slices: never panics on any input. A malformed record ends
/// decoding and is reported in [`EventBatch::error`]; earlier events are kept.
#[must_use]
pub fn parse_events(bytes: &[u8]) -> EventBatch {
    let mut reader = Reader::new(bytes);
    let mut batch = EventBatch::default();
    while !reader.is_empty() {
        match next_record(&mut reader, batch.events.len()) {
            Ok(Some((event_code, payload))) => batch.events.push(parse_record(event_code, payload)),
            Ok(None) => break,
            Err(err) => {
                batch.error = Some(err);
                break;
            }
        }
    }
    batch
}

/// Reads one framed record, `None` at the terminator.
fn next_record<'a>(
    reader: &mut Reader<'a>, decoded: usize,
) -> Result<Option<(u32, &'a [u8])>, EventStreamError> {
    let available = reader.remaining();
    let Ok(size) = reader.u32() else {
        return Err(EventStreamError::TruncatedHeader { available });
    };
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
    let (Ok(event_code), Ok(payload)) = (reader.u32(), reader.take(size_usize - RECORD_HEADER_LEN))
    else {
        return Err(EventStreamError::TruncatedRecord {
            declared: size,
            available,
        });
    };
    if size_usize == RECORD_HEADER_LEN && event_code == 0 {
        return Ok(None);
    }
    if decoded >= MAX_EVENT_RECORDS {
        return Err(EventStreamError::TooManyRecords {
            limit: MAX_EVENT_RECORDS,
        });
    }
    Ok(Some((event_code, payload)))
}

fn parse_record(event_code: u32, payload: &[u8]) -> CanonEvent {
    let known = match event_code {
        event::OBJECT_ADDED_EX => object_added(payload, OBJECT_ADDED_NAME_OFFSET),
        event::OBJECT_ADDED_EX64 => object_added(payload, OBJECT_ADDED_64_NAME_OFFSET),
        event::REQUEST_OBJECT_TRANSFER => request_object_transfer(payload),
        event::PROP_VALUE_CHANGED => property_changed(payload),
        _ => None,
    };
    known.unwrap_or(CanonEvent::Unknown {
        code: event_code,
        payload_len: payload.len(),
    })
}

/// Little-endian `u32` at `offset`; `0` if out of range. Callers check the length first.
fn u32_at(payload: &[u8], offset: usize) -> u32 {
    payload
        .get(offset..offset.saturating_add(4))
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map_or(0, u32::from_le_bytes)
}

/// Little-endian `u16` at `offset`; `0` if out of range. Callers check the length first.
fn u16_at(payload: &[u8], offset: usize) -> u16 {
    payload
        .get(offset..offset.saturating_add(2))
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map_or(0, u16::from_le_bytes)
}

/// NUL-terminated filename starting at `offset`; needs at least one byte there, like
/// `libgphoto2`'s `size < PTP_cee_*_Name + 1` check, which also bounds every earlier field.
fn filename_at(payload: &[u8], offset: usize) -> Option<String> {
    let name = payload.get(offset..).filter(|name| !name.is_empty())?;
    let first = name.split(|&byte| byte == 0).next().unwrap_or_default();
    Some(String::from_utf8_lossy(first).into_owned())
}

fn object_added(payload: &[u8], name_offset: usize) -> Option<CanonEvent> {
    let filename = filename_at(payload, name_offset)?;
    Some(CanonEvent::ObjectAdded {
        handle: u32_at(payload, 0),
        storage_id: u32_at(payload, 4),
        format: u16_at(payload, 8),
        size: u32_at(payload, OBJECT_ADDED_SIZE_OFFSET),
        filename,
    })
}

fn request_object_transfer(payload: &[u8]) -> Option<CanonEvent> {
    let filename = filename_at(payload, REQUEST_NAME_OFFSET)?;
    Some(CanonEvent::RequestObjectTransfer {
        handle: u32_at(payload, 0),
        format: u16_at(payload, REQUEST_FORMAT_OFFSET),
        size: u32_at(payload, REQUEST_SIZE_OFFSET),
        filename,
    })
}

/// Only the 4-byte property code is required, as in `libgphoto2` (`size >= 0x0c`).
fn property_changed(payload: &[u8]) -> Option<CanonEvent> {
    if payload.len() < PROP_CHANGED_MIN_PAYLOAD {
        return None;
    }
    let code = u16::try_from(u32_at(payload, 0)).ok().map(DevicePropCode)?;
    Some(CanonEvent::PropertyChanged {
        code,
        value: payload
            .get(PROP_CHANGED_MIN_PAYLOAD..)
            .unwrap_or_default()
            .to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::canon::codes::prop;

    /// Terminator record: `size == 8`, `event_code == 0`.
    const TERMINATOR: [u8; 8] = [8, 0, 0, 0, 0, 0, 0, 0];

    fn push_record(out: &mut Vec<u8>, event_code: u32, payload: &[u8]) {
        let size = u32::try_from(8 + payload.len()).unwrap();
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&event_code.to_le_bytes());
        out.extend_from_slice(payload);
    }

    /// `ObjectAddedEx`-shaped payload: fields, zero padding up to `name_offset`, then the name.
    fn object_payload(
        name_offset: usize, handle: u32, format: u16, size: u32, name: &[u8],
    ) -> Vec<u8> {
        let mut payload = vec![0; name_offset];
        payload[0..4].copy_from_slice(&handle.to_le_bytes());
        payload[4..8].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        payload[8..10].copy_from_slice(&format.to_le_bytes());
        payload[OBJECT_ADDED_SIZE_OFFSET..OBJECT_ADDED_SIZE_OFFSET + 4]
            .copy_from_slice(&size.to_le_bytes());
        payload.extend_from_slice(name);
        payload
    }

    fn prop_payload(code: u32, value: &[u8]) -> Vec<u8> {
        let mut payload = code.to_le_bytes().to_vec();
        payload.extend_from_slice(value);
        payload
    }

    fn ok(bytes: &[u8]) -> Vec<CanonEvent> {
        let batch = parse_events(bytes);
        assert_eq!(batch.error, None);
        batch.events
    }

    #[test]
    fn empty_and_terminated_streams_are_clean() {
        assert_eq!(parse_events(&[]), EventBatch::default());
        assert_eq!(parse_events(&TERMINATOR), EventBatch::default());
    }

    #[test]
    fn terminator_ends_the_stream_and_trailing_bytes_are_ignored() {
        let mut buf = Vec::new();
        push_record(&mut buf, 0xC18A, &[1, 2, 3, 4]);
        buf.extend_from_slice(&TERMINATOR);
        // Bytes after the marker, even a malformed record, must not be parsed.
        buf.extend_from_slice(&[0xFF; 3]);
        push_record(&mut buf, 0xC18B, &[]);
        assert_eq!(
            ok(&buf),
            vec![CanonEvent::Unknown {
                code: 0xC18A,
                payload_len: 4,
            }]
        );
    }

    #[test]
    fn terminator_after_max_records_is_not_too_many() {
        let mut buf = Vec::new();
        for _ in 0..MAX_EVENT_RECORDS {
            push_record(&mut buf, 0xC1FF, &[]);
        }
        buf.extend_from_slice(&TERMINATOR);
        assert_eq!(ok(&buf).len(), MAX_EVENT_RECORDS);
    }

    #[test]
    fn parses_mixed_object_property_transfer_and_unknown_records() {
        let mut buf = Vec::new();
        // Value is 4 bytes on the wire even for the `u16` battery enumeration.
        push_record(
            &mut buf,
            event::PROP_VALUE_CHANGED,
            &prop_payload(u32::from(prop::BATTERY_LEVEL.0), &[2, 0, 0xEE, 0xFF]),
        );
        push_record(
            &mut buf,
            event::OBJECT_ADDED_EX,
            &object_payload(0x20, 0x0001_0001, 0x3801, 1234, b"IMG_0001.JPG\0junk"),
        );
        push_record(
            &mut buf,
            event::OBJECT_ADDED_EX64,
            &object_payload(0x24, 0x0002_0002, 0xB108, 99, b"IMG_0002.CR3"),
        );
        let mut transfer = vec![0; REQUEST_NAME_OFFSET];
        transfer[0..4].copy_from_slice(&0x0003_0003u32.to_le_bytes());
        transfer[REQUEST_FORMAT_OFFSET..REQUEST_FORMAT_OFFSET + 2]
            .copy_from_slice(&0x3801u16.to_le_bytes());
        transfer[REQUEST_SIZE_OFFSET..REQUEST_SIZE_OFFSET + 4]
            .copy_from_slice(&4096u32.to_le_bytes());
        transfer.extend_from_slice(b"IMG_0003.JPG\0");
        push_record(&mut buf, event::REQUEST_OBJECT_TRANSFER, &transfer);
        push_record(&mut buf, 0xC18A, &[1, 2, 3, 4]);
        buf.extend_from_slice(&TERMINATOR);

        assert_eq!(
            ok(&buf),
            vec![
                CanonEvent::PropertyChanged {
                    code: prop::BATTERY_LEVEL,
                    value: vec![2, 0, 0xEE, 0xFF],
                },
                CanonEvent::ObjectAdded {
                    handle: 0x0001_0001,
                    storage_id: 0x0001_0001,
                    format: 0x3801,
                    size: 1234,
                    filename: "IMG_0001.JPG".into(),
                },
                CanonEvent::ObjectAdded {
                    handle: 0x0002_0002,
                    storage_id: 0x0001_0001,
                    format: 0xB108,
                    size: 99,
                    filename: "IMG_0002.CR3".into(),
                },
                CanonEvent::RequestObjectTransfer {
                    handle: 0x0003_0003,
                    format: 0x3801,
                    size: 4096,
                    filename: "IMG_0003.JPG".into(),
                },
                CanonEvent::Unknown {
                    code: 0xC18A,
                    payload_len: 4,
                },
            ]
        );
    }

    #[test]
    fn batch_debug_redacts_event_payloads() {
        let object = object_payload(0x24, 7, 0x3801, 42, b"PRIVATE.JPG\0");
        let mut transfer = vec![0; REQUEST_NAME_OFFSET];
        transfer.extend_from_slice(b"TRANSFER.JPG\0");
        let mut buf = Vec::new();
        push_record(&mut buf, event::OBJECT_ADDED_EX64, &object);
        push_record(&mut buf, event::REQUEST_OBJECT_TRANSFER, &transfer);
        push_record(
            &mut buf,
            event::PROP_VALUE_CHANGED,
            &prop_payload(0xD1B2, b"OWNER"),
        );
        push_record(&mut buf, 0xC1FF, &[]);
        let batch = parse_events(&buf);
        assert!(
            matches!(&batch.events[0], CanonEvent::ObjectAdded { size: 42, filename, .. } if filename == "PRIVATE.JPG")
        );
        assert!(
            matches!(&batch.events[1], CanonEvent::RequestObjectTransfer { filename, .. } if filename == "TRANSFER.JPG")
        );
        assert!(
            matches!(&batch.events[2], CanonEvent::PropertyChanged { value, .. } if value == b"OWNER")
        );
        let debug = format!("{batch:?}");
        assert!(!debug.contains("PRIVATE.JPG"));
        assert!(!debug.contains("TRANSFER.JPG"));
        assert!(!debug.contains("79, 87, 78, 69, 82"));
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("Unknown"));
    }

    #[test]
    fn property_changed_needs_only_the_code_and_keeps_raw_value_bytes() {
        let mut buf = Vec::new();
        push_record(
            &mut buf,
            event::PROP_VALUE_CHANGED,
            &prop_payload(0xD1B1, &[]),
        );
        // A string value must not be squeezed into a `u32`.
        push_record(
            &mut buf,
            event::PROP_VALUE_CHANGED,
            &prop_payload(0xD1B2, b"owner\0"),
        );
        assert_eq!(
            ok(&buf),
            vec![
                CanonEvent::PropertyChanged {
                    code: prop::EVF_MODE,
                    value: Vec::new(),
                },
                CanonEvent::PropertyChanged {
                    code: DevicePropCode(0xD1B2),
                    value: b"owner\0".to_vec(),
                },
            ]
        );
    }

    #[test]
    fn short_or_unrepresentable_known_payloads_decode_as_unknown_and_parsing_continues() {
        let mut buf = Vec::new();
        push_record(&mut buf, event::OBJECT_ADDED_EX, &[0; 0x20]);
        push_record(&mut buf, event::OBJECT_ADDED_EX64, &[0; 0x24]);
        push_record(&mut buf, event::REQUEST_OBJECT_TRANSFER, &[0; 0x14]);
        push_record(&mut buf, event::PROP_VALUE_CHANGED, &[0; 3]);
        push_record(
            &mut buf,
            event::PROP_VALUE_CHANGED,
            &prop_payload(0x0001_0000, &[1, 0, 0, 0]),
        );
        push_record(&mut buf, 0xC18A, &[]);
        let events = ok(&buf);
        let unknown = |code, payload_len| CanonEvent::Unknown { code, payload_len };
        assert_eq!(
            events,
            vec![
                unknown(event::OBJECT_ADDED_EX, 0x20),
                unknown(event::OBJECT_ADDED_EX64, 0x24),
                unknown(event::REQUEST_OBJECT_TRANSFER, 0x14),
                unknown(event::PROP_VALUE_CHANGED, 3),
                unknown(event::PROP_VALUE_CHANGED, 8),
                unknown(0xC18A, 0),
            ]
        );
    }

    #[test]
    fn framing_errors_keep_events_decoded_before_them() {
        let mut good = Vec::new();
        push_record(&mut good, 0xC18A, &[1, 2, 3, 4]);
        let expected = vec![CanonEvent::Unknown {
            code: 0xC18A,
            payload_len: 4,
        }];
        let with_tail = |tail: &[u8]| {
            let mut buf = good.clone();
            buf.extend_from_slice(tail);
            parse_events(&buf)
        };

        let batch = with_tail(&[1, 2, 3]);
        assert_eq!(batch.events, expected);
        assert_eq!(
            batch.error,
            Some(EventStreamError::TruncatedHeader { available: 3 })
        );
        for bad_size in 0..8u32 {
            let batch = with_tail(&bad_size.to_le_bytes());
            assert_eq!(batch.events, expected);
            assert_eq!(
                batch.error,
                Some(EventStreamError::InvalidRecordSize { size: bad_size })
            );
        }
        let oversized = u32::try_from(MAX_EVENT_RECORD_BYTES + 1).unwrap();
        let batch = with_tail(&oversized.to_le_bytes());
        assert_eq!(batch.events, expected);
        assert_eq!(
            batch.error,
            Some(EventStreamError::RecordTooLarge {
                size: oversized,
                limit: MAX_EVENT_RECORD_BYTES,
            })
        );
        let mut truncated = 16u32.to_le_bytes().to_vec();
        truncated.extend_from_slice(&event::PROP_VALUE_CHANGED.to_le_bytes());
        truncated.extend_from_slice(&[0; 4]);
        let batch = with_tail(&truncated);
        assert_eq!(batch.events, expected);
        assert_eq!(
            batch.error,
            Some(EventStreamError::TruncatedRecord {
                declared: 16,
                available: 12,
            })
        );
        // A size-8 header with no room for its event code is truncated, not a terminator.
        let batch = parse_events(&8u32.to_le_bytes());
        assert_eq!(
            batch.error,
            Some(EventStreamError::TruncatedRecord {
                declared: 8,
                available: 4,
            })
        );
    }

    #[test]
    fn rejects_streams_exceeding_max_records_but_keeps_the_first_batch() {
        let mut buf = Vec::new();
        for _ in 0..=MAX_EVENT_RECORDS {
            push_record(&mut buf, 0xC1FF, &[]);
        }
        let batch = parse_events(&buf);
        assert_eq!(batch.events.len(), MAX_EVENT_RECORDS);
        assert_eq!(
            batch.error,
            Some(EventStreamError::TooManyRecords {
                limit: MAX_EVENT_RECORDS,
            })
        );
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_events(&bytes);
        }

        #[test]
        fn never_panics_on_arbitrary_known_record_payloads(
            code in prop_oneof![
                Just(event::OBJECT_ADDED_EX),
                Just(event::OBJECT_ADDED_EX64),
                Just(event::REQUEST_OBJECT_TRANSFER),
                Just(event::PROP_VALUE_CHANGED),
            ],
            payload in proptest::collection::vec(any::<u8>(), 0..96),
        ) {
            let mut buf = Vec::new();
            push_record(&mut buf, code, &payload);
            let batch = parse_events(&buf);
            prop_assert_eq!(batch.events.len(), 1);
            prop_assert_eq!(batch.error, None);
        }
    }
}
