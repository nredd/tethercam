//! Total parser for Nikon `GetEvent` (`0x90C7`) event buffers.
//!
//! Nikon bodies return queued events in the data phase of `GetEvent` (`0x90C7`) as a
//! little-endian `u16` record count followed by `count` fixed 6-byte records:
//!
//! ```text
//! +----------------+----------------+------------------+
//! | count: u16 LE  | code_0: u16 LE | param_0: u32 LE  | ...
//! +----------------+----------------+------------------+
//! ```
//!
//! An empty payload (`&[]`) or zero count (`00 00`) decodes cleanly with no events. A single
//! trailing byte is [`EventStreamError::TruncatedCount`], a declared count exceeding
//! [`MAX_EVENT_RECORDS`] stops at `MAX_EVENT_RECORDS` with [`EventStreamError::TooManyRecords`],
//! and a buffer ending mid-record stops with [`EventStreamError::TruncatedRecord`]. In all
//! error cases, any valid records decoded earlier in the buffer are preserved in
//! [`EventBatch::events`], because `GetEvent` drains the camera queue destructively.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp-pack.c`, `ptp_unpack_Nikon_EC` / `ptp_nikon_check_event`

use super::codes::event;
use super::error::EventStreamError;
use crate::ptp::{DevicePropCode, Reader};

/// Maximum number of event records accepted from a single `GetEvent` (`0x90C7`) response.
pub const MAX_EVENT_RECORDS: usize = 1024;

/// A single decoded record from a Nikon `GetEvent` (`0x90C7`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NikonEvent {
    /// Standard `ObjectAdded` (`0x4002`): an object was added to storage.
    ObjectAdded {
        /// PTP object handle.
        handle: u32,
    },
    /// Nikon `ObjectAddedInSDRAM` (`0xC101`): a captured still awaits download in SDRAM.
    ObjectAddedInSdram {
        /// SDRAM object handle (often `0xFFFF0001`).
        handle: u32,
    },
    /// Nikon `CaptureCompleteRecInSdram` (`0xC102`): SDRAM capture completed.
    CaptureCompleteRecInSdram {
        /// Event parameter reported by the body.
        param: u32,
    },
    /// Standard `CaptureComplete` (`0x400D`): capture operation finished.
    CaptureComplete {
        /// Transaction identifier reported by the body.
        transaction_id: u32,
    },
    /// Standard `DevicePropChanged` (`0x4006`): a device property changed.
    PropertyChanged {
        /// Property code that changed.
        code: DevicePropCode,
    },
    /// Nikon `AdvancedTransfer` (`0xC103`).
    AdvancedTransfer {
        /// Event parameter reported by the body.
        param: u32,
    },
    /// Any other 16-bit event code (or a `DevicePropChanged` whose parameter exceeded `u16::MAX`).
    Unknown {
        /// Raw 16-bit event code.
        code: u16,
        /// Raw 32-bit event parameter.
        param: u32,
    },
}

/// The result of decoding one `GetEvent` (`0x90C7`) response: everything decoded before any
/// framing error, plus that error.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct EventBatch {
    /// Events decoded in wire order.
    pub events: Vec<NikonEvent>,
    /// Why decoding stopped early, if the stream was malformed.
    pub error: Option<EventStreamError>,
}

/// Decodes a Nikon `GetEvent` (`0x90C7`) event buffer.
///
/// Total over arbitrary byte slices: never panics on any input. Any framing error stops
/// decoding and is reported in [`EventBatch::error`] while preserving earlier decoded events.
#[must_use]
pub fn parse_events(bytes: &[u8]) -> EventBatch {
    if bytes.is_empty() {
        return EventBatch::default();
    }
    let mut reader = Reader::new(bytes);
    let Ok(count) = reader.u16() else {
        return EventBatch {
            events: Vec::new(),
            error: Some(EventStreamError::TruncatedCount {
                available: bytes.len(),
            }),
        };
    };
    let mut batch = EventBatch::default();
    for index in 0..usize::from(count) {
        if index >= MAX_EVENT_RECORDS {
            batch.error = Some(EventStreamError::TooManyRecords {
                declared: count,
                limit: MAX_EVENT_RECORDS,
            });
            break;
        }
        let available = reader.remaining();
        let (Ok(code), Ok(param)) = (reader.u16(), reader.u32()) else {
            batch.error = Some(EventStreamError::TruncatedRecord { index, available });
            break;
        };
        batch.events.push(decode_record(code, param));
    }
    batch
}

