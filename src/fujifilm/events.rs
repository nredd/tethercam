//! Total byte parsers for Fujifilm PTP device info, property descriptors/scalars, object info,
//! and PTP event containers.
//!
//! All parsers in this module are total over arbitrary byte slices: they return typed errors on
//! malformed input and never panic or index out of bounds.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - USB Still Image Capture Device Definition 1.0, section 7.1 "Generic Container Structure"
//! - `libgphoto2` `camlibs/ptp2/ptp-pack.c` & `library.c` (Fujifilm property & event handling)

use super::codes::event;
use super::error::{EventParseError, PropParseError};
#[cfg(any(test, feature = "test-support"))]
use crate::ptp::DataType;
use crate::ptp::session::Event;
use crate::ptp::{
    CodecError, Container, ContainerKind, DeviceInfo, DevicePropCode, DevicePropDesc, MAX_PARAMS,
    ObjectInfo, Reader, Value,
};

/// Maximum number of event containers decoded in one [`parse_events`] call.
pub const MAX_EVENT_RECORDS: usize = 1024;

/// A classified PTP interrupt event observed during a Fujifilm tethered session.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FujifilmEvent {
    /// A new object was added (`0x4002`), typically a captured still waiting in SDRAM.
    ObjectAdded {
        /// PTP object handle.
        handle: u32,
    },
    /// The camera requests transfer of an object (`0x4009`).
    RequestObjectTransfer {
        /// PTP object handle.
        handle: u32,
    },
    /// A camera device property changed (`0x4006`).
    DevicePropChanged {
        /// Changed property code.
        code: DevicePropCode,
    },
    /// A capture transaction finished (`0x400D`).
    CaptureComplete {
        /// PTP transaction ID associated with the capture.
        transaction_id: u32,
    },
    /// Any other PTP event or a known code missing its expected parameter.
    Other {
        /// Raw 16-bit PTP event code.
        code: u16,
        /// Transaction ID from the event container.
        transaction_id: u32,
        /// Event parameters.
        params: Vec<u32>,
    },
}

/// Decodes a raw `GetDeviceInfo` (`0x1001`) dataset totally without panicking.
///
/// # Errors
///
/// Any [`CodecError`] when the input is truncated or contains invalid PTP strings.
pub fn parse_device_info(bytes: &[u8]) -> Result<DeviceInfo, CodecError> {
    DeviceInfo::decode(bytes)
}

/// Decodes a raw `GetDevicePropDesc` (`0x1014`) dataset totally without panicking.
///
/// # Errors
///
/// Any [`CodecError`] when the input is truncated, has an unknown datatype/form, or malformed
/// string.
pub fn parse_device_prop_desc(bytes: &[u8]) -> Result<DevicePropDesc, CodecError> {
    DevicePropDesc::decode(bytes)
}

/// Decodes a raw `GetObjectInfo` (`0x1008`) dataset totally without panicking.
///
/// # Errors
///
/// Any [`CodecError`] when the input is truncated or contains invalid PTP strings.
pub fn parse_object_info(bytes: &[u8]) -> Result<ObjectInfo, CodecError> {
    ObjectInfo::decode(bytes)
}

/// Decodes a raw `GetDevicePropValue` (`0x1015`) little-endian scalar payload (`u8`, `u16`, or
/// `u32`) into a `u32`.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`PropParseError::Empty`] when `bytes` is empty, or [`PropParseError::UnsupportedLength`] when
/// `bytes.len()` is not `1`, `2`, or `4`.
pub fn parse_prop_scalar(bytes: &[u8]) -> Result<u32, PropParseError> {
    match bytes {
        [] => Err(PropParseError::Empty),
        &[b0] => Ok(u32::from(b0)),
        &[b0, b1] => Ok(u32::from(u16::from_le_bytes([b0, b1]))),
        &[b0, b1, b2, b3] => Ok(u32::from_le_bytes([b0, b1, b2, b3])),
        other => Err(PropParseError::UnsupportedLength { len: other.len() }),
    }
}

