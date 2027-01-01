//! Pure-Rust MQTT 3.1.1 client and Home Assistant `event.mqtt` publisher.
//!
//! Zero external MQTT or JSON crates are required: this module implements a total, panic-free
//! MQTT 3.1.1 wire codec (`CONNECT`, `CONNACK`, `PUBLISH` `QoS` 0/1, `PUBACK`, `PINGREQ`,
//! `PINGRESP`, `DISCONNECT`), a safe JSON serializer for Home Assistant MQTT discovery and event
//! payloads, and a bounded-queue async client generic over `AsyncRead + AsyncWrite`.
//!
//! Security and delivery contracts:
//! - Authentication is mandatory: non-empty `username` and `password` (`Secret`) are enforced
//!   during validation and redacted in `Debug` output.
//! - Event publications hardcode `retain = false` by construction so Home Assistant never replays
//!   stale detection events across restarts.
//! - Availability (`online`/`offline` + LWT) and Home Assistant discovery documents are published
//!   with `retain = true`.
//! - Callers enqueue events through [`MqttSink::try_publish`], which never blocks and increments
//!   [`MqttStats::events_dropped`] when the bounded queue is full or closed; queued messages that
//!   expire past [`MqttConfig::event_ttl`] across a broker outage, post-dequeue broker publish
//!   failures, and oversized outbound event payloads (`> MAX_PUBLISH_PAYLOAD_BYTES`, dropped
//!   without disconnecting the MQTT session while inbound [`MqttError::PacketTooLarge`] still
//!   disconnects) also increment [`MqttStats::events_dropped`].
//!
//! References:
//! - [MQTT Version 3.1.1 (OASIS Standard)](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html)
//! - [Home Assistant MQTT Event integration](https://www.home-assistant.io/integrations/event.mqtt/)
//! - [Home Assistant MQTT Discovery](https://www.home-assistant.io/integrations/mqtt/#mqtt-discovery)
//! - `docs/architecture.md`, object detection core contract

use std::collections::{BTreeSet, VecDeque};
use std::fmt::{self, Write as _};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time;
use zeroize::Zeroizing;

use crate::MAX_CONFIGURED_DURATION;
use crate::secret::{Secret, is_unprintable};

use super::types::{DetectionEvent, EventKind, NormalizedBox, ObjectClass};

/// Default MQTT topic prefix (`"tethercam"`).
pub const DEFAULT_TOPIC_PREFIX: &str = "tethercam";

/// Default Home Assistant MQTT discovery prefix (`"homeassistant"`).
pub const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";

/// Default bounded outbound event queue capacity (`32`).
pub const DEFAULT_QUEUE_CAPACITY: usize = 32;

/// Default MQTT keep-alive interval in seconds (`30`).
pub const DEFAULT_KEEP_ALIVE_SECS: u16 = 30;

/// Default per-operation broker I/O timeout (`5s`).
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default initial reconnect backoff (`250ms`).
pub const DEFAULT_BACKOFF_INITIAL: Duration = Duration::from_millis(250);

/// Default maximum reconnect backoff (`30s`).
pub const DEFAULT_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Default maximum age for queued detection events and still notifications (`30s`).
///
/// Messages older than this when dequeued for publishing are dropped instead of being replayed
/// after a broker outage.
pub const DEFAULT_EVENT_TTL: Duration = Duration::from_secs(30);

/// Availability payload published while connected.
pub const AVAILABILITY_ONLINE: &[u8] = b"online";

/// Availability payload published as LWT and on clean shutdown.
pub const AVAILABILITY_OFFLINE: &[u8] = b"offline";

const PROTOCOL_NAME: &[u8] = b"MQTT";
const PROTOCOL_LEVEL_3_1_1: u8 = 4;
const MAX_MQTT_STRING_BYTES: usize = u16::MAX as usize;
const MAX_REMAINING_LEN: usize = 268_435_455;
const MAX_DECODE_REMAINING_LEN: usize = 256 * 1024;
const MAX_PUBLISH_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_IDENTIFIER_BYTES: usize = 128;
const MAX_TOPIC_PREFIX_BYTES: usize = 256;
const MAX_DEVICE_TEXT_BYTES: usize = 256;
const MAX_QUEUE_CAPACITY: usize = 4096;

/// Errors returned by MQTT configuration, wire codec, or client session operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MqttError {
    /// Configuration validation failed.
    #[error("invalid MQTT configuration: {0}")]
    InvalidConfig(&'static str),
    /// An MQTT topic name violated MQTT 3.1.1 or safety rules.
    #[error("invalid MQTT topic: {0}")]
    InvalidTopic(&'static str),
    /// A UTF-8 string exceeded the MQTT 3.1.1 65,535-byte field limit.
    #[error("MQTT string length '{len}' exceeds maximum {MAX_MQTT_STRING_BYTES} bytes")]
    StringTooLong {
        /// Actual byte length.
        len: usize,
    },
    /// Packet payload exceeded the supported MQTT remaining-length limit.
    #[error("MQTT packet remaining length '{len}' exceeds limit")]
    PacketTooLarge {
        /// Actual remaining length.
        len: usize,
    },
    /// Decoded wire bytes violated MQTT 3.1.1 framing or flags.
    #[error("malformed MQTT packet: {0}")]
    MalformedPacket(&'static str),
    /// The buffer did not yet hold a complete MQTT packet.
    #[error("truncated MQTT packet")]
    Truncated,
    /// The broker rejected the `CONNECT` handshake with a non-zero `CONNACK` return code.
    #[error("MQTT broker rejected connection: {0}")]
    ConnectRejected(ConnackCode),
    /// The broker returned a valid packet that was not expected in the current state.
    #[error("unexpected MQTT packet: {0}")]
    UnexpectedPacket(&'static str),
    /// A `PUBACK` carried a different packet identifier than the in-flight `PUBLISH`.
    #[error("MQTT PUBACK packet id mismatch: expected '{expected}', got '{actual}'")]
    PubackMismatch {
        /// Packet identifier sent in `PUBLISH`.
        expected: u16,
        /// Packet identifier returned in `PUBACK`.
        actual: u16,
    },
    /// A broker connect, read, or write timed out.
    #[error("MQTT broker operation timed out")]
    Timeout,
    /// Underlying stream I/O failed.
    #[error("MQTT I/O error: {0}")]
    Io(#[from] io::Error),
}

/// MQTT Quality of Service level supported for outbound event publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Qos {
    /// `QoS 0`: fire-and-forget delivery.
    AtMostOnce = 0,
    /// `QoS 1`: broker acknowledges each publish with `PUBACK`.
    AtLeastOnce = 1,
}

/// MQTT 3.1.1 `CONNACK` return codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnackCode {
    /// `0x00`: Connection Accepted.
    Accepted,
    /// `0x01`: Connection Refused, unacceptable protocol version.
    UnacceptableProtocolVersion,
    /// `0x02`: Connection Refused, identifier rejected.
    IdentifierRejected,
    /// `0x03`: Connection Refused, Server unavailable.
    ServerUnavailable,
    /// `0x04`: Connection Refused, bad user name or password.
    BadCredentials,
    /// `0x05`: Connection Refused, not authorized.
    NotAuthorized,
}

impl ConnackCode {
    /// Parse a raw `CONNACK` return-code byte.
    ///
    /// # Errors
    /// [`MqttError::MalformedPacket`] for undefined return-code values (`>= 6`).
    pub const fn from_byte(code: u8) -> Result<Self, MqttError> {
        match code {
            0 => Ok(Self::Accepted),
            1 => Ok(Self::UnacceptableProtocolVersion),
            2 => Ok(Self::IdentifierRejected),
            3 => Ok(Self::ServerUnavailable),
            4 => Ok(Self::BadCredentials),
            5 => Ok(Self::NotAuthorized),
            _ => Err(MqttError::MalformedPacket("unknown CONNACK return code")),
        }
    }

    /// Stable human-readable label for this return code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::UnacceptableProtocolVersion => "unacceptable_protocol_version",
            Self::IdentifierRejected => "identifier_rejected",
            Self::ServerUnavailable => "server_unavailable",
            Self::BadCredentials => "bad_credentials",
            Self::NotAuthorized => "not_authorized",
        }
    }
}

impl fmt::Display for ConnackCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Decoded broker-to-client MQTT 3.1.1 packets handled by this client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerPacket {
    /// `CONNACK` response to `CONNECT`.
    Connack {
        /// Whether the broker resumed a previous session.
        session_present: bool,
        /// Connection return code.
        code: ConnackCode,
    },
    /// `PUBACK` acknowledgement for a `QoS 1` `PUBLISH`.
    Puback {
        /// Acknowledged non-zero packet identifier.
        packet_id: u16,
    },
    /// `PINGRESP` response to `PINGREQ`.
    Pingresp,
}

/// Borrowed parameters for encoding an MQTT 3.1.1 `CONNECT` packet.
pub struct ConnectPacket<'a> {
    /// Client identifier.
    pub client_id: &'a str,
    /// Keep-alive interval in seconds.
    pub keep_alive_secs: u16,
    /// Required authentication username.
    pub username: &'a Secret,
    /// Required authentication password.
    pub password: &'a Secret,
    /// Last-Will-and-Testament topic.
    pub will_topic: &'a str,
    /// Last-Will-and-Testament payload bytes.
    pub will_payload: &'a [u8],
    /// Whether the broker retains the Last-Will-and-Testament message.
    pub will_retain: bool,
}

impl fmt::Debug for ConnectPacket<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectPacket")
            .field("client_id", &self.client_id)
            .field("keep_alive_secs", &self.keep_alive_secs)
            .field("username", &self.username)
            .field("password", &self.password)
            .field("will_topic", &self.will_topic)
            .field("will_payload_len", &self.will_payload.len())
            .field("will_retain", &self.will_retain)
            .finish()
    }
}

/// Validate an MQTT 3.1.1 publish topic name.
///
/// Rejects empty topics, lengths over 65,535 bytes, wildcard characters (`+`, `#`), and control,
/// format, or separator characters (including `NUL`).
///
/// # Errors
/// [`MqttError::InvalidTopic`] if any constraint is violated.
pub fn validate_publish_topic(topic: &str) -> Result<(), MqttError> {
    if topic.is_empty() {
        return Err(MqttError::InvalidTopic("topic must not be empty"));
    }
    if topic.len() > MAX_MQTT_STRING_BYTES {
        return Err(MqttError::InvalidTopic("topic exceeds 65535 bytes"));
    }
    if topic
        .chars()
        .any(|c| c == '+' || c == '#' || is_unprintable(c))
    {
        return Err(MqttError::InvalidTopic(
            "topic must not contain wildcards or unprintable characters",
        ));
    }
    Ok(())
}

pub(crate) fn validate_topic_prefix(prefix: &str) -> Result<(), MqttError> {
    validate_publish_topic(prefix)?;
    if prefix.len() > MAX_TOPIC_PREFIX_BYTES
        || prefix.starts_with('/')
        || prefix.ends_with('/')
        || prefix.contains("//")
    {
        return Err(MqttError::InvalidTopic(
            "topic prefix must be <= 256 bytes without leading, trailing, or empty segments",
        ));
    }
    Ok(())
}

fn validate_identifier(id: &str, err: &'static str) -> Result<(), MqttError> {
    if id.is_empty()
        || id.len() > MAX_IDENTIFIER_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(MqttError::InvalidConfig(err));
    }
    Ok(())
}

fn validate_mqtt_string(s: &str) -> Result<(), MqttError> {
    if s.len() > MAX_MQTT_STRING_BYTES {
        return Err(MqttError::StringTooLong { len: s.len() });
    }
    if s.contains('\0') {
        return Err(MqttError::MalformedPacket(
            "MQTT string must not contain NUL",
        ));
    }
    Ok(())
}

/// Encode an MQTT 3.1.1 variable-length integer (1 to 4 bytes).
///
/// # Errors
/// [`MqttError::PacketTooLarge`] when `len > 268_435_455`.
pub fn encode_remaining_len(len: usize, out: &mut Vec<u8>) -> Result<(), MqttError> {
    if len > MAX_REMAINING_LEN {
        return Err(MqttError::PacketTooLarge { len });
    }
    push_remaining_len(len, out);
    Ok(())
}

fn push_remaining_len(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = u8::try_from(len & 0x7F).unwrap_or(0);
        len >>= 7;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            return;
        }
    }
}

/// Decode an MQTT 3.1.1 variable-length remaining-length field from `bytes`.
///
/// Returns `(remaining_length, bytes_consumed)`. Total over arbitrary slices: never panics.
///
/// # Errors
/// - [`MqttError::Truncated`] when the continuation bit indicates more bytes are needed
/// - [`MqttError::MalformedPacket`] when the encoding exceeds 4 bytes or is overlong
pub fn decode_remaining_len(bytes: &[u8]) -> Result<(usize, usize), MqttError> {
    let mut value = 0_usize;
    let mut shift = 0_u32;
    for (idx, &byte) in bytes.iter().take(4).enumerate() {
        if idx > 0 && byte == 0 {
            return Err(MqttError::MalformedPacket(
                "overlong remaining length encoding",
            ));
        }
        value |= usize::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, idx + 1));
        }
        shift += 7;
    }
    if bytes.len() >= 4 {
        Err(MqttError::MalformedPacket(
            "remaining length exceeds 4 bytes",
        ))
    } else {
        Err(MqttError::Truncated)
    }
}

fn push_u16_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn pack_connect_frame(pkt: &ConnectPacket<'_>) -> Vec<u8> {
    let username = pkt.username.expose().as_bytes();
    let password = pkt.password.expose().as_bytes();
    // Variable header: 2-byte len + 4-byte "MQTT" + 1-byte level + 1-byte flags + 2-byte keepalive.
    let body_len = 2
        + PROTOCOL_NAME.len()
        + 1
        + 1
        + 2
        + (2 + pkt.client_id.len())
        + (2 + pkt.will_topic.len())
        + (2 + pkt.will_payload.len())
        + (2 + username.len())
        + (2 + password.len());

    // Pre-size once so credentials are written directly into the caller's buffer without
    // intermediate copies or reallocations.
    let mut out = Vec::with_capacity(5 + body_len);
    out.push(0x10);
    push_remaining_len(body_len, &mut out);
    push_u16_bytes(&mut out, PROTOCOL_NAME);
    out.push(PROTOCOL_LEVEL_3_1_1);
    // Clean session (0x02) | Will flag (0x04) | Will retain (0x20 if set) | Password (0x40) | Username (0x80)
    let flags = 0x02 | 0x04 | (u8::from(pkt.will_retain) << 5) | 0x40 | 0x80;
    out.push(flags);
    out.extend_from_slice(&pkt.keep_alive_secs.to_be_bytes());
    push_u16_bytes(&mut out, pkt.client_id.as_bytes());
    push_u16_bytes(&mut out, pkt.will_topic.as_bytes());
    push_u16_bytes(&mut out, pkt.will_payload);
    push_u16_bytes(&mut out, username);
    push_u16_bytes(&mut out, password);
    out
}