fn decode_record(code: u16, param: u32) -> NikonEvent {
    match code {
        event::OBJECT_ADDED => NikonEvent::ObjectAdded { handle: param },
        event::OBJECT_ADDED_IN_SDRAM => NikonEvent::ObjectAddedInSdram { handle: param },
        event::CAPTURE_COMPLETE_REC_IN_SDRAM => NikonEvent::CaptureCompleteRecInSdram { param },
        event::CAPTURE_COMPLETE => NikonEvent::CaptureComplete {
            transaction_id: param,
        },
        event::DEVICE_PROP_CHANGED => match u16::try_from(param) {
            Ok(prop) => NikonEvent::PropertyChanged {
                code: DevicePropCode(prop),
            },
            Err(_) => NikonEvent::Unknown { code, param },
        },
        event::ADVANCED_TRANSFER => NikonEvent::AdvancedTransfer { param },
        _ => NikonEvent::Unknown { code, param },
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::nikon::codes::prop;

    fn encode_stream(count: u16, records: &[(u16, u32)]) -> Vec<u8> {
        let mut out = count.to_le_bytes().to_vec();
        for &(code, param) in records {
            out.extend_from_slice(&code.to_le_bytes());
            out.extend_from_slice(&param.to_le_bytes());
        }
        out
    }

    #[test]
    fn empty_and_zero_count_streams_decode_empty() {
        assert_eq!(parse_events(&[]), EventBatch::default());
        assert_eq!(parse_events(&[0, 0]), EventBatch::default());
        assert_eq!(parse_events(&[0, 0, 0xAA, 0xBB]), EventBatch::default());
    }

    #[test]
    fn decodes_all_known_and_unknown_event_records() {
        let records = [
            (event::OBJECT_ADDED, 0x0001_0002),
            (event::OBJECT_ADDED_IN_SDRAM, 0xFFFF_0001),
            (event::CAPTURE_COMPLETE_REC_IN_SDRAM, 7),
            (event::CAPTURE_COMPLETE, 42),
            (event::DEVICE_PROP_CHANGED, u32::from(prop::BATTERY_LEVEL.0)),
            (event::DEVICE_PROP_CHANGED, 0x0001_0000),
            (event::ADVANCED_TRANSFER, 9),
            (0xC199, 0xDEAD_BEEF),
        ];
        let buf = encode_stream(u16::try_from(records.len()).unwrap(), &records);
        let batch = parse_events(&buf);
        assert_eq!(batch.error, None);
        assert_eq!(
            batch.events,
            vec![
                NikonEvent::ObjectAdded {
                    handle: 0x0001_0002,
                },
                NikonEvent::ObjectAddedInSdram {
                    handle: 0xFFFF_0001,
                },
                NikonEvent::CaptureCompleteRecInSdram { param: 7 },
                NikonEvent::CaptureComplete { transaction_id: 42 },
                NikonEvent::PropertyChanged {
                    code: prop::BATTERY_LEVEL,
                },
                NikonEvent::Unknown {
                    code: event::DEVICE_PROP_CHANGED,
                    param: 0x0001_0000,
                },
                NikonEvent::AdvancedTransfer { param: 9 },
                NikonEvent::Unknown {
                    code: 0xC199,
                    param: 0xDEAD_BEEF,
                },
            ]
        );
    }

    #[test]
    fn reports_truncated_count_truncated_record_and_record_cap() {
        assert_eq!(
            parse_events(&[0x01]),
            EventBatch {
                events: Vec::new(),
                error: Some(EventStreamError::TruncatedCount { available: 1 }),
            }
        );

        // Declares 2 records, provides 1 complete record plus 3 trailing bytes.
        let mut truncated = encode_stream(2, &[(event::OBJECT_ADDED_IN_SDRAM, 0xFFFF_0001)]);
        truncated.extend_from_slice(&[0x02, 0x40, 0x00]);
        assert_eq!(
            parse_events(&truncated),
            EventBatch {
                events: vec![NikonEvent::ObjectAddedInSdram {
                    handle: 0xFFFF_0001,
                }],
                error: Some(EventStreamError::TruncatedRecord {
                    index: 1,
                    available: 3,
                }),
            }
        );

        // Declares MAX_EVENT_RECORDS + 1 records: keeps MAX_EVENT_RECORDS and reports cap.
        let many = vec![(0xC199, 1); MAX_EVENT_RECORDS + 1];
        let oversized = encode_stream(u16::try_from(MAX_EVENT_RECORDS + 1).unwrap(), &many);
        let batch = parse_events(&oversized);
        assert_eq!(batch.events.len(), MAX_EVENT_RECORDS);
        assert_eq!(
            batch.error,
            Some(EventStreamError::TooManyRecords {
                declared: u16::try_from(MAX_EVENT_RECORDS + 1).unwrap(),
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
        fn never_panics_on_arbitrary_records(
            declared in any::<u16>(),
            records in proptest::collection::vec((any::<u16>(), any::<u32>()), 0..32),
        ) {
            let buf = encode_stream(declared, &records);
            let _ = parse_events(&buf);
        }
    }
}