/// Extracts `(current_u32, target_le_bytes, prior_le_bytes)` from a scalar [`DevicePropDesc`],
/// encoding both values at the device's advertised width (`UInt8`, `UInt16`, or `UInt32`).
pub(super) fn prop_desc_scalars(
    desc: &DevicePropDesc, target: u8,
) -> Result<(u32, Vec<u8>, Vec<u8>), PropParseError> {
    match desc.current {
        Value::UInt8(v) => Ok((u32::from(v), vec![target], vec![v])),
        Value::UInt16(v) => Ok((
            u32::from(v),
            u16::from(target).to_le_bytes().to_vec(),
            v.to_le_bytes().to_vec(),
        )),
        Value::UInt32(v) => Ok((
            v,
            u32::from(target).to_le_bytes().to_vec(),
            v.to_le_bytes().to_vec(),
        )),
        _ => Err(PropParseError::UnsupportedLength { len: 0 }),
    }
}

/// Encodes a scalar property value for `SetDevicePropValue` (`0x1016`) matching `data_type`.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn encode_prop_scalar(data_type: DataType, value: u32) -> Result<Vec<u8>, CodecError> {
    match data_type {
        DataType::UInt8 => {
            u8::try_from(value)
                .map(|v| vec![v])
                .map_err(|_| CodecError::DataTypeMismatch {
                    expected: data_type.code(),
                    actual: DataType::UInt32.code(),
                })
        }
        DataType::UInt16 => u16::try_from(value)
            .map(|v| v.to_le_bytes().to_vec())
            .map_err(|_| CodecError::DataTypeMismatch {
                expected: data_type.code(),
                actual: DataType::UInt32.code(),
            }),
        DataType::UInt32 => Ok(value.to_le_bytes().to_vec()),
        other => Err(CodecError::DataTypeMismatch {
            expected: DataType::UInt32.code(),
            actual: other.code(),
        }),
    }
}

/// Classifies a polled [`Event`] from the PTP interrupt pipe into a [`FujifilmEvent`].
#[must_use]
pub fn classify_event(raw: &Event) -> FujifilmEvent {
    match (raw.code, raw.params.first().copied()) {
        (event::OBJECT_ADDED, Some(handle)) => FujifilmEvent::ObjectAdded { handle },
        (event::REQUEST_OBJECT_TRANSFER, Some(handle)) => {
            FujifilmEvent::RequestObjectTransfer { handle }
        }
        (event::DEVICE_PROP_CHANGED, Some(code)) => {
            if let Ok(prop_code) = u16::try_from(code).map(DevicePropCode) {
                FujifilmEvent::DevicePropChanged { code: prop_code }
            } else {
                FujifilmEvent::Other {
                    code: raw.code,
                    transaction_id: raw.transaction_id,
                    params: raw.params.clone(),
                }
            }
        }
        (event::CAPTURE_COMPLETE, _) => FujifilmEvent::CaptureComplete {
            transaction_id: raw.transaction_id,
        },
        _ => FujifilmEvent::Other {
            code: raw.code,
            transaction_id: raw.transaction_id,
            params: raw.params.clone(),
        },
    }
}