fn pack_publish_frame(
    topic: &str, payload: &[u8], qos: Qos, packet_id: Option<u16>, retain: bool,
) -> Vec<u8> {
    let body_len = 2 + topic.len() + usize::from(packet_id.is_some()) * 2 + payload.len();
    let header = 0x30 | ((qos as u8) << 1) | u8::from(retain);
    // Single allocation: 1 fixed-header byte + up to 4 remaining-length VBI bytes + body.
    let mut out = Vec::with_capacity(5 + body_len);
    out.push(header);
    push_remaining_len(body_len, &mut out);
    push_u16_bytes(&mut out, topic.as_bytes());
    if let Some(id) = packet_id {
        out.extend_from_slice(&id.to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

/// Encode an MQTT 3.1.1 `CONNECT` packet (`clean_session = true`, mandatory username + password,
/// and `QoS 0` Last-Will-and-Testament).
///
/// # Errors
/// Returns [`MqttError`] if credentials are empty, `will_topic` is invalid, or any string/payload
/// exceeds MQTT 3.1.1 length limits.
pub fn encode_connect(pkt: &ConnectPacket<'_>) -> Result<Vec<u8>, MqttError> {
    if pkt.client_id.is_empty() {
        return Err(MqttError::InvalidConfig("client_id must not be empty"));
    }
    if pkt.username.expose().is_empty() || pkt.password.expose().is_empty() {
        return Err(MqttError::InvalidConfig(
            "MQTT username and password must be non-empty",
        ));
    }
    validate_publish_topic(pkt.will_topic)?;
    if pkt.will_payload.len() > MAX_MQTT_STRING_BYTES {
        return Err(MqttError::StringTooLong {
            len: pkt.will_payload.len(),
        });
    }
    for field in [pkt.client_id, pkt.username.expose(), pkt.password.expose()] {
        validate_mqtt_string(field)?;
    }
    Ok(pack_connect_frame(pkt))
}

/// Encode an MQTT 3.1.1 `PUBLISH` packet (`QoS 0` or `QoS 1`).
///
/// # Errors
/// Returns [`MqttError`] if `topic` is invalid, `packet_id` disagrees with `qos` (missing or `0`
/// for `QoS 1`, present for `QoS 0`), or `payload` exceeds the bounded publish limit.
pub fn encode_publish(
    topic: &str, payload: &[u8], qos: Qos, packet_id: Option<u16>, retain: bool,
) -> Result<Vec<u8>, MqttError> {
    validate_publish_topic(topic)?;
    if payload.len() > MAX_PUBLISH_PAYLOAD_BYTES {
        return Err(MqttError::PacketTooLarge { len: payload.len() });
    }
    let validated_id = match (qos, packet_id) {
        (Qos::AtMostOnce, None) => None,
        (Qos::AtLeastOnce, Some(id)) if id != 0 => Some(id),
        _ => {
            return Err(MqttError::MalformedPacket(
                "PUBLISH packet_id must be None for QoS 0 and Some(non-zero) for QoS 1",
            ));
        }
    };
    Ok(pack_publish_frame(
        topic,
        payload,
        qos,
        validated_id,
        retain,
    ))
}

/// Encode an MQTT 3.1.1 `PINGREQ` packet.
#[must_use]
pub const fn encode_pingreq() -> [u8; 2] {
    [0xC0, 0x00]
}

/// Encode an MQTT 3.1.1 `DISCONNECT` packet.
#[must_use]
pub const fn encode_disconnect() -> [u8; 2] {
    [0xE0, 0x00]
}

/// Decode one broker-to-client MQTT 3.1.1 packet from the front of `buf`.
///
/// Returns `(packet, bytes_consumed)`. Total over arbitrary byte slices: never panics.
///
/// # Errors
/// - [`MqttError::Truncated`] when more bytes are required
/// - [`MqttError::PacketTooLarge`] when the declared remaining length exceeds the safety cap
/// - [`MqttError::MalformedPacket`] when the packet type, flags, length, or fields are invalid
pub fn decode_server_packet(buf: &[u8]) -> Result<(ServerPacket, usize), MqttError> {
    let Some(&header) = buf.first() else {
        return Err(MqttError::Truncated);
    };
    let rest = buf.get(1..).unwrap_or(&[]);
    let (rem_len, var_len) = decode_remaining_len(rest)?;
    if rem_len > MAX_DECODE_REMAINING_LEN {
        return Err(MqttError::PacketTooLarge { len: rem_len });
    }
    let header_len = 1 + var_len;
    let total_len = header_len.saturating_add(rem_len);
    let packet_type = header >> 4;
    let flags = header & 0x0F;
    let packet = match (packet_type, flags) {
        (2, 0) => {
            if rem_len != 2 {
                return Err(MqttError::MalformedPacket(
                    "CONNACK remaining length must be 2",
                ));
            }
            let Some(&[ack_flags, rc]) = buf.get(header_len..total_len) else {
                return Err(MqttError::Truncated);
            };
            if ack_flags > 1 {
                return Err(MqttError::MalformedPacket(
                    "CONNACK reserved flags must be zero",
                ));
            }
            ServerPacket::Connack {
                session_present: ack_flags == 1,
                code: ConnackCode::from_byte(rc)?,
            }
        }
        (4, 0) => {
            if rem_len != 2 {
                return Err(MqttError::MalformedPacket(
                    "PUBACK remaining length must be 2",
                ));
            }
            let Some(&[hi, lo]) = buf.get(header_len..total_len) else {
                return Err(MqttError::Truncated);
            };
            let packet_id = u16::from_be_bytes([hi, lo]);
            if packet_id == 0 {
                return Err(MqttError::MalformedPacket(
                    "PUBACK packet identifier must be non-zero",
                ));
            }
            ServerPacket::Puback { packet_id }
        }
        (13, 0) => {
            if rem_len != 0 {
                return Err(MqttError::MalformedPacket(
                    "PINGRESP remaining length must be 0",
                ));
            }
            ServerPacket::Pingresp
        }
        _ => {
            return Err(MqttError::MalformedPacket(
                "unsupported or invalid MQTT packet type/flags",
            ));
        }
    };
    Ok((packet, total_len))
}

// --- Home Assistant `event.mqtt` topics and pure-Rust JSON builders ---

/// Outbound detection event enriched with monotonic timestamp and normalized boxes for MQTT.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MqttEvent {
    /// Core lifecycle transition event.
    pub event: DetectionEvent,
    /// Monotonic capture timestamp in milliseconds (for receiver-side ordering / diagnostics).
    pub captured_mono_ms: u64,
    /// Zero or more normalized bounding boxes associated with this event.
    pub boxes: Vec<NormalizedBox>,
}

impl MqttEvent {
    /// Construct an [`MqttEvent`] from a [`DetectionEvent`], populating `boxes` from `event.bbox`.
    #[must_use]
    pub fn from_detection(event: DetectionEvent, captured_mono_ms: u64) -> Self {
        let boxes = event.bbox.into_iter().collect();
        Self {
            event,
            captured_mono_ms,
            boxes,
        }
    }
}

/// Outbound metadata notification published to `<topic_prefix>/events/still` once an
/// event-triggered full-resolution still is resident in memory.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct MqttEventStill {
    /// Originating detection lifecycle event identifier.
    pub event_id: String,
    /// Object class that triggered the capture.
    pub class: ObjectClass,
    /// Detection confidence that triggered the capture.
    pub confidence: f32,
    /// Wall-clock UTC capture timestamp in milliseconds since the Unix epoch.
    pub captured_utc_ms: i64,
    /// Still image width in pixels (from JPEG header).
    pub width: u32,
    /// Still image height in pixels (from JPEG header).
    pub height: u32,
    /// Validated JPEG size in bytes.
    pub bytes: usize,
    /// Authenticated HTTP path serving the JPEG (`"/tethercam/event-snapshot"`).
    pub snapshot_path: String,
}

impl MqttEventStill {
    /// Construct an [`MqttEventStill`] metadata notification.
    #[must_use]
    pub fn new(
        event_id: String, class: ObjectClass, confidence: f32, captured_utc_ms: i64, width: u32,
        height: u32, bytes: usize, snapshot_path: String,
    ) -> Self {
        Self {
            event_id,
            class,
            confidence,
            captured_utc_ms,
            width,
            height,
            bytes,
            snapshot_path,
        }
    }
}

/// Availability topic `<topic_prefix>/availability`.
#[must_use]
pub fn availability_topic(topic_prefix: &str) -> String {
    format!("{topic_prefix}/availability")
}

/// Home Assistant MQTT discovery topic `<discovery_prefix>/event/<device_id>_<class>/config`.
#[must_use]
pub fn discovery_topic(discovery_prefix: &str, device_id: &str, class: ObjectClass) -> String {
    format!(
        "{discovery_prefix}/event/{device_id}_{}/config",
        class.as_str()
    )
}

/// Event state topic `<topic_prefix>/events/<class>`.
#[must_use]
pub fn event_topic(topic_prefix: &str, class: ObjectClass) -> String {
    format!("{topic_prefix}/events/{}", class.as_str())
}

/// Event-still notification topic `<topic_prefix>/events/still`.
#[must_use]
pub fn event_still_topic(topic_prefix: &str) -> String {
    format!("{topic_prefix}/events/still")
}

/// Build the Home Assistant `event.mqtt` discovery JSON payload for `class`.
///
/// Sets the entity `"name"` to the class title (`"Person"` or `"Vehicle"`) and leaves
/// `config.device_name` on `"device.name"` so Home Assistant prefixes the device name once
/// (`"tethercam Person"`, `"tethercam Vehicle"`). Emits only configured synthetic/display device
/// metadata, never credentials, IP addresses, or hardware serial numbers.
#[must_use]
pub fn build_ha_discovery_payload(config: &MqttConfig, class: ObjectClass) -> String {
    let class_str = class.as_str();
    let class_title = match class {
        ObjectClass::Person => "Person",
        ObjectClass::Vehicle => "Vehicle",
    };
    let state_topic = event_topic(&config.topic_prefix, class);
    let avail_topic = availability_topic(&config.topic_prefix);
    let unique_id = format!("{}_{class_str}", config.device_id);

    let mut out = String::with_capacity(384);
    out.push_str("{\"platform\":\"event\",\"name\":");
    push_json_string(&mut out, class_title);
    out.push_str(",\"state_topic\":");
    push_json_string(&mut out, &state_topic);
    out.push_str(",\"event_types\":[\"start\",\"update\",\"end\",\"unavailable\"]");
    out.push_str(",\"availability_topic\":");
    push_json_string(&mut out, &avail_topic);
    out.push_str(",\"payload_available\":\"online\",\"payload_not_available\":\"offline\"");
    out.push_str(",\"unique_id\":");
    push_json_string(&mut out, &unique_id);
    out.push_str(",\"device\":{\"identifiers\":[");
    push_json_string(&mut out, &config.device_id);
    out.push_str("],\"name\":");
    push_json_string(&mut out, &config.device_name);
    out.push_str(",\"manufacturer\":\"tethercam\",\"model\":");
    push_json_string(&mut out, &config.device_model);
    out.push_str("}}");
    out
}

/// Build the Home Assistant `event.mqtt` JSON payload for `mqtt_event`.
#[must_use]
pub fn build_event_payload(run_id: &str, mqtt_event: &MqttEvent) -> String {
    let ev = &mqtt_event.event;
    let mut out = String::with_capacity(256);
    out.push_str("{\"event_type\":");
    push_json_string(&mut out, ev.kind.as_str());
    out.push_str(",\"event_id\":");
    push_json_string(&mut out, &ev.event_id);
    out.push_str(",\"run_id\":");
    push_json_string(&mut out, run_id);
    let _ = write!(out, ",\"session_gen\":{}", ev.session_gen);
    out.push_str(",\"class\":");
    push_json_string(&mut out, ev.class.as_str());
    out.push_str(",\"confidence\":");
    push_json_f32(&mut out, ev.confidence);
    let _ = write!(
        out,
        ",\"captured_utc_ms\":{},\"captured_mono_ms\":{},\"started_utc_ms\":{}",
        ev.event_utc_ms, mqtt_event.captured_mono_ms, ev.started_utc_ms
    );
    if let EventKind::End { reason } = ev.kind {
        out.push_str(",\"end_reason\":");
        push_json_string(&mut out, reason.as_str());
    }
    out.push_str(",\"boxes\":[");
    for (idx, bbox) in mqtt_event.boxes.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('[');
        push_json_f32(&mut out, bbox.x_min());
        out.push(',');
        push_json_f32(&mut out, bbox.y_min());
        out.push(',');
        push_json_f32(&mut out, bbox.x_max());
        out.push(',');
        push_json_f32(&mut out, bbox.y_max());
        out.push(']');
    }
    out.push_str("]}");
    out
}

/// Borrowed metadata fields shared between `/tethercam/status` `"event_still"` and
/// `<topic_prefix>/events/still` JSON payloads.
pub(crate) struct EventStillJson<'a> {
    pub(crate) event_id: &'a str,
    pub(crate) class: ObjectClass,
    pub(crate) confidence: f32,
    pub(crate) captured_utc_ms: i64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bytes: usize,
}

/// Append the shared 7 metadata JSON fields for an event-triggered still (without surrounding
/// braces) into `out`.
pub(crate) fn push_event_still_fields(out: &mut String, fields: &EventStillJson<'_>) {
    out.push_str("\"event_id\":");
    push_json_string(out, fields.event_id);
    out.push_str(",\"class\":");
    push_json_string(out, fields.class.as_str());
    out.push_str(",\"confidence\":");
    push_json_f32(out, fields.confidence);
    let _ = write!(
        out,
        ",\"captured_utc_ms\":{},\"width\":{},\"height\":{},\"bytes\":{}",
        fields.captured_utc_ms, fields.width, fields.height, fields.bytes
    );
}

/// Build the non-retained JSON payload for `<topic_prefix>/events/still`.
#[must_use]
pub fn build_event_still_payload(still: &MqttEventStill) -> String {
    let mut out = String::with_capacity(256);
    out.push('{');
    push_event_still_fields(
        &mut out,
        &EventStillJson {
            event_id: &still.event_id,
            class: still.class,
            confidence: still.confidence,
            captured_utc_ms: still.captured_utc_ms,
            width: still.width,
            height: still.height,
            bytes: still.bytes,
        },
    );
    out.push_str(",\"snapshot_path\":");
    push_json_string(&mut out, &still.snapshot_path);
    out.push('}');
    out
}

fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json_f32(out: &mut String, v: f32) {
    // Round to 4 decimal places for compact deterministic JSON; non-finite values fall back to 0.
    let finite = if v.is_finite() { v } else { 0.0 };
    let _ = write!(out, "{finite:.4}");
}

// --- Async MQTT client & bounded non-blocking sink ---

/// Configuration for [`MqttClient`] and [`MqttSink`].
#[derive(Clone)]
#[non_exhaustive]
pub struct MqttConfig {
    /// Required MQTT authentication username (redacted in `Debug`).
    pub username: Secret,
    /// Required MQTT authentication password (redacted in `Debug`).
    pub password: Secret,
    /// MQTT client identifier sent in `CONNECT`.
    pub client_id: String,
    /// Topic prefix for availability and event topics (default [`DEFAULT_TOPIC_PREFIX`]).
    pub topic_prefix: String,
    /// Home Assistant discovery topic prefix (default [`DEFAULT_DISCOVERY_PREFIX`]).
    pub discovery_prefix: String,
    /// Stable synthetic device identifier used in HA discovery `unique_id` and `device.identifiers`.
    pub device_id: String,
    /// Human-readable device name advertised in HA discovery.
    pub device_name: String,
    /// Model label advertised in HA discovery.
    pub device_model: String,
    /// Per-process run identifier included in every published event payload.
    pub run_id: String,
    /// Object classes advertised via HA discovery.
    pub enabled_classes: BTreeSet<ObjectClass>,
    /// Delivery `QoS` for event publications (`retain` is always `false`).
    pub qos: Qos,
    /// MQTT keep-alive interval in seconds (default [`DEFAULT_KEEP_ALIVE_SECS`]).
    pub keep_alive_secs: u16,
    /// Bounded outbound queue capacity (`1..=4096`, default [`DEFAULT_QUEUE_CAPACITY`]).
    pub queue_capacity: usize,
    /// Timeout for broker connect, write, and acknowledgement reads (non-zero, `<= 1 year`,
    /// default [`DEFAULT_IO_TIMEOUT`]).
    pub io_timeout: Duration,
    /// Initial reconnect backoff delay (non-zero, `<= backoff_max`, `<= 1 year`, default
    /// [`DEFAULT_BACKOFF_INITIAL`]).
    pub backoff_initial: Duration,
    /// Maximum reconnect backoff delay (`>= backoff_initial`, `<= 1 year`, default
    /// [`DEFAULT_BACKOFF_MAX`]).
    pub backoff_max: Duration,
    /// Maximum age for queued detection events and still notifications before they are dropped on
    /// dequeue instead of replayed after a broker outage (non-zero, `<= 1 year`, default
    /// [`DEFAULT_EVENT_TTL`]).
    pub event_ttl: Duration,
}

impl fmt::Debug for MqttConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttConfig")
            .field("username", &self.username)
            .field("password", &self.password)
            .field("client_id", &self.client_id)
            .field("topic_prefix", &self.topic_prefix)
            .field("discovery_prefix", &self.discovery_prefix)
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("device_model", &self.device_model)
            .field("run_id", &self.run_id)
            .field("enabled_classes", &self.enabled_classes)
            .field("qos", &self.qos)
            .field("keep_alive_secs", &self.keep_alive_secs)
            .field("queue_capacity", &self.queue_capacity)
            .field("io_timeout", &self.io_timeout)
            .field("backoff_initial", &self.backoff_initial)
            .field("backoff_max", &self.backoff_max)
            .field("event_ttl", &self.event_ttl)
            .finish()
    }
}

impl MqttConfig {
    /// Construct an [`MqttConfig`] with required credentials and safe defaults.
    #[must_use]
    pub fn new(
        username: Secret, password: Secret, client_id: impl Into<String>,
        device_id: impl Into<String>, run_id: impl Into<String>,
    ) -> Self {
        Self {
            username,
            password,
            client_id: client_id.into(),
            topic_prefix: DEFAULT_TOPIC_PREFIX.into(),
            discovery_prefix: DEFAULT_DISCOVERY_PREFIX.into(),
            device_id: device_id.into(),
            device_name: "tethercam".into(),
            device_model: "USB camera bridge".into(),
            run_id: run_id.into(),
            enabled_classes: ObjectClass::ALL.iter().copied().collect(),
            qos: Qos::AtLeastOnce,
            keep_alive_secs: DEFAULT_KEEP_ALIVE_SECS,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            io_timeout: DEFAULT_IO_TIMEOUT,
            backoff_initial: DEFAULT_BACKOFF_INITIAL,
            backoff_max: DEFAULT_BACKOFF_MAX,
            event_ttl: DEFAULT_EVENT_TTL,
        }
    }

    /// Validate credentials, topic prefixes, identifiers, and queue/timing bounds.
    ///
    /// # Errors
    /// Returns [`MqttError::InvalidConfig`] or [`MqttError::InvalidTopic`] on invalid values.
    pub fn validate(&self) -> Result<(), MqttError> {
        if self.username.expose().is_empty() || self.password.expose().is_empty() {
            return Err(MqttError::InvalidConfig(
                "MQTT username and password must be non-empty",
            ));
        }
        validate_mqtt_string(self.username.expose())?;
        validate_mqtt_string(self.password.expose())?;
        validate_identifier(
            &self.client_id,
            "client_id must be 1..=128 ASCII alphanumeric, '-' or '_' characters",
        )?;
        validate_topic_prefix(&self.topic_prefix)?;
        validate_topic_prefix(&self.discovery_prefix)?;
        validate_identifier(
            &self.device_id,
            "device_id must be 1..=128 ASCII alphanumeric, '-' or '_' characters",
        )?;
        validate_identifier(
            &self.run_id,
            "run_id must be 1..=128 ASCII alphanumeric, '-' or '_' characters",
        )?;
        if self.device_name.trim().is_empty()
            || self.device_model.trim().is_empty()
            || self.device_name.len() > MAX_DEVICE_TEXT_BYTES
            || self.device_model.len() > MAX_DEVICE_TEXT_BYTES
        {
            return Err(MqttError::InvalidConfig(
                "device_name and device_model must be 1..=256 non-blank bytes",
            ));
        }
        if self.keep_alive_secs == 0 {
            return Err(MqttError::InvalidConfig("keep_alive_secs must be >= 1"));
        }
        if self.queue_capacity == 0 || self.queue_capacity > MAX_QUEUE_CAPACITY {
            return Err(MqttError::InvalidConfig(
                "queue_capacity must be in 1..=4096",
            ));
        }
        if self.io_timeout.is_zero() || self.io_timeout > MAX_CONFIGURED_DURATION {
            return Err(MqttError::InvalidConfig(
                "io_timeout must be > 0 and <= 1 year",
            ));
        }
        if self.backoff_initial.is_zero()
            || self.backoff_max < self.backoff_initial
            || self.backoff_max > MAX_CONFIGURED_DURATION
        {
            return Err(MqttError::InvalidConfig(
                "backoff_initial and backoff_max must be > 0 and <= 1 year, with backoff_initial <= backoff_max",
            ));
        }
        if self.event_ttl.is_zero() || self.event_ttl > MAX_CONFIGURED_DURATION {
            return Err(MqttError::InvalidConfig(
                "event_ttl must be > 0 and <= 1 year",
            ));
        }
        Ok(())
    }
}

/// Snapshot of cumulative [`MqttClient`] / [`MqttSink`] counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct MqttStats {
    /// Detection events successfully written (and acknowledged for `QoS 1`).
    pub events_published: u64,
    /// Events dropped because the bounded outbound queue was full or closed, because the message
    /// expired past [`MqttConfig::event_ttl`] before publishing, because publishing to the
    /// broker failed after dequeuing, or because the outbound event payload exceeded
    /// `MAX_PUBLISH_PAYLOAD_BYTES` (dropped without disconnecting the MQTT session; inbound
    /// [`MqttError::PacketTooLarge`] still disconnects).
    pub events_dropped: u64,
    /// Total broker connection attempts.
    pub connect_attempts: u64,
    /// Broker connection or session failures triggering reconnect.
    pub connect_failures: u64,
    /// Successful session establishments after an earlier failure.
    pub reconnects: u64,
    /// Keep-alive `PINGREQ` packets sent.
    pub pings_sent: u64,
}

#[derive(Default)]
struct MqttMetrics {
    events_published: AtomicU64,
    events_dropped: AtomicU64,
    connect_attempts: AtomicU64,
    connect_failures: AtomicU64,
    reconnects: AtomicU64,
    pings_sent: AtomicU64,
}

impl MqttMetrics {
    fn snapshot(&self) -> MqttStats {
        MqttStats {
            events_published: self.events_published.load(Ordering::Relaxed),
            events_dropped: self.events_dropped.load(Ordering::Relaxed),
            connect_attempts: self.connect_attempts.load(Ordering::Relaxed),
            connect_failures: self.connect_failures.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
            pings_sent: self.pings_sent.load(Ordering::Relaxed),
        }
    }
}

enum OutboundMessage {
    Detection(MqttEvent),
    EventStill(MqttEventStill),
}

struct QueuedMessage {
    enqueued_at: time::Instant,
    payload: OutboundMessage,
}

struct QueueInner {
    items: VecDeque<QueuedMessage>,
    closed: bool,
}

fn prune_expired_locked(inner: &mut QueueInner, now: time::Instant, ttl: Duration) -> u64 {
    let mut dropped = 0_u64;
    while let Some(front) = inner.items.front() {
        if now.saturating_duration_since(front.enqueued_at) > ttl {
            inner.items.pop_front();
            dropped += 1;
        } else {
            break;
        }
    }
    dropped
}

struct OutboundQueue {
    inner: Mutex<QueueInner>,
    notify: Notify,
    capacity: usize,
    event_ttl: Duration,
    metrics: Arc<MqttMetrics>,
}