/// Decodes one or more back-to-back PTP event containers into classified [`FujifilmEvent`]s.
///
/// Total over arbitrary byte slices: never panics on any input.
///
/// # Errors
///
/// [`EventParseError::Container`] on truncated/invalid container framing,
/// [`EventParseError::UnexpectedKind`] if a container is not `ContainerKind::Event`,
/// [`EventParseError::InvalidParamLength`] if parameter bytes are not a multiple of 4 or exceed
/// five parameters, or [`EventParseError::TooManyRecords`] past [`MAX_EVENT_RECORDS`].
pub fn parse_events(bytes: &[u8]) -> Result<Vec<FujifilmEvent>, EventParseError> {
    let mut rest = bytes;
    let mut events = Vec::new();
    while !rest.is_empty() {
        if events.len() >= MAX_EVENT_RECORDS {
            return Err(EventParseError::TooManyRecords {
                limit: MAX_EVENT_RECORDS,
            });
        }
        let (container, tail) = Container::decode(rest)?;
        if container.kind != ContainerKind::Event {
            return Err(EventParseError::UnexpectedKind);
        }
        let payload_len = container.payload.len();
        if !payload_len.is_multiple_of(4) || payload_len / 4 > MAX_PARAMS {
            return Err(EventParseError::InvalidParamLength { len: payload_len });
        }
        let mut reader = Reader::new(container.payload);
        let mut params = Vec::with_capacity(payload_len / 4);
        while let Ok(word) = reader.u32() {
            params.push(word);
        }
        events.push(classify_event(&Event {
            code: container.code,
            transaction_id: container.transaction_id,
            params,
        }));
        rest = tail;
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::fujifilm::codes::prop;
    use crate::ptp::ContainerHeader;

    fn event_container(code: u16, tx: u32, params: &[u32]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(params.len() * 4);
        for param in params {
            payload.extend_from_slice(&param.to_le_bytes());
        }
        let header = ContainerHeader {
            length: u32::try_from(12 + payload.len()).unwrap(),
            kind: ContainerKind::Event,
            code,
            transaction_id: tx,
        };
        let mut out = header.encode().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn scalar_parser_and_encoder_cover_widths_and_errors() {
        assert_eq!(parse_prop_scalar(&[]), Err(PropParseError::Empty));
        assert_eq!(parse_prop_scalar(&[0x55]), Ok(0x55));
        assert_eq!(parse_prop_scalar(&[0x34, 0x12]), Ok(0x1234));
        assert_eq!(
            parse_prop_scalar(&[0x78, 0x56, 0x34, 0x12]),
            Ok(0x1234_5678)
        );
        assert_eq!(
            parse_prop_scalar(&[1, 2, 3]),
            Err(PropParseError::UnsupportedLength { len: 3 })
        );
        assert_eq!(
            parse_prop_scalar(&[1, 2, 3, 4, 5]),
            Err(PropParseError::UnsupportedLength { len: 5 })
        );

        assert_eq!(encode_prop_scalar(DataType::UInt8, 7), Ok(vec![7]));
        assert_eq!(
            encode_prop_scalar(DataType::UInt16, 0x1234),
            Ok(vec![0x34, 0x12])
        );
        assert_eq!(
            encode_prop_scalar(DataType::UInt32, 0x1234_5678),
            Ok(vec![0x78, 0x56, 0x34, 0x12])
        );
        assert!(encode_prop_scalar(DataType::UInt8, 300).is_err());
        assert!(encode_prop_scalar(DataType::UInt16, 0x1_0000).is_err());
        assert!(encode_prop_scalar(DataType::String, 1).is_err());
    }

    #[test]
    fn prop_desc_scalars_extracts_supported_types_and_rejects_others() {
        for (value, expected) in [
            (Value::UInt8(9), (9, vec![1], vec![9])),
            (
                Value::UInt16(0x0102),
                (0x0102, 1u16.to_le_bytes().to_vec(), vec![0x02, 0x01]),
            ),
            (
                Value::UInt32(0x1000_0001),
                (
                    0x1000_0001,
                    1u32.to_le_bytes().to_vec(),
                    vec![0x01, 0x00, 0x00, 0x10],
                ),
            ),
        ] {
            let desc = DevicePropDesc {
                code: prop::USB_MODE,
                get_set: crate::ptp::GetSet::GetSet,
                factory_default: value.clone(),
                current: value,
                form: crate::ptp::PropertyForm::None,
            };
            assert_eq!(prop_desc_scalars(&desc, 1), Ok(expected));
        }
        let str_desc = DevicePropDesc {
            code: prop::USB_MODE,
            get_set: crate::ptp::GetSet::Get,
            factory_default: Value::String(String::new()),
            current: Value::String(String::new()),
            form: crate::ptp::PropertyForm::None,
        };
        assert_eq!(
            prop_desc_scalars(&str_desc, 1),
            Err(PropParseError::UnsupportedLength { len: 0 })
        );
    }

    #[test]
    fn parses_valid_and_rejects_malformed_event_containers() {
        assert_eq!(parse_events(&[]), Ok(Vec::new()));

        let mut stream = event_container(event::OBJECT_ADDED, 7, &[0x0001_0001]);
        stream.extend(event_container(event::REQUEST_OBJECT_TRANSFER, 8, &[0x42]));
        stream.extend(event_container(
            event::DEVICE_PROP_CHANGED,
            9,
            &[u32::from(prop::CAPTURE_STATE.0)],
        ));
        stream.extend(event_container(event::CAPTURE_COMPLETE, 10, &[]));
        stream.extend(event_container(
            event::DEVICE_PROP_CHANGED,
            11,
            &[0x0001_0000],
        ));
        stream.extend(event_container(event::OBJECT_ADDED, 12, &[]));
        stream.extend(event_container(event::REQUEST_OBJECT_TRANSFER, 13, &[]));
        assert_eq!(
            parse_events(&stream),
            Ok(vec![
                FujifilmEvent::ObjectAdded {
                    handle: 0x0001_0001
                },
                FujifilmEvent::RequestObjectTransfer { handle: 0x42 },
                FujifilmEvent::DevicePropChanged {
                    code: prop::CAPTURE_STATE
                },
                FujifilmEvent::CaptureComplete { transaction_id: 10 },
                FujifilmEvent::Other {
                    code: event::DEVICE_PROP_CHANGED,
                    transaction_id: 11,
                    params: vec![0x0001_0000],
                },
                FujifilmEvent::Other {
                    code: event::OBJECT_ADDED,
                    transaction_id: 12,
                    params: Vec::new(),
                },
                FujifilmEvent::Other {
                    code: event::REQUEST_OBJECT_TRANSFER,
                    transaction_id: 13,
                    params: Vec::new(),
                },
            ])
        );

        let non_event = ContainerHeader {
            length: 12,
            kind: ContainerKind::Response,
            code: 0x2001,
            transaction_id: 1,
        }
        .encode();
        assert_eq!(
            parse_events(&non_event),
            Err(EventParseError::UnexpectedKind)
        );

        let mut bad_len = ContainerHeader {
            length: 15,
            kind: ContainerKind::Event,
            code: event::OBJECT_ADDED,
            transaction_id: 1,
        }
        .encode()
        .to_vec();
        bad_len.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            parse_events(&bad_len),
            Err(EventParseError::InvalidParamLength { len: 3 })
        );

        let too_many_params = event_container(event::OBJECT_ADDED, 1, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(
            parse_events(&too_many_params),
            Err(EventParseError::InvalidParamLength { len: 24 })
        );

        let truncated = [1, 2, 3];
        assert!(matches!(
            parse_events(&truncated),
            Err(EventParseError::Container(_))
        ));

        let mut too_many = Vec::new();
        for i in 0..=MAX_EVENT_RECORDS {
            too_many.extend(event_container(
                event::CAPTURE_COMPLETE,
                u32::try_from(i).unwrap(),
                &[],
            ));
        }
        assert_eq!(
            parse_events(&too_many),
            Err(EventParseError::TooManyRecords {
                limit: MAX_EVENT_RECORDS
            })
        );
    }

    #[test]
    fn dataset_parsers_wrap_ptp_decoders() {
        let info = DeviceInfo {
            standard_version: 100,
            vendor_extension_id: 0x0000_000E,
            manufacturer: String::from("FUJIFILM"),
            model: String::from("X-T5"),
            ..DeviceInfo::default()
        };
        let bytes = info.to_bytes().unwrap();
        assert_eq!(parse_device_info(&bytes), Ok(info));
        assert!(parse_device_info(&[1]).is_err());

        let desc = DevicePropDesc {
            code: prop::USB_MODE,
            get_set: crate::ptp::GetSet::GetSet,
            factory_default: Value::UInt16(0),
            current: Value::UInt16(1),
            form: crate::ptp::PropertyForm::None,
        };
        let desc_bytes = desc.to_bytes().unwrap();
        assert_eq!(parse_device_prop_desc(&desc_bytes), Ok(desc));
        assert!(parse_device_prop_desc(&[1]).is_err());

        let obj = ObjectInfo {
            object_format: 0x3801,
            object_compressed_size: 42,
            filename: String::from("DSCF0001.JPG"),
            ..ObjectInfo::default()
        };
        let obj_bytes = obj.to_bytes().unwrap();
        assert_eq!(parse_object_info(&obj_bytes), Ok(obj));
        assert!(parse_object_info(&[1]).is_err());
    }

    proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_device_info(&bytes);
            let _ = parse_device_prop_desc(&bytes);
            let _ = parse_object_info(&bytes);
            let _ = parse_prop_scalar(&bytes);
            let _ = parse_events(&bytes);
        }
    }
}