impl OutboundQueue {
    fn new(capacity: usize, event_ttl: Duration, metrics: Arc<MqttMetrics>) -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                items: VecDeque::with_capacity(capacity),
                closed: false,
            }),
            notify: Notify::new(),
            capacity,
            event_ttl,
            metrics,
        }
    }

    fn lock(&self) -> MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn prune_expired(&self, inner: &mut QueueInner, now: time::Instant) {
        let dropped = prune_expired_locked(inner, now, self.event_ttl);
        if dropped > 0 {
            self.metrics
                .events_dropped
                .fetch_add(dropped, Ordering::Relaxed);
        }
    }

    fn enqueue(&self, payload: OutboundMessage) -> bool {
        let mut inner = self.lock();
        if inner.closed {
            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let now = time::Instant::now();
        self.prune_expired(&mut inner, now);
        if inner.items.len() >= self.capacity {
            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        inner.items.push_back(QueuedMessage {
            enqueued_at: now,
            payload,
        });
        drop(inner);
        self.notify.notify_one();
        true
    }

    fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_one();
    }

    fn is_closed_and_empty(&self, now: time::Instant) -> bool {
        let mut inner = self.lock();
        self.prune_expired(&mut inner, now);
        inner.closed && inner.items.is_empty()
    }

    fn available_capacity(&self) -> usize {
        self.capacity.saturating_sub(self.lock().items.len())
    }

    async fn recv(&self) -> Option<QueuedMessage> {
        loop {
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            {
                let mut inner = self.lock();
                self.prune_expired(&mut inner, time::Instant::now());
                if let Some(msg) = inner.items.pop_front() {
                    return Some(msg);
                }
                if inner.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    async fn wait_closed_and_empty(&self) {
        loop {
            let mut notified = std::pin::pin!(self.notify.notified());
            notified.as_mut().enable();
            let wait = {
                let mut inner = self.lock();
                let now = time::Instant::now();
                self.prune_expired(&mut inner, now);
                if !inner.closed {
                    None
                } else if let Some(last) = inner.items.back() {
                    // `prune_expired_locked` uses strict `>`, so wake 1 ns past expiry.
                    Some(
                        self.event_ttl
                            .saturating_sub(now.saturating_duration_since(last.enqueued_at))
                            .saturating_add(Duration::from_nanos(1)),
                    )
                } else {
                    return;
                }
            };
            match wait {
                None => notified.await,
                Some(delay) => time::sleep(delay).await,
            }
        }
    }
}

struct SinkCloseGuard {
    queue: Arc<OutboundQueue>,
}

impl Drop for SinkCloseGuard {
    fn drop(&mut self) {
        self.queue.close();
    }
}

/// Non-blocking, cloneable outbound event handle for [`MqttClient`].
#[derive(Clone)]
pub struct MqttSink {
    queue: Arc<OutboundQueue>,
    _close_guard: Arc<SinkCloseGuard>,
}

impl fmt::Debug for MqttSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttSink")
            .field("capacity", &self.queue.available_capacity())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl MqttSink {
    /// Enqueue `event` without blocking.
    ///
    /// Returns `true` if queued, or `false` (incrementing `events_dropped`) if the bounded queue
    /// is full or the client task has shut down.
    #[must_use]
    pub fn try_publish(&self, event: MqttEvent) -> bool {
        self.queue.enqueue(OutboundMessage::Detection(event))
    }

    /// Enqueue an event-still ready notification (`<topic_prefix>/events/still`) without blocking.
    ///
    /// Returns `true` if queued, or `false` (incrementing `events_dropped`) if the bounded queue
    /// is full or the client task has shut down.
    #[must_use]
    pub fn try_publish_still(&self, still: MqttEventStill) -> bool {
        self.queue.enqueue(OutboundMessage::EventStill(still))
    }

    /// Snapshot of cumulative MQTT client counters.
    #[must_use]
    pub fn stats(&self) -> MqttStats {
        self.queue.metrics.snapshot()
    }
}

/// Async transport connector producing an `AsyncRead + AsyncWrite` byte stream to a broker.
pub trait MqttConnector: Send + Sync {
    /// Stream type returned on a successful connect.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Open a fresh transport connection to the MQTT broker.
    fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

/// Standard TCP connector for [`MqttClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpConnector {
    addr: SocketAddr,
}

impl TcpConnector {
    /// Create a TCP connector targeting `addr`.
    #[must_use]
    pub const fn new(addr: SocketAddr) -> Self {
        Self { addr }
    }

    /// Configured target socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl MqttConnector for TcpConnector {
    type Stream = TcpStream;

    fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
        let addr = self.addr;
        async move { TcpStream::connect(addr).await }
    }
}

/// Async MQTT 3.1.1 client task driving connection lifecycle, discovery, keepalive, and event
/// publishing for Home Assistant `event.mqtt`.
pub struct MqttClient {
    config: MqttConfig,
    queue: Arc<OutboundQueue>,
    metrics: Arc<MqttMetrics>,
}

impl Drop for MqttClient {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl fmt::Debug for MqttClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttClient")
            .field("config", &self.config)
            .field("stats", &self.metrics.snapshot())
            .finish_non_exhaustive()
    }
}

trait AsyncIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncIo for T {}

type ShutdownFuture<'a> = Pin<&'a mut (dyn Future<Output = ()> + Send)>;

enum SessionOutcome {
    Shutdown,
    Disconnected,
}

enum SendEventOutcome {
    Published,
    Oversized { len: usize },
}

impl MqttClient {
    /// Validate `config` and construct a paired `(MqttSink, MqttClient)`.
    ///
    /// # Errors
    /// Returns [`MqttError`] if `config` fails validation.
    pub fn new(config: MqttConfig) -> Result<(MqttSink, Self), MqttError> {
        config.validate()?;
        let metrics = Arc::new(MqttMetrics::default());
        let queue = Arc::new(OutboundQueue::new(
            config.queue_capacity,
            config.event_ttl,
            Arc::clone(&metrics),
        ));
        let sink = MqttSink {
            queue: Arc::clone(&queue),
            _close_guard: Arc::new(SinkCloseGuard {
                queue: Arc::clone(&queue),
            }),
        };
        let client = Self {
            config,
            queue,
            metrics,
        };
        Ok((sink, client))
    }

    /// Snapshot of cumulative MQTT client counters.
    #[must_use]
    pub fn stats(&self) -> MqttStats {
        self.metrics.snapshot()
    }

    /// Run the client loop until `shutdown` resolves or all [`MqttSink`] handles are dropped.
    ///
    /// Reconnects with bounded exponential backoff on broker/network failures, and publishes
    /// retained `"offline"` availability followed by `DISCONNECT` on graceful shutdown.
    pub async fn run<C, F>(mut self, connector: C, shutdown: F)
    where
        C: MqttConnector,
        F: Future<Output = ()> + Send,
    {
        let mut shutdown = std::pin::pin!(shutdown);
        self.run_inner(&connector, shutdown.as_mut()).await;
    }

    async fn run_inner<C: MqttConnector>(
        &mut self, connector: &C, mut shutdown: ShutdownFuture<'_>,
    ) {
        let mut backoff = self.config.backoff_initial;
        let mut had_failure = false;

        loop {
            if self.queue.is_closed_and_empty(time::Instant::now()) {
                break;
            }
            self.metrics
                .connect_attempts
                .fetch_add(1, Ordering::Relaxed);
            let connect_res = tokio::select! {
                biased;
                () = &mut shutdown => break,
                () = self.queue.wait_closed_and_empty() => break,
                res = time::timeout(self.config.io_timeout, connector.connect()) => res,
            };

            let outcome = if let Ok(Ok(mut stream)) = connect_res {
                self.run_session(&mut stream, had_failure, &mut backoff, &mut shutdown)
                    .await
            } else {
                tracing::warn!(event = "mqtt_connect_failed");
                SessionOutcome::Disconnected
            };

            match outcome {
                SessionOutcome::Shutdown => break,
                SessionOutcome::Disconnected => {
                    self.metrics
                        .connect_failures
                        .fetch_add(1, Ordering::Relaxed);
                    had_failure = true;
                    if wait_backoff(
                        &mut backoff,
                        self.config.backoff_max,
                        &self.queue,
                        &mut shutdown,
                    )
                    .await
                    {
                        break;
                    }
                }
            }
        }
    }

    async fn run_session(
        &mut self, stream: &mut dyn AsyncIo, was_reconnect: bool, backoff: &mut Duration,
        shutdown: &mut ShutdownFuture<'_>,
    ) -> SessionOutcome {
        let mut read_buf = Vec::new();
        let handshake = tokio::select! {
            biased;
            res = self.handshake_and_announce(stream, &mut read_buf) => res,
            () = &mut *shutdown => return SessionOutcome::Shutdown,
        };
        if handshake.is_err() {
            return SessionOutcome::Disconnected;
        }
        *backoff = self.config.backoff_initial;
        if was_reconnect {
            self.metrics.reconnects.fetch_add(1, Ordering::Relaxed);
        }
        tracing::info!(event = "mqtt_connected");

        let keep_alive = Duration::from_secs(u64::from(self.config.keep_alive_secs));
        let mut ping_interval = time::interval_at(time::Instant::now() + keep_alive, keep_alive);
        ping_interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        let mut next_packet_id = 1_u16;
        let mut probe_buf = [0_u8; 64];

        loop {
            tokio::select! {
                biased;
                () = &mut *shutdown => {
                    self.graceful_disconnect(stream).await;
                    return SessionOutcome::Shutdown;
                }
                maybe_event = self.queue.recv() => {
                    let Some(queued) = maybe_event else {
                        self.graceful_disconnect(stream).await;
                        return SessionOutcome::Shutdown;
                    };
                    let send_res = tokio::select! {
                        biased;
                        res = self.send_event(stream, &mut read_buf, &queued.payload, &mut next_packet_id) => res,
                        () = &mut *shutdown => {
                            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
                            return SessionOutcome::Shutdown;
                        }
                    };
                    match send_res {
                        Ok(SendEventOutcome::Published) => {
                            self.metrics.events_published.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(SendEventOutcome::Oversized { len }) => {
                            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!(
                                event = "mqtt_publish_oversized",
                                payload_bytes = len,
                                max_bytes = MAX_PUBLISH_PAYLOAD_BYTES
                            );
                        }
                        Err(_) => {
                            self.metrics.events_dropped.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!(event = "mqtt_publish_failed");
                            return SessionOutcome::Disconnected;
                        }
                    }
                }
                _ = ping_interval.tick() => {
                    let ping_res = tokio::select! {
                        biased;
                        res = self.send_ping(stream, &mut read_buf) => res,
                        () = &mut *shutdown => return SessionOutcome::Shutdown,
                    };
                    if ping_res.is_err() {
                        tracing::warn!(event = "mqtt_ping_failed");
                        return SessionOutcome::Disconnected;
                    }
                }
                read_res = stream.read(&mut probe_buf) => {
                    // Any broker EOF, I/O error, or unexpected unsolicited packet ends the session.
                    let _ = read_res;
                    tracing::warn!(event = "mqtt_broker_disconnected");
                    return SessionOutcome::Disconnected;
                }
            }
        }
    }

    async fn handshake_and_announce(
        &self, stream: &mut dyn AsyncIo, read_buf: &mut Vec<u8>,
    ) -> Result<(), MqttError> {
        let avail_topic = availability_topic(&self.config.topic_prefix);
        // `MqttConfig::validate` already bounded all identifiers, prefixes, and credential lengths
        // within MQTT 3.1.1 wire limits; zeroize the transient credential-bearing wire buffer.
        let connect_pkt = Zeroizing::new(pack_connect_frame(&ConnectPacket {
            client_id: &self.config.client_id,
            keep_alive_secs: self.config.keep_alive_secs,
            username: &self.config.username,
            password: &self.config.password,
            will_topic: &avail_topic,
            will_payload: AVAILABILITY_OFFLINE,
            will_retain: true,
        }));
        write_all_timeout(stream, &connect_pkt, self.config.io_timeout).await?;

        let ack = read_packet_timeout(stream, read_buf, self.config.io_timeout).await?;
        match ack {
            ServerPacket::Connack {
                code: ConnackCode::Accepted,
                ..
            } => {}
            ServerPacket::Connack { code, .. } => {
                tracing::warn!(event = "mqtt_connect_rejected", code = code.as_str());
                return Err(MqttError::ConnectRejected(code));
            }
            _ => return Err(MqttError::UnexpectedPacket("expected CONNACK")),
        }

        // Publish retained availability "online" followed by retained HA discovery configs.
        let mut announcements = Vec::with_capacity(1 + self.config.enabled_classes.len());
        announcements.push(pack_publish_frame(
            &avail_topic,
            AVAILABILITY_ONLINE,
            Qos::AtMostOnce,
            None,
            true,
        ));
        for &class in &self.config.enabled_classes {
            let topic =
                discovery_topic(&self.config.discovery_prefix, &self.config.device_id, class);
            let payload = build_ha_discovery_payload(&self.config, class);
            announcements.push(pack_publish_frame(
                &topic,
                payload.as_bytes(),
                Qos::AtMostOnce,
                None,
                true,
            ));
        }
        for frame in &announcements {
            write_all_timeout(stream, frame, self.config.io_timeout).await?;
        }
        Ok(())
    }

    async fn send_event(
        &self, stream: &mut dyn AsyncIo, read_buf: &mut Vec<u8>, message: &OutboundMessage,
        next_packet_id: &mut u16,
    ) -> Result<SendEventOutcome, MqttError> {
        let (topic, payload) = match message {
            OutboundMessage::Detection(event) => (
                event_topic(&self.config.topic_prefix, event.event.class),
                build_event_payload(&self.config.run_id, event),
            ),
            OutboundMessage::EventStill(still) => (
                event_still_topic(&self.config.topic_prefix),
                build_event_still_payload(still),
            ),
        };
        if payload.len() > MAX_PUBLISH_PAYLOAD_BYTES {
            return Ok(SendEventOutcome::Oversized { len: payload.len() });
        }
        let (packet_id, advanced_id) = match self.config.qos {
            Qos::AtMostOnce => (None, *next_packet_id),
            Qos::AtLeastOnce => {
                let id = *next_packet_id;
                (Some(id), id.wrapping_add(1).max(1))
            }
        };
        // `MqttConfig::validate` already bounded `topic_prefix`, `next_packet_id` stays non-zero
        // for `QoS 1`, and `retain` is hardcoded `false` for all detection events.
        let pkt = pack_publish_frame(
            &topic,
            payload.as_bytes(),
            self.config.qos,
            packet_id,
            false,
        );
        *next_packet_id = advanced_id;
        write_all_timeout(stream, &pkt, self.config.io_timeout).await?;

        if let Some(expected_id) = packet_id {
            match read_packet_timeout(stream, read_buf, self.config.io_timeout).await? {
                ServerPacket::Puback { packet_id: actual } if actual == expected_id => {}
                ServerPacket::Puback { packet_id: actual } => {
                    return Err(MqttError::PubackMismatch {
                        expected: expected_id,
                        actual,
                    });
                }
                _ => return Err(MqttError::UnexpectedPacket("expected PUBACK")),
            }
        }
        Ok(SendEventOutcome::Published)
    }

    async fn send_ping(
        &self, stream: &mut dyn AsyncIo, read_buf: &mut Vec<u8>,
    ) -> Result<(), MqttError> {
        let ping = encode_pingreq();
        write_all_timeout(stream, &ping, self.config.io_timeout).await?;
        self.metrics.pings_sent.fetch_add(1, Ordering::Relaxed);
        match read_packet_timeout(stream, read_buf, self.config.io_timeout).await? {
            ServerPacket::Pingresp => Ok(()),
            _ => Err(MqttError::UnexpectedPacket("expected PINGRESP")),
        }
    }

    async fn graceful_disconnect(&self, stream: &mut dyn AsyncIo) {
        let avail_topic = availability_topic(&self.config.topic_prefix);
        let offline = pack_publish_frame(
            &avail_topic,
            AVAILABILITY_OFFLINE,
            Qos::AtMostOnce,
            None,
            true,
        );
        let disc = encode_disconnect();
        let _ = time::timeout(self.config.io_timeout, async {
            let _ = stream.write_all(&offline).await;
            let _ = stream.write_all(&disc).await;
            let _ = stream.flush().await;
            // Cleanly flush TLS `close_notify` (or TCP write-half shutdown) before closing.
            let _ = stream.shutdown().await;
        })
        .await;
        tracing::info!(event = "mqtt_disconnected");
    }
}

async fn wait_backoff(
    backoff: &mut Duration, max_backoff: Duration, queue: &OutboundQueue,
    shutdown: &mut ShutdownFuture<'_>,
) -> bool {
    let delay = *backoff;
    *backoff = delay.saturating_mul(2).min(max_backoff);
    tokio::select! {
        biased;
        () = &mut *shutdown => true,
        () = queue.wait_closed_and_empty() => true,
        () = time::sleep(delay) => false,
    }
}

async fn write_all_timeout(
    stream: &mut dyn AsyncIo, bytes: &[u8], timeout_dur: Duration,
) -> Result<(), MqttError> {
    time::timeout(timeout_dur, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| MqttError::Timeout)?
    .map_err(MqttError::Io)
}

async fn read_packet_timeout(
    stream: &mut dyn AsyncIo, buf: &mut Vec<u8>, timeout_dur: Duration,
) -> Result<ServerPacket, MqttError> {
    time::timeout(timeout_dur, read_server_packet(stream, buf))
        .await
        .map_err(|_| MqttError::Timeout)?
}

async fn read_server_packet(
    stream: &mut dyn AsyncIo, buf: &mut Vec<u8>,
) -> Result<ServerPacket, MqttError> {
    let mut chunk = [0_u8; 256];
    loop {
        match decode_server_packet(buf) {
            Ok((packet, consumed)) => {
                buf.drain(..consumed);
                return Ok(packet);
            }
            Err(MqttError::Truncated) => {
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    return Err(MqttError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "broker closed connection",
                    )));
                }
                buf.extend_from_slice(chunk.get(..n).unwrap_or(&[]));
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::task::{Context, Poll};

    use proptest::prelude::*;
    use tokio::io::{DuplexStream, ReadBuf};
    use tokio::net::TcpListener;
    use tracing::Dispatch;
    use tracing::instrument::WithSubscriber as _;
    use tracing::subscriber::NoSubscriber;

    use super::*;
    use crate::detect::types::EndReason;

    static LOG_ANCHORS: OnceLock<[Dispatch; 2]> = OnceLock::new();

    struct LogCapture {
        file: tempfile::NamedTempFile,
        dispatch: Dispatch,
    }

    impl LogCapture {
        fn new() -> Self {
            LOG_ANCHORS.get_or_init(|| {
                [
                    Dispatch::new(NoSubscriber::default()),
                    Dispatch::new(NoSubscriber::default()),
                ]
            });
            let file = tempfile::NamedTempFile::new().unwrap();
            let dispatch = Dispatch::new(
                tracing_subscriber::fmt()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(file.reopen().unwrap())
                    .finish(),
            );
            Self { file, dispatch }
        }

        fn dispatch(&self) -> Dispatch {
            self.dispatch.clone()
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.file.path()).unwrap()
        }
    }

    fn sample_config() -> MqttConfig {
        let mut cfg = MqttConfig::new(
            Secret::new("user-secret".into()),
            Secret::new("pass-secret".into()),
            "tethercam-test",
            "cam_test_01",
            "run_001",
        );
        cfg.io_timeout = Duration::from_secs(2);
        cfg.backoff_initial = Duration::from_millis(10);
        cfg.backoff_max = Duration::from_millis(40);
        cfg.keep_alive_secs = 1;
        cfg
    }

    fn sample_event(class: ObjectClass, kind: EventKind) -> MqttEvent {
        let bbox = match kind {
            EventKind::Start | EventKind::Update => {
                Some(NormalizedBox::new(0.1, 0.2, 0.5, 0.8).unwrap())
            }
            EventKind::End { .. } | EventKind::Unavailable => None,
        };
        MqttEvent::from_detection(
            DetectionEvent {
                event_id: "run_001-1".into(),
                session_gen: 3,
                frame_seq: Some(42),
                class,
                kind,
                confidence: 0.875,
                peak_confidence: 0.9,
                bbox,
                started_utc_ms: 1_700_000_000_000,
                event_utc_ms: 1_700_000_005_000,
            },
            12_345,
        )
    }

    /// Test helper: read one raw client-to-server MQTT packet `(header, body)` from a mock broker.
    async fn read_client_packet(stream: &mut DuplexStream) -> (u8, Vec<u8>) {
        let header = stream.read_u8().await.unwrap();
        let mut len = 0_usize;
        let mut shift = 0_u32;
        loop {
            let b = stream.read_u8().await.unwrap();
            len |= usize::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0_u8; len];
        stream.read_exact(&mut body).await.unwrap();
        (header, body)
    }

    /// Parse `(topic, packet_id, payload)` from a client `PUBLISH` packet body.
    fn parse_publish(header: u8, body: &[u8]) -> (String, Option<u16>, bool, Vec<u8>) {
        let retain = (header & 0x01) != 0;
        let qos = (header >> 1) & 0x03;
        let tlen = usize::from(u16::from_be_bytes([body[0], body[1]]));
        let topic = std::str::from_utf8(&body[2..2 + tlen]).unwrap().to_owned();
        let mut pos = 2 + tlen;
        let pid = if qos == 1 {
            let id = u16::from_be_bytes([body[pos], body[pos + 1]]);
            pos += 2;
            Some(id)
        } else {
            None
        };
        (topic, pid, retain, body[pos..].to_vec())
    }

    struct ScriptedConnector {
        streams: Mutex<Vec<io::Result<DuplexStream>>>,
        pending: Option<Arc<Notify>>,
    }

    impl ScriptedConnector {
        fn new(streams: Vec<io::Result<DuplexStream>>) -> Self {
            Self {
                streams: Mutex::new(streams),
                pending: None,
            }
        }

        fn pending(started: Arc<Notify>) -> Self {
            Self {
                streams: Mutex::new(Vec::new()),
                pending: Some(started),
            }
        }
    }

    impl MqttConnector for ScriptedConnector {
        type Stream = DuplexStream;

        fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
            let mut result = if let Some(started) = &self.pending {
                started.notify_one();
                None
            } else {
                let mut guard = self.streams.lock().unwrap();
                Some(if guard.is_empty() {
                    Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "no more scripted streams",
                    ))
                } else {
                    guard.remove(0)
                })
            };
            std::future::poll_fn(move |_| match result.take() {
                Some(res) => std::task::Poll::Ready(res),
                None => std::task::Poll::Pending,
            })
        }
    }

    #[test]
    fn wire_codec_connect_publish_ping_disconnect_and_errors() {
        let mut rem = Vec::new();
        for (value, expected_bytes) in [
            (0_usize, 1_usize),
            (127, 1),
            (128, 2),
            (321, 2),
            (16_383, 2),
            (16_384, 3),
            (2_097_151, 3),
            (2_097_152, 4),
            (268_435_455, 4),
        ] {
            rem.clear();
            encode_remaining_len(value, &mut rem).unwrap();
            assert_eq!(rem.len(), expected_bytes);
            assert_eq!(decode_remaining_len(&rem).unwrap(), (value, expected_bytes));
        }
        rem.clear();
        assert!(matches!(
            encode_remaining_len(MAX_REMAINING_LEN + 1, &mut rem),
            Err(MqttError::PacketTooLarge { .. })
        ));
        assert!(matches!(
            decode_remaining_len(&[0x80, 0x80]),
            Err(MqttError::Truncated)
        ));
        assert!(matches!(
            decode_remaining_len(&[0x80, 0x80, 0x80, 0x80]),
            Err(MqttError::MalformedPacket(_))
        ));

        let user = Secret::new("user-wire-secret".into());
        let pass = Secret::new("pass-wire-secret".into());
        let pkt = ConnectPacket {
            client_id: "cid",
            keep_alive_secs: 30,
            username: &user,
            password: &pass,
            will_topic: "tethercam/availability",
            will_payload: AVAILABILITY_OFFLINE,
            will_retain: true,
        };
        let dbg = format!("{pkt:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("user-wire-secret"));
        assert!(!dbg.contains("pass-wire-secret"));
        let raw = encode_connect(&pkt).unwrap();
        assert_eq!(raw[0], 0x10);
        assert!(raw.windows(4).any(|w| w == b"MQTT"));

        // Empty client_id and empty credentials rejected.
        let bad_cid = ConnectPacket {
            client_id: "",
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_cid),
            Err(MqttError::InvalidConfig(_))
        ));
        let empty_user = Secret::new(String::new());
        let bad_empty_user = ConnectPacket {
            username: &empty_user,
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_empty_user),
            Err(MqttError::InvalidConfig(_))
        ));
        let empty_pass = Secret::new(String::new());
        let bad_cred = ConnectPacket {
            password: &empty_pass,
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_cred),
            Err(MqttError::InvalidConfig(_))
        ));
        let bad_will_topic = ConnectPacket {
            will_topic: "bad/#/will",
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_will_topic),
            Err(MqttError::InvalidTopic(_))
        ));
        let big_will = vec![b'x'; MAX_MQTT_STRING_BYTES + 1];
        let bad_will_payload = ConnectPacket {
            will_payload: &big_will,
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_will_payload),
            Err(MqttError::StringTooLong { .. })
        ));
        let nul_user = Secret::new("u\0x".into());
        let bad_user = ConnectPacket {
            username: &nul_user,
            ..pkt
        };
        assert!(matches!(
            encode_connect(&bad_user),
            Err(MqttError::MalformedPacket(_))
        ));
    }

    #[test]
    fn decode_remaining_len_rejects_overlong_encodings() {
        for overlong in [
            &[0x80_u8, 0x00][..],
            &[0x80, 0x80, 0x00],
            &[0x80, 0x80, 0x80, 0x00],
        ] {
            assert!(
                matches!(
                    decode_remaining_len(overlong),
                    Err(MqttError::MalformedPacket(_))
                ),
                "{overlong:02x?}"
            );
        }
    }

    #[test]
    fn pack_publish_frame_roundtrips_qos0_and_qos1_without_extra_bytes() {
        let pub0 = encode_publish(
            "tethercam/events/person",
            b"{}",
            Qos::AtMostOnce,
            None,
            false,
        )
        .unwrap();
        assert_eq!(pub0.len(), 29);
        assert_eq!(
            parse_publish(pub0[0], &pub0[2..]),
            (
                "tethercam/events/person".into(),
                None,
                false,
                b"{}".to_vec()
            )
        );
        let pub1 = encode_publish(
            "tethercam/events/person",
            b"{}",
            Qos::AtLeastOnce,
            Some(7),
            true,
        )
        .unwrap();
        assert_eq!(pub1.len(), 31);
        assert_eq!(
            parse_publish(pub1[0], &pub1[2..]),
            (
                "tethercam/events/person".into(),
                Some(7),
                true,
                b"{}".to_vec()
            )
        );
    }

    #[test]
    fn wire_codec_publish_topics_and_strings() {
        let pub0 = encode_publish(
            "tethercam/events/person",
            b"{}",
            Qos::AtMostOnce,
            None,
            false,
        )
        .unwrap();
        assert_eq!(pub0[0], 0x30);
        let pub1 = encode_publish(
            "tethercam/events/person",
            b"{}",
            Qos::AtLeastOnce,
            Some(7),
            true,
        )
        .unwrap();
        assert_eq!(pub1[0], 0x33);
        assert!(matches!(
            encode_publish("bad/+/topic", b"{}", Qos::AtMostOnce, None, false),
            Err(MqttError::InvalidTopic(_))
        ));
        assert!(matches!(
            encode_publish(
                "tethercam/events/person",
                &vec![0_u8; MAX_PUBLISH_PAYLOAD_BYTES + 1],
                Qos::AtMostOnce,
                None,
                false,
            ),
            Err(MqttError::PacketTooLarge { .. })
        ));
        assert!(matches!(
            encode_publish(
                "tethercam/events/person",
                b"{}",
                Qos::AtLeastOnce,
                None,
                false
            ),
            Err(MqttError::MalformedPacket(_))
        ));
        assert!(matches!(
            encode_publish(
                "tethercam/events/person",
                b"{}",
                Qos::AtLeastOnce,
                Some(0),
                false
            ),
            Err(MqttError::MalformedPacket(_))
        ));
        assert!(matches!(
            encode_publish(
                "tethercam/events/person",
                b"{}",
                Qos::AtMostOnce,
                Some(1),
                false
            ),
            Err(MqttError::MalformedPacket(_))
        ));

        // Topic & string validation errors.
        assert!(matches!(
            validate_publish_topic(""),
            Err(MqttError::InvalidTopic(_))
        ));
        assert!(matches!(
            validate_publish_topic(&"a".repeat(MAX_MQTT_STRING_BYTES + 1)),
            Err(MqttError::InvalidTopic(_))
        ));
        for bad_topic in ["a/+/b", "a/#", "a\0b", "a\nb"] {
            assert!(matches!(
                validate_publish_topic(bad_topic),
                Err(MqttError::InvalidTopic(_))
            ));
        }
        assert!(matches!(
            validate_topic_prefix("bad/+/prefix"),
            Err(MqttError::InvalidTopic(_))
        ));
        assert!(matches!(
            validate_mqtt_string(&"a".repeat(MAX_MQTT_STRING_BYTES + 1)),
            Err(MqttError::StringTooLong { .. })
        ));
        assert!(matches!(
            validate_mqtt_string("bad\0str"),
            Err(MqttError::MalformedPacket(_))
        ));
    }

    #[test]
    fn wire_codec_decodes_server_packets_and_rejects_malformed() {
        for (byte, expected) in [
            (0, ConnackCode::Accepted),
            (1, ConnackCode::UnacceptableProtocolVersion),
            (2, ConnackCode::IdentifierRejected),
            (3, ConnackCode::ServerUnavailable),
            (4, ConnackCode::BadCredentials),
            (5, ConnackCode::NotAuthorized),
        ] {
            let (dec, consumed) = decode_server_packet(&[0x20, 0x02, 0x01, byte]).unwrap();
            assert_eq!(consumed, 4);
            assert_eq!(
                dec,
                ServerPacket::Connack {
                    session_present: true,
                    code: expected
                }
            );
            assert_ne!(expected.to_string(), "");
        }
        assert_eq!(
            decode_server_packet(&[0x40, 0x02, 0x00, 0x2A]).unwrap(),
            (ServerPacket::Puback { packet_id: 42 }, 4)
        );
        assert_eq!(
            decode_server_packet(&[0xD0, 0x00]).unwrap(),
            (ServerPacket::Pingresp, 2)
        );
        assert_eq!(encode_pingreq(), [0xC0, 0x00]);
        assert_eq!(encode_disconnect(), [0xE0, 0x00]);

        for malformed in [
            &[0x20_u8, 0x01, 0x00][..],
            &[0x20, 0x05, 0x00],
            &[0x20, 0x02, 0x02, 0x00],
            &[0x20, 0x02, 0x00, 0x06],
            &[0x40, 0x01, 0x00],
            &[0x40, 0x05, 0x00],
            &[0x40, 0x02, 0x00, 0x00],
            &[0xD0, 0x01, 0x00],
            &[0xD0, 0x05],
            &[0x30, 0x00],
            &[0x30, 0x05],
            &[0x21, 0x02, 0x00, 0x00],
            &[0x21, 0x02],
            &[0x41, 0x02],
            &[0xD1, 0x05],
            &[0x20, 0x80, 0x00],
        ] {
            assert!(
                matches!(
                    decode_server_packet(malformed),
                    Err(MqttError::MalformedPacket(_))
                ),
                "{malformed:02x?}"
            );
        }
        for truncated in [
            &[][..],
            &[0x20],
            &[0x20, 0x02],
            &[0x20, 0x02, 0x00],
            &[0x40, 0x02],
            &[0x40, 0x02, 0x00],
        ] {
            assert!(
                matches!(decode_server_packet(truncated), Err(MqttError::Truncated)),
                "{truncated:02x?}"
            );
        }
        assert!(matches!(
            decode_server_packet(&[0x20, 0x80, 0x80, 0x80, 0x80]),
            Err(MqttError::MalformedPacket(_))
        ));
        assert!(matches!(
            decode_server_packet(&[0x20, 0xFF, 0xFF, 0x7F]),
            Err(MqttError::PacketTooLarge { .. })
        ));
    }

    #[test]
    fn config_validation_rejects_invalid_and_redacts_secrets() {
        let cfg = sample_config();
        cfg.validate().unwrap();
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("user-secret"));
        assert!(!dbg.contains("pass-secret"));

        let bad_configs = [
            MqttConfig {
                username: Secret::new(String::new()),
                ..cfg.clone()
            },
            MqttConfig {
                username: Secret::new("u\0bad".into()),
                ..cfg.clone()
            },
            MqttConfig {
                password: Secret::new(String::new()),
                ..cfg.clone()
            },
            MqttConfig {
                password: Secret::new("p\0bad".into()),
                ..cfg.clone()
            },
            MqttConfig {
                client_id: "bad id!".into(),
                ..cfg.clone()
            },
            MqttConfig {
                client_id: "c".repeat(MAX_IDENTIFIER_BYTES + 1),
                ..cfg.clone()
            },
            MqttConfig {
                topic_prefix: "/leading".into(),
                ..cfg.clone()
            },
            MqttConfig {
                topic_prefix: "a//b".into(),
                ..cfg.clone()
            },
            MqttConfig {
                topic_prefix: "a".repeat(MAX_TOPIC_PREFIX_BYTES + 1),
                ..cfg.clone()
            },
            MqttConfig {
                discovery_prefix: "trailing/".into(),
                ..cfg.clone()
            },
            MqttConfig {
                device_id: String::new(),
                ..cfg.clone()
            },
            MqttConfig {
                run_id: "bad/run".into(),
                ..cfg.clone()
            },
            MqttConfig {
                device_name: "   ".into(),
                ..cfg.clone()
            },
            MqttConfig {
                device_name: "n".repeat(MAX_DEVICE_TEXT_BYTES + 1),
                ..cfg.clone()
            },
            MqttConfig {
                device_model: String::new(),
                ..cfg.clone()
            },
            MqttConfig {
                device_model: "m".repeat(MAX_DEVICE_TEXT_BYTES + 1),
                ..cfg.clone()
            },
            MqttConfig {
                keep_alive_secs: 0,
                ..cfg.clone()
            },
            MqttConfig {
                queue_capacity: 0,
                ..cfg.clone()
            },
            MqttConfig {
                io_timeout: Duration::ZERO,
                ..cfg.clone()
            },
            MqttConfig {
                backoff_initial: Duration::ZERO,
                ..cfg.clone()
            },
            MqttConfig {
                backoff_initial: Duration::from_secs(5),
                backoff_max: Duration::from_secs(1),
                ..cfg.clone()
            },
            MqttConfig {
                event_ttl: Duration::ZERO,
                ..cfg
            },
        ];
        for bad in bad_configs {
            assert!(MqttClient::new(bad).is_err());
        }
    }

    #[test]
    fn config_validation_enforces_upper_bounds() {
        let cfg = sample_config();
        let over_duration = MAX_CONFIGURED_DURATION + Duration::from_secs(1);

        let at_max = MqttConfig {
            queue_capacity: MAX_QUEUE_CAPACITY,
            io_timeout: MAX_CONFIGURED_DURATION,
            backoff_initial: MAX_CONFIGURED_DURATION,
            backoff_max: MAX_CONFIGURED_DURATION,
            event_ttl: MAX_CONFIGURED_DURATION,
            ..cfg.clone()
        };
        at_max.validate().unwrap();

        for bad in [
            MqttConfig {
                queue_capacity: MAX_QUEUE_CAPACITY + 1,
                ..cfg.clone()
            },
            MqttConfig {
                io_timeout: over_duration,
                ..cfg.clone()
            },
            MqttConfig {
                backoff_initial: over_duration,
                backoff_max: over_duration,
                ..cfg.clone()
            },
            MqttConfig {
                backoff_initial: Duration::from_secs(1),
                backoff_max: over_duration,
                ..cfg.clone()
            },
            MqttConfig {
                event_ttl: over_duration,
                ..cfg
            },
        ] {
            assert!(matches!(
                MqttClient::new(bad),
                Err(MqttError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn ha_discovery_and_event_json_builders_produce_valid_json() {
        let mut cfg = sample_config();
        cfg.device_name = "Cam \"1\" \\\n\r\t\u{08}\u{0C}\u{01}".into();
        for &class in ObjectClass::ALL {
            let expected_name = match class {
                ObjectClass::Person => "Person",
                ObjectClass::Vehicle => "Vehicle",
            };
            let json_str = build_ha_discovery_payload(&cfg, class);
            let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
            assert_eq!(parsed["platform"], "event");
            assert_eq!(parsed["name"], expected_name);
            assert_eq!(parsed["state_topic"], event_topic(&cfg.topic_prefix, class));
            assert_eq!(
                parsed["availability_topic"],
                availability_topic(&cfg.topic_prefix)
            );
            assert_eq!(
                parsed["event_types"],
                serde_json::json!(["start", "update", "end", "unavailable"])
            );
            assert_eq!(
                parsed["device"]["identifiers"],
                serde_json::json!(["cam_test_01"])
            );
            assert_eq!(parsed["device"]["name"], cfg.device_name);
            assert_eq!(parsed["device"]["model"], "USB camera bridge");
        }

        // Event JSON for Start (with multiple boxes) and End (with end_reason) + non-finite fallback.
        let mut start_ev = sample_event(ObjectClass::Person, EventKind::Start);
        start_ev
            .boxes
            .push(NormalizedBox::new(0.2, 0.3, 0.4, 0.5).unwrap());
        let start_json: serde_json::Value =
            serde_json::from_str(&build_event_payload("run_001", &start_ev)).unwrap();
        assert_eq!(start_json["event_type"], "start");
        assert_eq!(start_json["run_id"], "run_001");
        assert_eq!(start_json["session_gen"], 3);
        assert_eq!(start_json["class"], "person");
        assert_eq!(start_json["captured_utc_ms"], 1_700_000_005_000_i64);
        assert_eq!(start_json["captured_mono_ms"], 12_345);
        assert_eq!(start_json["started_utc_ms"], 1_700_000_000_000_i64);
        assert!(start_json.get("end_reason").is_none());
        assert_eq!(start_json["boxes"].as_array().unwrap().len(), 2);

        let end_ev = sample_event(
            ObjectClass::Vehicle,
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
        );
        let end_json: serde_json::Value =
            serde_json::from_str(&build_event_payload("run_001", &end_ev)).unwrap();
        assert_eq!(end_json["event_type"], "end");
        assert_eq!(end_json["end_reason"], "idle_timeout");
        assert_eq!(end_json["boxes"], serde_json::json!([]));

        let mut nf = String::new();
        push_json_f32(&mut nf, f32::NAN);
        assert_eq!(nf, "0.0000");
    }

    #[tokio::test]
    async fn client_happy_path_qos1_ping_and_graceful_shutdown() {
        let logs = LogCapture::new();
        let cfg = sample_config();
        let (sink, client) = MqttClient::new(cfg).unwrap();
        assert!(format!("{sink:?}").contains("MqttSink"));
        assert!(format!("{client:?}").contains("MqttClient"));
        assert_eq!(client.stats().events_published, 0);

        let (client_stream, mut broker) = tokio::io::duplex(4096);
        let shutdown = Arc::new(Notify::new());
        let shutdown_rx = Arc::clone(&shutdown);
        let dispatch = logs.dispatch();
        let task = tokio::spawn(
            async move {
                client
                    .run(
                        ScriptedConnector::new(vec![Ok(client_stream)]),
                        async move {
                            shutdown_rx.notified().await;
                        },
                    )
                    .await;
            }
            .with_subscriber(dispatch),
        );

        // 1. Broker receives CONNECT and replies CONNACK Accepted.
        let (hdr, _body) = read_client_packet(&mut broker).await;
        assert_eq!(hdr, 0x10);
        broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();

        // 2. Broker receives retained "online" availability + 2 retained discovery configs.
        let (hdr, body) = read_client_packet(&mut broker).await;
        let (topic, pid, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/availability");
        assert_eq!(pid, None);
        assert!(retain);
        assert_eq!(payload, AVAILABILITY_ONLINE);

        for expected_cls in ["person", "vehicle"] {
            let (hdr, body) = read_client_packet(&mut broker).await;
            let (topic, _, retain, _) = parse_publish(hdr, &body);
            assert_eq!(
                topic,
                format!("homeassistant/event/cam_test_01_{expected_cls}/config")
            );
            assert!(retain);
        }

        // 3. Publish a detection event: MUST have retain == false and QoS 1 packet_id == 1.
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        let (hdr, body) = read_client_packet(&mut broker).await;
        let (topic, pid, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/events/person");
        assert_eq!(pid, Some(1));
        assert!(!retain, "detection events must NEVER be retained");
        let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(parsed["event_type"], "start");
        broker.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap();

        // 4. Wait for keepalive PINGREQ (keep_alive_secs = 1) and reply PINGRESP.
        let (hdr, body) = read_client_packet(&mut broker).await;
        assert_eq!(hdr, 0xC0);
        assert_eq!(body, b"");
        broker.write_all(&[0xD0, 0x00]).await.unwrap();

        // 5. Graceful shutdown -> retained "offline" availability + DISCONNECT.
        shutdown.notify_one();
        let (hdr, body) = read_client_packet(&mut broker).await;
        let (topic, _, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/availability");
        assert!(retain);
        assert_eq!(payload, AVAILABILITY_OFFLINE);
        let (hdr, body) = read_client_packet(&mut broker).await;
        assert_eq!(hdr, 0xE0);
        assert_eq!(body, b"");

        task.await.unwrap();
        let captured = logs.text();
        assert!(captured.contains("mqtt_connected"));
        assert!(captured.contains("mqtt_disconnected"));
        assert!(!captured.contains("user-secret"));
        assert!(!captured.contains("pass-secret"));
        let stats = sink.stats();
        assert_eq!(stats.events_published, 1);
        assert_eq!(stats.events_dropped, 0);
        assert_eq!(stats.pings_sent, 1);
        assert_eq!(stats.connect_attempts, 1);
        assert_eq!(stats.reconnects, 0);
    }

    #[tokio::test]
    async fn client_handles_bad_credentials_drop_reconnect_qos0_and_queue_overflow() {
        let mut cfg = sample_config();
        cfg.qos = Qos::AtMostOnce;
        cfg.queue_capacity = 1;
        cfg.keep_alive_secs = 60;
        let (sink, client) = MqttClient::new(cfg).unwrap();

        // Fill bounded queue before client runs -> second event dropped without blocking.
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        assert!(!sink.try_publish(sample_event(ObjectClass::Vehicle, EventKind::Start)));
        assert_eq!(sink.stats().events_dropped, 1);

        // Attempt 1: connect refused.
        // Attempt 2: broker rejects with BadCredentials.
        // Attempt 3: broker accepts, drains online + discovery + the queued QoS 0 PUBLISH, then drops stream.
        // Attempt 4: broker accepts, then sink drops -> clean shutdown ("offline" + DISCONNECT).
        let (c2, mut b2) = tokio::io::duplex(4096);
        let (c3, mut b3) = tokio::io::duplex(4096);
        let (c4, mut b4) = tokio::io::duplex(4096);
        let connector = ScriptedConnector::new(vec![
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "down")),
            Ok(c2),
            Ok(c3),
            Ok(c4),
        ]);

        let broker_task = tokio::spawn(async move {
            // b2: reject credentials.
            let _ = read_client_packet(&mut b2).await;
            b2.write_all(&[0x20, 0x02, 0x00, 0x04]).await.unwrap();
            drop(b2);

            // b3: accept, drain online + 2 discovery + the queued QoS 0 PUBLISH, then drop to trigger reconnect.
            let _ = read_client_packet(&mut b3).await;
            b3.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            for _ in 0..3 {
                let _ = read_client_packet(&mut b3).await;
            }
            let (hdr, body) = read_client_packet(&mut b3).await;
            let (topic, _, retain, _) = parse_publish(hdr, &body);
            assert_eq!(topic, "tethercam/events/person");
            assert!(!retain);
            drop(b3);

            // b4: accept, drain online + 2 discovery, then expect offline + DISCONNECT when sink drops.
            let _ = read_client_packet(&mut b4).await;
            b4.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            for _ in 0..3 {
                let _ = read_client_packet(&mut b4).await;
            }
            let (hdr, body) = read_client_packet(&mut b4).await;
            let (topic, _, retain, payload) = parse_publish(hdr, &body);
            assert_eq!(topic, "tethercam/availability");
            assert!(retain);
            assert_eq!(payload, AVAILABILITY_OFFLINE);
            let (hdr, _) = read_client_packet(&mut b4).await;
            assert_eq!(hdr, 0xE0);
        });

        let logs = LogCapture::new();
        let sink_for_drop = sink.clone();
        let dispatch = logs.dispatch();
        let client_task = tokio::spawn(
            async move {
                client.run(connector, std::future::pending::<()>()).await;
            }
            .with_subscriber(dispatch),
        );

        // Wait until reconnect completes on attempt 4, then drop sinks to trigger clean exit.
        let deadline = time::Instant::now() + Duration::from_secs(10);
        while sink_for_drop.stats().reconnects < 2 && time::Instant::now() < deadline {
            time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sink_for_drop.stats().reconnects >= 2);
        assert!(sink_for_drop.stats().connect_failures >= 3);
        drop(sink);
        drop(sink_for_drop);

        broker_task.await.unwrap();
        client_task.await.unwrap();
        let captured = logs.text();
        assert!(captured.contains("mqtt_connect_failed"));
        assert!(captured.contains("mqtt_connect_rejected"));
        assert!(captured.contains("mqtt_broker_disconnected"));
        assert!(!captured.contains("user-secret"));
        assert!(!captured.contains("pass-secret"));
    }

    #[tokio::test]
    async fn client_protocol_error_branches_and_tcp_connector() {
        // Test unexpected packet on CONNACK, PUBACK mismatch, unexpected packet on PUBACK,
        // unexpected packet on PINGRESP, EOF on read, and timeout.
        let cfg = sample_config();

        // 1. Unexpected packet during handshake (PINGRESP instead of CONNACK).
        let (c1, mut b1) = tokio::io::duplex(1024);
        let (_s1, client1) = MqttClient::new(cfg.clone()).unwrap();
        let h1 = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut s = c1;
            client1.handshake_and_announce(&mut s, &mut buf).await
        });
        let _ = read_client_packet(&mut b1).await;
        b1.write_all(&[0xD0, 0x00]).await.unwrap();
        assert!(matches!(
            h1.await.unwrap(),
            Err(MqttError::UnexpectedPacket(_))
        ));

        // 2. PUBACK mismatch and unexpected packet on PUBACK.
        let (c2, mut b2) = tokio::io::duplex(1024);
        let (_s2, client2) = MqttClient::new(cfg.clone()).unwrap();
        let ev = OutboundMessage::Detection(sample_event(ObjectClass::Person, EventKind::Start));
        let h2 = tokio::spawn(async move {
            let mut s = c2;
            let mut buf = Vec::new();
            let mut pid = 1_u16;
            let e1 = client2.send_event(&mut s, &mut buf, &ev, &mut pid).await;
            let e2 = client2.send_event(&mut s, &mut buf, &ev, &mut pid).await;
            (e1, e2)
        });
        let _ = read_client_packet(&mut b2).await;
        b2.write_all(&[0x40, 0x02, 0x00, 0x09]).await.unwrap(); // wrong id
        let _ = read_client_packet(&mut b2).await;
        b2.write_all(&[0xD0, 0x00]).await.unwrap(); // PINGRESP instead of PUBACK
        let (e1, e2) = h2.await.unwrap();
        assert!(matches!(
            e1,
            Err(MqttError::PubackMismatch {
                expected: 1,
                actual: 9
            })
        ));
        assert!(matches!(e2, Err(MqttError::UnexpectedPacket(_))));

        // 3. Unexpected packet on PINGRESP + EOF + Timeout + malformed stream bytes.
        let (c3, mut b3) = tokio::io::duplex(1024);
        let (_s3, client3) = MqttClient::new(cfg.clone()).unwrap();
        let h3 = tokio::spawn(async move {
            let mut s = c3;
            let mut buf = Vec::new();
            let r1 = client3.send_ping(&mut s, &mut buf).await;
            let r2 = read_packet_timeout(&mut s, &mut buf, Duration::from_millis(50)).await;
            buf.clear();
            let r3 = read_packet_timeout(&mut s, &mut buf, Duration::from_millis(50)).await;
            (r1, r2, r3)
        });
        let _ = read_client_packet(&mut b3).await;
        b3.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap(); // PUBACK instead of PINGRESP
        b3.write_all(&[0x30, 0x00]).await.unwrap(); // malformed packet
        drop(b3);
        let (r1, r2, r3) = h3.await.unwrap();
        assert!(matches!(r1, Err(MqttError::UnexpectedPacket(_))));
        assert!(matches!(r2, Err(MqttError::MalformedPacket(_))));
        assert!(matches!(r3, Err(MqttError::Io(_))));

        // 4. Timeout on read + real loopback TcpConnector test (127.0.0.1 ephemeral port).
        let (mut c4, _b4) = tokio::io::duplex(1024);
        let mut buf4 = Vec::new();
        assert!(matches!(
            read_packet_timeout(&mut c4, &mut buf4, Duration::from_millis(20)).await,
            Err(MqttError::Timeout)
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = TcpConnector::new(addr);
        assert_eq!(tcp.addr(), addr);
        let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = tcp.connect().await.unwrap();
        let (_server_stream, _) = accept_task.await.unwrap();
        drop(stream);
    }

    #[tokio::test]
    async fn client_exits_on_sink_drop_while_disconnected_or_after_flushing() {
        let cfg = sample_config();

        // Dropping all sinks while disconnected with an empty queue exits immediately; with a
        // queued event (`is_closed() && !is_empty()`), the client still connects to flush it first.
        let (s_drop, client_drop) = MqttClient::new(cfg.clone()).unwrap();
        drop(s_drop);
        client_drop
            .run(ScriptedConnector::new(vec![]), std::future::pending::<()>())
            .await;

        let mut flush_cfg = cfg.clone();
        flush_cfg.qos = Qos::AtMostOnce;
        let (s_flush, client_flush) = MqttClient::new(flush_cfg).unwrap();
        assert!(s_flush.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        drop(s_flush);
        let (cf, mut bf) = tokio::io::duplex(2048);
        let tf = tokio::spawn(async move {
            client_flush
                .run(
                    ScriptedConnector::new(vec![Ok(cf)]),
                    std::future::pending::<()>(),
                )
                .await;
        });
        let _ = read_client_packet(&mut bf).await;
        bf.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut bf).await;
        }
        let (hdr, body) = read_client_packet(&mut bf).await;
        let (topic, _, retain, _) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/events/person");
        assert!(!retain);
        let _ = read_client_packet(&mut bf).await; // offline
        let (hdr, _) = read_client_packet(&mut bf).await; // DISCONNECT
        assert_eq!(hdr, 0xE0);
        tf.await.unwrap();
    }

    #[tokio::test]
    async fn client_shutdown_during_connect_backoff_and_session_errors() {
        let cfg = sample_config();

        // Shutdown immediately during connect.
        let (_s5, client5) = MqttClient::new(cfg.clone()).unwrap();
        let notify5 = Arc::new(Notify::new());
        let n5 = Arc::clone(&notify5);
        notify5.notify_one();
        client5
            .run(ScriptedConnector::new(vec![]), async move {
                n5.notified().await;
            })
            .await;

        // Shutdown while sleeping in reconnect backoff.
        let mut slow_backoff_cfg = cfg.clone();
        slow_backoff_cfg.backoff_initial = Duration::from_secs(5);
        slow_backoff_cfg.backoff_max = Duration::from_secs(5);
        let (s6, client6) = MqttClient::new(slow_backoff_cfg).unwrap();
        let notify6 = Arc::new(Notify::new());
        let n6 = Arc::clone(&notify6);
        let t6 = tokio::spawn(async move {
            client6
                .run(ScriptedConnector::new(vec![]), async move {
                    n6.notified().await;
                })
                .await;
        });
        while s6.stats().connect_failures < 1 {
            time::sleep(Duration::from_millis(5)).await;
        }
        notify6.notify_one();
        t6.await.unwrap();

        // Publish failure & ping failure in run_session -> reconnect backoff -> shutdown.
        let (c7, mut b7) = tokio::io::duplex(1024);
        let (c8, mut b8) = tokio::io::duplex(1024);
        let mut fast_ping_cfg = cfg;
        fast_ping_cfg.io_timeout = Duration::from_secs(2);
        fast_ping_cfg.backoff_initial = Duration::from_millis(10);
        fast_ping_cfg.backoff_max = Duration::from_millis(20);
        fast_ping_cfg.keep_alive_secs = 1;
        let logs = LogCapture::new();
        let (s7, client7) = MqttClient::new(fast_ping_cfg).unwrap();
        let notify7 = Arc::new(Notify::new());
        let n7 = Arc::clone(&notify7);
        let dispatch7 = logs.dispatch();
        let t7 = tokio::spawn(
            async move {
                client7
                    .run(ScriptedConnector::new(vec![Ok(c7), Ok(c8)]), async move {
                        n7.notified().await;
                    })
                    .await;
            }
            .with_subscriber(dispatch7),
        );
        // Session 1: accept, drain online+discovery, then send wrong PUBACK -> publish failed.
        let _ = read_client_packet(&mut b7).await;
        b7.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut b7).await;
        }
        assert!(s7.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        let _ = read_client_packet(&mut b7).await;
        b7.write_all(&[0x40, 0x02, 0x00, 0x99]).await.unwrap();

        // Session 2: accept, drain online+discovery, wait for PINGREQ, send wrong reply -> ping failed.
        let _ = read_client_packet(&mut b8).await;
        b8.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut b8).await;
        }
        let (hdr, _) = read_client_packet(&mut b8).await;
        assert_eq!(hdr, 0xC0);
        b8.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap();
        while s7.stats().connect_failures < 2 {
            time::sleep(Duration::from_millis(5)).await;
        }
        notify7.notify_one();
        t7.await.unwrap();
        assert_eq!(s7.stats().events_dropped, 1);
        let captured = logs.text();
        assert!(captured.contains("mqtt_publish_failed"));
        assert!(captured.contains("mqtt_ping_failed"));
    }

    #[tokio::test]
    async fn run_session_increments_events_dropped_on_publish_failure() {
        let cfg = sample_config();
        let (sink, mut client) = MqttClient::new(cfg).unwrap();
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        assert_eq!(sink.stats().events_dropped, 0);

        let (mut client_stream, mut broker) = tokio::io::duplex(1024);
        let broker_task = tokio::spawn(async move {
            let _ = read_client_packet(&mut broker).await;
            broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            for _ in 0..3 {
                let _ = read_client_packet(&mut broker).await;
            }
            let _ = read_client_packet(&mut broker).await;
            // Wrong PUBACK packet id forces `send_event` to fail after dequeuing.
            broker.write_all(&[0x40, 0x02, 0x00, 0x99]).await.unwrap();
        });

        let mut backoff = Duration::from_millis(10);
        let pending = std::pin::pin!(std::future::pending::<()>());
        let mut shutdown: ShutdownFuture<'_> = pending;
        let outcome = client
            .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
            .await;
        broker_task.await.unwrap();
        assert!(matches!(outcome, SessionOutcome::Disconnected));
        assert_eq!(sink.stats().events_published, 0);
        assert_eq!(sink.stats().events_dropped, 1);
    }

    #[tokio::test]
    async fn run_session_drops_oversized_event_without_disconnecting_or_burning_packet_id() {
        let mut cfg = sample_config();
        cfg.keep_alive_secs = 60;
        let logs = LogCapture::new();
        let (sink, mut client) = MqttClient::new(cfg).unwrap();
        let mut huge_ev = sample_event(ObjectClass::Person, EventKind::Start);
        huge_ev.boxes = vec![NormalizedBox::new(0.1, 0.2, 0.3, 0.4).unwrap(); 10_000];
        assert!(sink.try_publish(huge_ev));
        assert!(sink.try_publish(sample_event(ObjectClass::Vehicle, EventKind::Update)));

        let (mut client_stream, mut broker) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let sink_for_broker = sink.clone();
        let broker_task = tokio::spawn(async move {
            let _ = read_client_packet(&mut broker).await;
            broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            for _ in 0..3 {
                let _ = read_client_packet(&mut broker).await;
            }
            // Oversized event is dropped before any wire write; next event keeps packet_id = 1.
            let (hdr, body) = read_client_packet(&mut broker).await;
            let (topic, pid, retain, payload) = parse_publish(hdr, &body);
            assert_eq!(topic, "tethercam/events/vehicle");
            assert_eq!(pid, Some(1));
            assert!(!retain);
            let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(parsed["event_type"], "update");
            broker.write_all(&[0x40, 0x02, 0x00, 0x01]).await.unwrap();

            let deadline = time::Instant::now() + Duration::from_secs(5);
            while sink_for_broker.stats().events_published < 1 && time::Instant::now() < deadline {
                time::sleep(Duration::from_millis(5)).await;
            }
            let _ = stop_tx.send(());

            let (hdr, body) = read_client_packet(&mut broker).await;
            let (topic, _, retain, payload) = parse_publish(hdr, &body);
            assert_eq!(topic, "tethercam/availability");
            assert!(retain);
            assert_eq!(payload, AVAILABILITY_OFFLINE);
            let (hdr, body) = read_client_packet(&mut broker).await;
            assert_eq!(hdr, 0xE0);
            assert_eq!(body, b"");
        });

        let dispatch = logs.dispatch();
        let outcome = async {
            let mut backoff = Duration::from_millis(10);
            let shutdown = std::pin::pin!(async move {
                let _ = stop_rx.await;
            });
            let mut shutdown: ShutdownFuture<'_> = shutdown;
            client
                .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
                .await
        }
        .with_subscriber(dispatch)
        .await;
        broker_task.await.unwrap();

        assert!(matches!(outcome, SessionOutcome::Shutdown));
        assert_eq!(sink.stats().events_published, 1);
        assert_eq!(sink.stats().events_dropped, 1);
        let captured = logs.text();
        assert!(captured.contains("mqtt_publish_oversized"));
        assert!(!captured.contains("mqtt_publish_failed"));
    }

    #[tokio::test]
    async fn run_session_disconnects_on_oversized_broker_reply() {
        let mut cfg = sample_config();
        cfg.keep_alive_secs = 60;
        let logs = LogCapture::new();
        let (sink, mut client) = MqttClient::new(cfg).unwrap();
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));

        let (mut client_stream, mut broker) = tokio::io::duplex(4096);
        let broker_task = tokio::spawn(async move {
            let _ = read_client_packet(&mut broker).await;
            broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
            for _ in 0..3 {
                let _ = read_client_packet(&mut broker).await;
            }
            let (hdr, body) = read_client_packet(&mut broker).await;
            let (_, pid, _, _) = parse_publish(hdr, &body);
            assert_eq!(pid, Some(1));
            // PUBACK declaring remaining length 262_145 (> MAX_DECODE_REMAINING_LEN).
            broker.write_all(&[0x40, 0x81, 0x80, 0x10]).await.unwrap();
        });

        let dispatch = logs.dispatch();
        let outcome = async {
            let mut backoff = Duration::from_millis(10);
            let pending = std::pin::pin!(std::future::pending::<()>());
            let mut shutdown: ShutdownFuture<'_> = pending;
            client
                .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
                .await
        }
        .with_subscriber(dispatch)
        .await;
        broker_task.await.unwrap();

        assert!(matches!(outcome, SessionOutcome::Disconnected));
        assert_eq!(sink.stats().events_published, 0);
        assert_eq!(sink.stats().events_dropped, 1);
        let captured = logs.text();
        assert!(captured.contains("mqtt_publish_failed"));
        assert!(!captured.contains("mqtt_publish_oversized"));
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_disconnect_shares_single_io_timeout() {
        let mut cfg = sample_config();
        cfg.io_timeout = Duration::from_secs(5);
        let (_sink, client) = MqttClient::new(cfg).unwrap();
        let mut pending = FaultStream {
            read_data: Vec::new(),
            writes_before_err: 0,
            pending_writes: true,
        };
        let started = time::Instant::now();
        client.graceful_disconnect(&mut pending).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(5));
        assert!(elapsed < Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_stalled_handshake_promptly() {
        let mut cfg = sample_config();
        cfg.io_timeout = Duration::from_secs(30);
        let (_sink, mut client) = MqttClient::new(cfg).unwrap();
        let (mut client_stream, mut broker) = tokio::io::duplex(1024);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let started = time::Instant::now();
        let task = tokio::spawn(async move {
            let mut backoff = Duration::from_millis(10);
            let shutdown = std::pin::pin!(async move {
                let _ = stop_rx.await;
            });
            let mut shutdown: ShutdownFuture<'_> = shutdown;
            client
                .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
                .await
        });
        let (hdr, _) = read_client_packet(&mut broker).await;
        assert_eq!(hdr, 0x10);
        time::sleep(Duration::from_millis(10)).await;
        let _ = stop_tx.send(());
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, SessionOutcome::Shutdown));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_stalled_publish_promptly() {
        let mut cfg = sample_config();
        cfg.io_timeout = Duration::from_secs(30);
        cfg.keep_alive_secs = 60;
        let (sink, mut client) = MqttClient::new(cfg).unwrap();
        let (mut client_stream, mut broker) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut backoff = Duration::from_millis(10);
            let shutdown = std::pin::pin!(async move {
                let _ = stop_rx.await;
            });
            let mut shutdown: ShutdownFuture<'_> = shutdown;
            client
                .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
                .await
        });
        let _ = read_client_packet(&mut broker).await;
        broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker).await;
        }
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        let (hdr, _) = read_client_packet(&mut broker).await;
        assert_eq!(hdr & 0xF0, 0x30);
        let stalled_at = time::Instant::now();
        time::sleep(Duration::from_millis(10)).await;
        let _ = stop_tx.send(());
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, SessionOutcome::Shutdown));
        assert!(stalled_at.elapsed() < Duration::from_secs(1));
        assert_eq!(sink.stats().events_published, 0);
        assert_eq!(sink.stats().events_dropped, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_stalled_ping_promptly() {
        let mut cfg = sample_config();
        cfg.io_timeout = Duration::from_secs(30);
        cfg.keep_alive_secs = 5;
        let (sink, mut client) = MqttClient::new(cfg).unwrap();
        let (mut client_stream, mut broker) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut backoff = Duration::from_millis(10);
            let shutdown = std::pin::pin!(async move {
                let _ = stop_rx.await;
            });
            let mut shutdown: ShutdownFuture<'_> = shutdown;
            client
                .run_session(&mut client_stream, false, &mut backoff, &mut shutdown)
                .await
        });
        let _ = read_client_packet(&mut broker).await;
        broker.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker).await;
        }
        let (hdr, body) = read_client_packet(&mut broker).await;
        assert_eq!(hdr, 0xC0);
        assert_eq!(body, b"");
        let stalled_at = time::Instant::now();
        time::sleep(Duration::from_millis(10)).await;
        let _ = stop_tx.send(());
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, SessionOutcome::Shutdown));
        assert!(stalled_at.elapsed() < Duration::from_secs(1));
        assert_eq!(sink.stats().pings_sent, 1);
    }

    /// Deterministic fault-injecting `AsyncRead + AsyncWrite` stream for I/O error and write-timeout
    /// branch coverage.
    struct FaultStream {
        read_data: Vec<u8>,
        writes_before_err: usize,
        pending_writes: bool,
    }

    impl AsyncRead for FaultStream {
        fn poll_read(
            mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.read_data.is_empty() {
                let n = self.read_data.len().min(buf.remaining());
                buf.put_slice(&self.read_data[..n]);
                self.read_data.drain(..n);
                return Poll::Ready(Ok(()));
            }
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "read fault",
            )))
        }
    }

    impl AsyncWrite for FaultStream {
        fn poll_write(
            mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.pending_writes {
                return Poll::Pending;
            }
            if self.writes_before_err == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "write fault",
                )));
            }
            self.writes_before_err -= 1;
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn client_io_write_read_and_timeout_fault_branches() {
        let cfg = sample_config();
        let (_sink, client) = MqttClient::new(cfg).unwrap();
        let ev = sample_event(ObjectClass::Person, EventKind::Start);

        // Write timeout on a permanently pending stream.
        let mut pending = FaultStream {
            read_data: Vec::new(),
            writes_before_err: 0,
            pending_writes: true,
        };
        assert!(matches!(
            write_all_timeout(&mut pending, b"x", Duration::from_millis(15)).await,
            Err(MqttError::Timeout)
        ));

        // Write failures in CONNECT, post-CONNACK announce, send_event, and send_ping.
        let mut fail_write = FaultStream {
            read_data: Vec::new(),
            writes_before_err: 0,
            pending_writes: false,
        };
        let mut buf = Vec::new();
        let mut pid = 1_u16;

        // Oversized event payload is rejected cleanly before writing or advancing packet_id.
        let mut huge_ev = sample_event(ObjectClass::Person, EventKind::Start);
        huge_ev.boxes = vec![NormalizedBox::new(0.1, 0.2, 0.3, 0.4).unwrap(); 10_000];
        let huge_msg = OutboundMessage::Detection(huge_ev);
        let ev_msg = OutboundMessage::Detection(ev);
        assert!(matches!(
            client
                .send_event(&mut fail_write, &mut buf, &huge_msg, &mut pid)
                .await,
            Ok(SendEventOutcome::Oversized { .. })
        ));
        assert_eq!(pid, 1);
        assert!(matches!(
            client
                .handshake_and_announce(&mut fail_write, &mut buf)
                .await,
            Err(MqttError::Io(_))
        ));
        assert!(matches!(
            client
                .send_event(&mut fail_write, &mut buf, &ev_msg, &mut pid)
                .await,
            Err(MqttError::Io(_))
        ));
        assert!(matches!(
            client.send_ping(&mut fail_write, &mut buf).await,
            Err(MqttError::Io(_))
        ));

        // Handshake CONNECT succeeds, CONNACK accepted, then announce write fails.
        let mut fail_announce = FaultStream {
            read_data: vec![0x20, 0x02, 0x00, 0x00],
            writes_before_err: 1,
            pending_writes: false,
        };
        assert!(matches!(
            client
                .handshake_and_announce(&mut fail_announce, &mut buf)
                .await,
            Err(MqttError::Io(_))
        ));

        // Read I/O errors in handshake, send_event, and send_ping.
        let mut fail_read = FaultStream {
            read_data: Vec::new(),
            writes_before_err: 10,
            pending_writes: false,
        };
        assert!(matches!(
            client
                .handshake_and_announce(&mut fail_read, &mut buf)
                .await,
            Err(MqttError::Io(_))
        ));
        assert!(matches!(
            client
                .send_event(&mut fail_read, &mut buf, &ev_msg, &mut pid)
                .await,
            Err(MqttError::Io(_))
        ));
        assert!(matches!(
            client.send_ping(&mut fail_read, &mut buf).await,
            Err(MqttError::Io(_))
        ));
        fail_read.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn event_still_publishes_non_retained_json_to_events_still_topic() {
        let still = MqttEventStill::new(
            "run-1-person-1".into(),
            ObjectClass::Person,
            0.9375,
            1_750_000_000_555,
            6000,
            4000,
            4_123_456,
            "/tethercam/event-snapshot".into(),
        );
        assert_eq!(event_still_topic("tethercam"), "tethercam/events/still");
        let parsed: serde_json::Value =
            serde_json::from_str(&build_event_still_payload(&still)).unwrap();
        assert_eq!(parsed["event_id"], "run-1-person-1");
        assert_eq!(parsed["class"], "person");
        assert_eq!(parsed["confidence"], 0.9375);
        assert_eq!(parsed["captured_utc_ms"], 1_750_000_000_555_i64);
        assert_eq!(parsed["width"], 6000);
        assert_eq!(parsed["height"], 4000);
        assert_eq!(parsed["bytes"], 4_123_456);
        assert_eq!(parsed["snapshot_path"], "/tethercam/event-snapshot");

        let mut cfg = sample_config();
        cfg.qos = Qos::AtMostOnce;
        cfg.queue_capacity = 1;
        let (sink, client) = MqttClient::new(cfg).unwrap();
        assert!(sink.try_publish_still(still.clone()));
        assert!(!sink.try_publish_still(still.clone()));
        assert_eq!(sink.stats().events_dropped, 1);

        let (client_stream, mut broker_stream) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let connector = ScriptedConnector::new(vec![Ok(client_stream)]);
        let handle = tokio::spawn(client.run(connector, async move {
            let _ = stop_rx.await;
        }));
        let _connect = read_client_packet(&mut broker_stream).await;
        broker_stream
            .write_all(&[0x20, 0x02, 0x00, 0x00])
            .await
            .unwrap();
        // Drain availability + 2 discovery announcements, then read the event-still publish.
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker_stream).await;
        }
        let (header, body) = read_client_packet(&mut broker_stream).await;
        assert_eq!(header & 0xF0, 0x30);
        assert_eq!(header & 0x01, 0, "event still publish must not be retained");
        let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
        let topic = std::str::from_utf8(&body[2..2 + topic_len]).unwrap();
        let payload = std::str::from_utf8(&body[2 + topic_len..]).unwrap();
        assert_eq!(topic, "tethercam/events/still");
        let wire: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(wire["event_id"], "run-1-person-1");
        assert_eq!(wire["snapshot_path"], "/tethercam/event-snapshot");

        let _ = stop_tx.send(());
        drop(sink);
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stale_queued_events_and_stills_expire_across_broker_outage() {
        let mut cfg = sample_config();
        assert_eq!(cfg.event_ttl, DEFAULT_EVENT_TTL);
        cfg.qos = Qos::AtMostOnce;
        cfg.queue_capacity = 2;
        cfg.keep_alive_secs = 60;
        cfg.event_ttl = Duration::from_secs(10);
        let (sink, client) = MqttClient::new(cfg).unwrap();

        let stale_still = MqttEventStill {
            event_id: "run-1-stale-still".into(),
            class: ObjectClass::Person,
            confidence: 0.91,
            captured_utc_ms: 1_750_000_000_111,
            width: 1920,
            height: 1080,
            bytes: 123_456,
            snapshot_path: "/tethercam/event-snapshot".into(),
        };
        // Fill the entire capacity-2 queue while disconnected; an immediate 3rd item is dropped.
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        assert!(sink.try_publish_still(stale_still));
        assert!(!sink.try_publish(sample_event(ObjectClass::Person, EventKind::Update)));
        assert_eq!(sink.stats().events_dropped, 1);

        // Advance past `event_ttl` while disconnected: enqueuing a fresh event evicts both
        // expired entries first so the fresh event is NOT starved by a full stale queue.
        time::advance(Duration::from_secs(11)).await;
        assert!(sink.try_publish(sample_event(ObjectClass::Vehicle, EventKind::Start)));
        assert_eq!(sink.stats().events_dropped, 3);

        let (client_stream, mut broker_stream) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let connector = ScriptedConnector::new(vec![Ok(client_stream)]);
        let handle = tokio::spawn(client.run(connector, async move {
            let _ = stop_rx.await;
        }));

        let _connect = read_client_packet(&mut broker_stream).await;
        broker_stream
            .write_all(&[0x20, 0x02, 0x00, 0x00])
            .await
            .unwrap();
        // Drain retained "online" availability + 2 discovery announcements.
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker_stream).await;
        }

        // Next PUBLISH must be the fresh Vehicle event; zero stale frames were sent before it.
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, pid, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/events/vehicle");
        assert_eq!(pid, None);
        assert!(!retain);
        let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(parsed["class"], "vehicle");
        assert_eq!(parsed["event_type"], "start");

        // Graceful shutdown follows directly with retained "offline" + DISCONNECT (no trailing
        // stale PUBLISH frames).
        let _ = stop_tx.send(());
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, _, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/availability");
        assert!(retain);
        assert_eq!(payload, AVAILABILITY_OFFLINE);
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        assert_eq!(hdr, 0xE0);
        assert_eq!(body, b"");

        handle.await.unwrap();
        // Publishing after client shutdown fails closed without blocking and increments dropped.
        assert!(!sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        let stats = sink.stats();
        assert_eq!(stats.events_dropped, 4);
        assert_eq!(stats.events_published, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_queue_exits_on_sink_drop_and_drops_on_session_dequeue() {
        let mut cfg = sample_config();
        cfg.qos = Qos::AtMostOnce;
        cfg.keep_alive_secs = 60;
        cfg.event_ttl = Duration::from_secs(10);

        let stale_still = MqttEventStill {
            event_id: "run-1-expired-still".into(),
            class: ObjectClass::Person,
            confidence: 0.91,
            captured_utc_ms: 1_750_000_000_222,
            width: 1920,
            height: 1080,
            bytes: 123_456,
            snapshot_path: "/tethercam/event-snapshot".into(),
        };

        // 1. Dropping all sinks while disconnected with only expired entries lets `run_inner`
        // exit cleanly without spinning reconnects or waiting for external shutdown.
        let (sink_drop, mut client_drop) = MqttClient::new(cfg.clone()).unwrap();
        assert!(sink_drop.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        assert!(sink_drop.try_publish_still(stale_still.clone()));
        drop(sink_drop);
        time::advance(Duration::from_secs(11)).await;
        let pending = std::pin::pin!(std::future::pending::<()>());
        let connector_empty = ScriptedConnector::new(vec![]);
        client_drop.run_inner(&connector_empty, pending).await;
        assert_eq!(client_drop.stats().connect_attempts, 0);
        assert_eq!(client_drop.stats().events_dropped, 2);
        assert_eq!(client_drop.stats().events_published, 0);

        // 2. Expired entries still sitting in the queue when a session connects are pruned on
        // dequeue inside `run_session` with zero stale PUBLISH frames sent.
        let (sink, client) = MqttClient::new(cfg).unwrap();
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));
        assert!(sink.try_publish_still(stale_still));
        time::advance(Duration::from_secs(11)).await;

        let (client_stream, mut broker_stream) = tokio::io::duplex(4096);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(client.run(
            ScriptedConnector::new(vec![Ok(client_stream)]),
            async move {
                let _ = stop_rx.await;
            },
        ));
        let _connect = read_client_packet(&mut broker_stream).await;
        broker_stream
            .write_all(&[0x20, 0x02, 0x00, 0x00])
            .await
            .unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker_stream).await;
        }
        // Let `run_session` enter `OutboundQueue::recv` and prune both expired messages before
        // enqueuing a fresh event.
        tokio::task::yield_now().await;
        assert_eq!(sink.stats().events_dropped, 2);

        assert!(sink.try_publish(sample_event(ObjectClass::Vehicle, EventKind::Start)));
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, pid, retain, _) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/events/vehicle");
        assert_eq!(pid, None);
        assert!(!retain);

        let _ = stop_tx.send(());
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, _, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/availability");
        assert!(retain);
        assert_eq!(payload, AVAILABILITY_OFFLINE);
        let (hdr, _) = read_client_packet(&mut broker_stream).await;
        assert_eq!(hdr, 0xE0);

        handle.await.unwrap();
        assert_eq!(sink.stats().events_dropped, 2);
        assert_eq!(sink.stats().events_published, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sink_drop_exits_immediately_during_reconnect_backoff() {
        let mut cfg = sample_config();
        cfg.backoff_initial = Duration::from_secs(30);
        cfg.backoff_max = Duration::from_secs(60);
        cfg.io_timeout = Duration::from_secs(30);
        let (sink, mut client) = MqttClient::new(cfg.clone()).unwrap();
        let connector = ScriptedConnector::new(vec![Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "refused",
        ))]);
        let started = time::Instant::now();
        let handle = tokio::spawn(async move {
            let pending = std::pin::pin!(std::future::pending::<()>());
            client.run_inner(&connector, pending).await;
            client.stats()
        });
        time::sleep(Duration::from_millis(1)).await;
        assert_eq!(sink.stats().connect_attempts, 1);
        assert_eq!(sink.stats().connect_failures, 1);

        drop(sink);
        let stats = handle.await.unwrap();
        assert!(started.elapsed() < cfg.backoff_initial);
        assert_eq!(stats.connect_attempts, 1);
        assert_eq!(stats.connect_failures, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sink_drop_exits_immediately_during_pending_connect() {
        let mut cfg = sample_config();
        cfg.io_timeout = Duration::from_secs(30);
        let (sink, mut client) = MqttClient::new(cfg.clone()).unwrap();
        let started_notify = Arc::new(Notify::new());
        let connector = ScriptedConnector::pending(Arc::clone(&started_notify));
        let started = time::Instant::now();
        let handle = tokio::spawn(async move {
            let pending = std::pin::pin!(std::future::pending::<()>());
            client.run_inner(&connector, pending).await;
            client.stats()
        });
        started_notify.notified().await;
        assert_eq!(sink.stats().connect_attempts, 1);
        assert_eq!(sink.stats().connect_failures, 0);

        drop(sink);
        let stats = handle.await.unwrap();
        assert!(started.elapsed() < cfg.io_timeout);
        assert_eq!(stats.connect_attempts, 1);
        assert_eq!(stats.connect_failures, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_queue_with_unexpired_event_waits_out_backoff_and_delivers() {
        let mut cfg = sample_config();
        cfg.qos = Qos::AtMostOnce;
        cfg.keep_alive_secs = 60;
        cfg.backoff_initial = Duration::from_secs(5);
        cfg.backoff_max = Duration::from_secs(10);
        cfg.event_ttl = Duration::from_secs(30);
        let (sink, mut client) = MqttClient::new(cfg.clone()).unwrap();
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));

        let (client_stream, mut broker_stream) = tokio::io::duplex(4096);
        let connector = ScriptedConnector::new(vec![
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused")),
            Ok(client_stream),
        ]);
        let started = time::Instant::now();
        let handle = tokio::spawn(async move {
            let pending = std::pin::pin!(std::future::pending::<()>());
            client.run_inner(&connector, pending).await;
            client.stats()
        });
        time::sleep(Duration::from_millis(1)).await;
        assert_eq!(sink.stats().connect_failures, 1);

        drop(sink);
        let _connect = read_client_packet(&mut broker_stream).await;
        assert!(started.elapsed() >= cfg.backoff_initial);
        broker_stream
            .write_all(&[0x20, 0x02, 0x00, 0x00])
            .await
            .unwrap();
        for _ in 0..3 {
            let _ = read_client_packet(&mut broker_stream).await;
        }
        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, pid, retain, _) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/events/person");
        assert_eq!(pid, None);
        assert!(!retain);

        let (hdr, body) = read_client_packet(&mut broker_stream).await;
        let (topic, _, retain, payload) = parse_publish(hdr, &body);
        assert_eq!(topic, "tethercam/availability");
        assert!(retain);
        assert_eq!(payload, AVAILABILITY_OFFLINE);
        let (hdr, _) = read_client_packet(&mut broker_stream).await;
        assert_eq!(hdr, 0xE0);

        let stats = handle.await.unwrap();
        assert_eq!(stats.connect_attempts, 2);
        assert_eq!(stats.connect_failures, 1);
        assert_eq!(stats.reconnects, 1);
        assert_eq!(stats.events_published, 1);
        assert_eq!(stats.events_dropped, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn sink_drop_exits_when_last_queued_event_expires_during_backoff() {
        let mut cfg = sample_config();
        cfg.event_ttl = Duration::from_secs(5);
        cfg.backoff_initial = Duration::from_secs(60);
        cfg.backoff_max = Duration::from_secs(60);
        let (sink, mut client) = MqttClient::new(cfg.clone()).unwrap();
        assert!(sink.try_publish(sample_event(ObjectClass::Person, EventKind::Start)));

        let connector = ScriptedConnector::new(vec![Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "refused",
        ))]);
        let started = time::Instant::now();
        let handle = tokio::spawn(async move {
            let pending = std::pin::pin!(std::future::pending::<()>());
            client.run_inner(&connector, pending).await;
            client.stats()
        });
        time::sleep(Duration::from_millis(1)).await;
        assert_eq!(sink.stats().connect_failures, 1);

        drop(sink);
        let stats = handle.await.unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed >= cfg.event_ttl, "{elapsed:?}");
        assert!(elapsed < cfg.backoff_initial, "{elapsed:?}");
        assert_eq!(stats.connect_attempts, 1);
        assert_eq!(stats.connect_failures, 1);
        assert_eq!(stats.events_dropped, 1);
        assert_eq!(stats.events_published, 0);
    }

    proptest! {
        #[test]
        fn mqtt_decoder_never_panics_on_arbitrary_bytes(data in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = decode_remaining_len(&data);
            let _ = decode_server_packet(&data);
        }
    }
}
