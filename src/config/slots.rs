//! Per-camera logical slot configuration and startup conflict validation.
//!
//! This module defines the configuration-boundary representation for running one or multiple
//! logical cameras in one process (`ValidatedProcessConfig`, `CameraSlot`, `SlotId`,
//! `ListenerPair`) and validates legacy single-camera vs `[[cameras]]` multi-camera inputs
//! (identifiers, listener overlaps, physical claim disjointness, and MQTT targets) before any
//! camera or listener is opened.
//!
//! References:
//! - `docs/architecture.md`, configuration and security model
//! - <https://toml.io/>

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use super::{
    CameraBackend, CameraConfig, Config, Credentials, DetectConfig, Error, EventsConfig,
    MqttConfig, Secret, Streams, check_field, parse_toml_with_redaction, read_protected_config,
    validate_camera_bundle, validate_log_level,
};

/// Default logical slot identifier assigned when resolving a legacy single-camera [`Config`].
pub(crate) const LEGACY_DEFAULT_SLOT_ID: &str = "default";

/// Maximum length in bytes of a logical camera slot identifier.
const MAX_SLOT_ID_BYTES: usize = 64;

/// Maximum number of logical camera slots permitted in a single process.
pub(crate) const MAX_CAMERA_SLOTS: usize = 64;

/// Validation error before constructing a [`Config`] or [`ValidatedProcessConfig`].
#[derive(Debug)]
pub(super) struct ValidationFailure {
    pub(super) key: &'static str,
    pub(super) value: String,
}

impl From<ValidationFailure> for Error {
    fn from(failure: ValidationFailure) -> Self {
        Self::Validation {
            key: failure.key,
            value: failure.value,
        }
    }
}

/// Borrowed view of the per-camera configuration fields shared by [`Config`] and `SlotInput`.
pub(super) struct CameraBundleRef<'a> {
    pub(super) interface: Option<&'a str>,
    pub(super) camera_backend: CameraBackend,
    pub(super) camera_serial: Option<&'a Secret>,
    pub(super) camera_id: Option<&'a Secret>,
    pub(super) camera: &'a CameraConfig,
    pub(super) device_name: &'a str,
    pub(super) endpoint_uuid: uuid::Uuid,
    pub(super) streams: &'a Streams,
    pub(super) credentials: &'a Credentials,
    pub(super) detect: &'a DetectConfig,
    pub(super) mqtt: &'a MqttConfig,
}

impl<'a> CameraBundleRef<'a> {
    fn from_config(cfg: &'a Config) -> Self {
        Self {
            interface: cfg.interface.as_deref(),
            camera_backend: cfg.camera_backend,
            camera_serial: cfg.camera_serial.as_ref(),
            camera_id: cfg.camera_id.as_ref(),
            camera: &cfg.camera,
            device_name: &cfg.device_name,
            endpoint_uuid: cfg.endpoint_uuid,
            streams: &cfg.streams,
            credentials: &cfg.credentials,
            detect: &cfg.detect,
            mqtt: &cfg.mqtt,
        }
    }

    fn from_slot(slot: &'a SlotInput) -> Self {
        Self {
            interface: slot.interface.as_deref(),
            camera_backend: slot.camera_backend,
            camera_serial: None,
            camera_id: slot.camera_id.as_ref(),
            camera: &slot.camera,
            device_name: &slot.device_name,
            endpoint_uuid: slot.endpoint_uuid,
            streams: &slot.streams,
            credentials: &slot.credentials,
            detect: &slot.detect,
            mqtt: &slot.mqtt,
        }
    }
}

/// Stable operator-assigned routing identity for one logical camera slot (`1..=64` ASCII bytes,
/// starting with an ASCII alphanumeric character and containing only ASCII alphanumerics, `-`,
/// and `_`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct SlotId(String);

impl SlotId {
    /// Validate and construct a logical slot identifier.
    pub(super) fn parse(raw: &str) -> Result<Self, ValidationFailure> {
        let bytes = raw.as_bytes();
        let valid = !bytes.is_empty()
            && bytes.len() <= MAX_SLOT_ID_BYTES
            && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        check_field(
            valid,
            "cameras.id",
            &"must be 1..=64 ASCII alphanumeric, `-`, or `_` characters starting with an ASCII alphanumeric",
        )?;
        Ok(Self(raw.to_owned()))
    }

    /// Stable routing identity for a legacy single-camera configuration.
    pub(crate) fn legacy_default() -> Self {
        Self(LEGACY_DEFAULT_SLOT_ID.to_owned())
    }

    /// Return the validated routing identifier string.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A single TCP/UDP listener bind target (`address` + `port`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ListenerEndpoint {
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
}

impl ListenerEndpoint {
    /// Construct a listener endpoint from an IP address and port.
    pub(crate) const fn new(address: IpAddr, port: u16) -> Self {
        Self { address, port }
    }

    /// Whether binding both endpoints would conflict (same port with identical canonical IP,
    /// same-family wildcard, or a dual-stack IPv6 wildcard `::` overlapping any IPv4 address).
    /// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) canonicalize to IPv4.
    pub(crate) fn overlaps(self, other: Self) -> bool {
        if self.port != other.port {
            return false;
        }
        match (self.address.to_canonical(), other.address.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            (IpAddr::V6(a), IpAddr::V6(b)) => a == b || a.is_unspecified() || b.is_unspecified(),
            // On dual-stack hosts (`IPV6_V6ONLY = 0` by default), `[::]` also binds IPv4.
            (IpAddr::V6(v6), IpAddr::V4(_)) | (IpAddr::V4(_), IpAddr::V6(v6)) => {
                v6.is_unspecified()
            }
        }
    }
}

impl fmt::Display for ListenerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        SocketAddr::new(self.address, self.port).fmt(f)
    }
}

/// Separate RTSP and ONVIF listener pair owned by one camera slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListenerPair {
    pub(crate) rtsp: ListenerEndpoint,
    pub(crate) onvif: ListenerEndpoint,
}

impl ListenerPair {
    /// Construct a listener pair from RTSP and ONVIF endpoints.
    pub(crate) const fn new(rtsp: ListenerEndpoint, onvif: ListenerEndpoint) -> Self {
        Self { rtsp, onvif }
    }

    /// Validate a single-camera listener pair, preserving the legacy `Config::validate` error keys.
    fn validate_single_camera(self) -> Result<(), ValidationFailure> {
        check_field(self.rtsp.port != 0, "rtsp_port", &self.rtsp.port)?;
        check_field(self.onvif.port != 0, "onvif_port", &self.onvif.port)?;
        check_field(
            !self.rtsp.overlaps(self.onvif),
            "rtsp_address, rtsp_port, onvif_address, onvif_port",
            &format!("{} and {}", self.rtsp, self.onvif),
        )
    }

    /// Validate a multi-camera slot's listener pair with slot context.
    fn validate_slot(self, slot_id: &SlotId) -> Result<(), ValidationFailure> {
        check_field(
            self.rtsp.port != 0,
            "cameras.rtsp_port",
            &format!("slot '{slot_id}': {}", self.rtsp.port),
        )?;
        check_field(
            self.onvif.port != 0,
            "cameras.onvif_port",
            &format!("slot '{slot_id}': {}", self.onvif.port),
        )?;
        check_field(
            !self.rtsp.overlaps(self.onvif),
            "cameras.listeners",
            &format!(
                "slot '{slot_id}' rtsp ({}) conflicts with onvif ({})",
                self.rtsp, self.onvif
            ),
        )
    }
}

/// Redacting `Debug` wrapper for [`MqttConfig`] inside slot diagnostics.
struct RedactedMqtt<'a>(&'a MqttConfig);

impl fmt::Debug for RedactedMqtt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttConfig")
            .field("enabled", &self.0.enabled)
            .field("broker_host", &self.0.broker_host)
            .field("broker_port", &self.0.broker_port)
            .field("tls", &self.0.tls)
            .field("username", &"[REDACTED]")
            .field("password", &self.0.password)
            .field("topic_prefix", &self.0.topic_prefix)
            .finish()
    }
}

/// Validated per-camera logical slot resolved from legacy or multi-camera configuration.
#[derive(Clone)]
pub(crate) struct CameraSlot {
    id: SlotId,
    endpoint_uuid: uuid::Uuid,
    listeners: ListenerPair,
    interface: Option<String>,
    camera_backend: CameraBackend,
    camera_serial: Option<Secret>,
    camera_id: Option<Secret>,
    camera: CameraConfig,
    device_name: String,
    streams: Streams,
    credentials: Credentials,
    detect: DetectConfig,
    mqtt: MqttConfig,
    events: EventsConfig,
}

impl CameraSlot {
    fn from_config(cfg: &Config) -> Self {
        Self {
            id: SlotId::legacy_default(),
            endpoint_uuid: cfg.endpoint_uuid,
            listeners: ListenerPair::new(
                ListenerEndpoint::new(cfg.rtsp_address, cfg.rtsp_port),
                ListenerEndpoint::new(cfg.onvif_address, cfg.onvif_port),
            ),
            interface: cfg.interface.clone(),
            camera_backend: cfg.camera_backend,
            camera_serial: cfg.camera_serial.clone(),
            camera_id: cfg.camera_id.clone(),
            camera: cfg.camera.clone(),
            device_name: cfg.device_name.clone(),
            streams: cfg.streams.clone(),
            credentials: cfg.credentials.clone(),
            detect: cfg.detect.clone(),
            mqtt: cfg.mqtt.clone(),
            events: cfg.events,
        }
    }

    fn from_slot_input(id: SlotId, slot: &SlotInput) -> Self {
        Self {
            id,
            endpoint_uuid: slot.endpoint_uuid,
            listeners: ListenerPair::new(
                ListenerEndpoint::new(slot.rtsp_address, slot.rtsp_port),
                ListenerEndpoint::new(slot.onvif_address, slot.onvif_port),
            ),
            interface: slot.interface.clone(),
            camera_backend: slot.camera_backend,
            camera_serial: None,
            camera_id: slot.camera_id.clone(),
            camera: slot.camera.clone(),
            device_name: slot.device_name.clone(),
            streams: slot.streams.clone(),
            credentials: slot.credentials.clone(),
            detect: slot.detect.clone(),
            mqtt: slot.mqtt.clone(),
            events: slot.events,
        }
    }

    /// Stable logical routing identity for this slot.
    pub(crate) fn id(&self) -> &SlotId {
        &self.id
    }

    /// Persisted ONVIF endpoint UUID for this slot.
    #[cfg(test)]
    pub(crate) const fn endpoint_uuid(&self) -> uuid::Uuid {
        self.endpoint_uuid
    }

    /// Distinct RTSP and ONVIF listener pair assigned to this slot.
    #[cfg(test)]
    pub(crate) const fn listeners(&self) -> ListenerPair {
        self.listeners
    }

    /// Optional network interface name pinned for this slot.
    #[cfg(test)]
    pub(crate) fn interface(&self) -> Option<&str> {
        self.interface.as_deref()
    }

    /// Camera backend selected for this slot.
    pub(crate) const fn camera_backend(&self) -> CameraBackend {
        self.camera_backend
    }

    /// Effective USB/V4L2 serial selector for this slot.
    pub(crate) fn effective_camera_serial(&self) -> Option<&Secret> {
        self.camera.serial.as_ref().or(self.camera_serial.as_ref())
    }

    /// Optional exact `ImageCaptureCore` device identifier for this slot.
    #[cfg(test)]
    pub(crate) fn camera_id(&self) -> Option<&Secret> {
        self.camera_id.as_ref()
    }

    /// Camera selection and backend-specific settings for this slot.
    pub(crate) fn camera(&self) -> &CameraConfig {
        &self.camera
    }

    /// Advertised device name for this slot.
    #[cfg(test)]
    pub(crate) fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Stream settings for this slot.
    #[cfg(test)]
    pub(crate) fn streams(&self) -> &Streams {
        &self.streams
    }

    /// Protocol credentials for this slot.
    #[cfg(test)]
    pub(crate) fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Object detection settings for this slot.
    #[cfg(test)]
    pub(crate) fn detect(&self) -> &DetectConfig {
        &self.detect
    }

    /// MQTT event sink settings for this slot.
    pub(crate) fn mqtt(&self) -> &MqttConfig {
        &self.mqtt
    }

    /// ONVIF Events settings for this slot.
    #[cfg(test)]
    pub(crate) const fn events(&self) -> EventsConfig {
        self.events
    }

    /// Convert this validated slot into a runtime [`Config`] for single-camera execution.
    pub(crate) fn to_runtime_config(&self, log_level: &str) -> Config {
        Config {
            rtsp_address: self.listeners.rtsp.address,
            rtsp_port: self.listeners.rtsp.port,
            onvif_address: self.listeners.onvif.address,
            onvif_port: self.listeners.onvif.port,
            interface: self.interface.clone(),
            camera_backend: self.camera_backend,
            camera_serial: self.camera_serial.clone(),
            camera_id: self.camera_id.clone(),
            camera: self.camera.clone(),
            device_name: self.device_name.clone(),
            log_level: log_level.to_owned(),
            endpoint_uuid: self.endpoint_uuid,
            streams: self.streams.clone(),
            credentials: self.credentials.clone(),
            detect: self.detect.clone(),
            mqtt: self.mqtt.clone(),
            events: self.events,
        }
    }
}

impl fmt::Debug for CameraSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraSlot")
            .field("id", &self.id)
            .field("endpoint_uuid", &self.endpoint_uuid)
            .field("listeners", &self.listeners)
            .field("interface", &self.interface)
            .field("camera_backend", &self.camera_backend)
            .field("camera_serial", &"[REDACTED]")
            .field("camera_id", &"[REDACTED]")
            .field("camera", &"[REDACTED]")
            .field("device_name", &self.device_name)
            .field("streams", &self.streams)
            .field("credentials", &self.credentials)
            .field("detect", &self.detect)
            .field("mqtt", &RedactedMqtt(&self.mqtt))
            .field("events", &self.events)
            .finish()
    }
}

/// Validated process configuration containing one or more conflict-free camera slots.
#[derive(Clone, Debug)]
pub(crate) struct ValidatedProcessConfig {
    log_level: String,
    slots: Vec<CameraSlot>,
}

impl ValidatedProcessConfig {
    /// Load and validate a protected single-camera or multi-camera `[[cameras]]` configuration
    /// file using the same permission checks and redacted TOML parser as [`Config::load`].
    ///
    /// # Errors
    /// Returns an error for I/O, unsafe permissions, parse errors, or invalid values.
    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let contents = read_protected_config(path)?;
        ProcessConfigInput::parse_toml(&contents)
    }

    /// Validated process-wide logging level.
    pub(crate) fn log_level(&self) -> &str {
        &self.log_level
    }

    /// Non-empty list of validated logical camera slots.
    pub(crate) fn slots(&self) -> &[CameraSlot] {
        &self.slots
    }

    /// Look up a logical camera slot by its stable routing identity.
    #[cfg(test)]
    pub(crate) fn slot(&self, id: &str) -> Option<&CameraSlot> {
        self.slots.iter().find(|slot| slot.id.as_str() == id)
    }

    /// Whether this configuration defines multiple camera slots.
    pub(crate) fn is_multi_camera(&self) -> bool {
        self.slots.len() > 1
    }

    /// Return the sole [`CameraSlot`] when `!self.is_multi_camera()`, or `None` when multiple
    /// slots are configured.
    pub(crate) fn single_slot(&self) -> Option<&CameraSlot> {
        if self.is_multi_camera() {
            None
        } else {
            self.slots.first()
        }
    }
}

const fn default_unspecified_ip() -> IpAddr {
    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

fn default_log_level() -> String {
    "info".into()
}

/// Unvalidated configuration input for one logical camera slot (`[[cameras]]` shape).
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SlotInput {
    pub(crate) id: String,
    #[serde(default = "default_unspecified_ip")]
    pub(crate) rtsp_address: IpAddr,
    pub(crate) rtsp_port: u16,
    #[serde(default = "default_unspecified_ip")]
    pub(crate) onvif_address: IpAddr,
    pub(crate) onvif_port: u16,
    #[serde(default)]
    pub(crate) interface: Option<String>,
    #[serde(default)]
    pub(crate) camera_backend: CameraBackend,
    #[serde(default)]
    pub(crate) camera_id: Option<Secret>,
    #[serde(default)]
    pub(crate) camera: CameraConfig,
    pub(crate) device_name: String,
    pub(crate) endpoint_uuid: uuid::Uuid,
    #[serde(default)]
    pub(crate) streams: Streams,
    pub(crate) credentials: Credentials,
    #[serde(default)]
    pub(crate) detect: DetectConfig,
    #[serde(default)]
    pub(crate) mqtt: MqttConfig,
    #[serde(default)]
    pub(crate) events: EventsConfig,
}

impl fmt::Debug for SlotInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlotInput")
            .field("id", &self.id)
            .field("rtsp_address", &self.rtsp_address)
            .field("rtsp_port", &self.rtsp_port)
            .field("onvif_address", &self.onvif_address)
            .field("onvif_port", &self.onvif_port)
            .field("interface", &self.interface)
            .field("camera_backend", &self.camera_backend)
            .field("camera_id", &"[REDACTED]")
            .field("camera", &"[REDACTED]")
            .field("device_name", &self.device_name)
            .field("endpoint_uuid", &self.endpoint_uuid)
            .field("streams", &self.streams)
            .field("credentials", &self.credentials)
            .field("detect", &self.detect)
            .field("mqtt", &RedactedMqtt(&self.mqtt))
            .field("events", &self.events)
            .finish()
    }
}

/// Unvalidated configuration boundary input accepting either legacy single-camera fields or
/// explicit multi-camera `cameras` slots (never both).
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProcessConfigInput {
    #[serde(default = "default_log_level")]
    pub(crate) log_level: String,
    #[serde(default)]
    pub(crate) rtsp_address: Option<IpAddr>,
    #[serde(default)]
    pub(crate) rtsp_port: Option<u16>,
    #[serde(default)]
    pub(crate) onvif_address: Option<IpAddr>,
    #[serde(default)]
    pub(crate) onvif_port: Option<u16>,
    #[serde(default)]
    pub(crate) interface: Option<String>,
    #[serde(default)]
    pub(crate) camera_backend: Option<CameraBackend>,
    #[serde(default)]
    pub(crate) camera_serial: Option<Secret>,
    #[serde(default)]
    pub(crate) camera_id: Option<Secret>,
    #[serde(default)]
    pub(crate) camera: Option<CameraConfig>,
    #[serde(default)]
    pub(crate) device_name: Option<String>,
    #[serde(default)]
    pub(crate) endpoint_uuid: Option<uuid::Uuid>,
    #[serde(default)]
    pub(crate) streams: Option<Streams>,
    #[serde(default)]
    pub(crate) credentials: Option<Credentials>,
    #[serde(default)]
    pub(crate) detect: Option<DetectConfig>,
    #[serde(default)]
    pub(crate) mqtt: Option<MqttConfig>,
    #[serde(default)]
    pub(crate) events: Option<EventsConfig>,
    #[serde(default)]
    pub(crate) cameras: Option<Vec<SlotInput>>,
}

impl fmt::Debug for ProcessConfigInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessConfigInput")
            .field("log_level", &self.log_level)
            .field("rtsp_address", &self.rtsp_address)
            .field("rtsp_port", &self.rtsp_port)
            .field("onvif_address", &self.onvif_address)
            .field("onvif_port", &self.onvif_port)
            .field("interface", &self.interface)
            .field("camera_backend", &self.camera_backend)
            .field("camera_serial", &"[REDACTED]")
            .field("camera_id", &"[REDACTED]")
            .field("camera", &"[REDACTED]")
            .field("device_name", &self.device_name)
            .field("endpoint_uuid", &self.endpoint_uuid)
            .field("streams", &self.streams)
            .field("credentials", &self.credentials)
            .field("detect", &self.detect)
            .field("mqtt", &self.mqtt.as_ref().map(RedactedMqtt))
            .field("events", &self.events)
            .field("cameras", &self.cameras)
            .finish()
    }
}

impl ProcessConfigInput {
    /// Parse and validate a multi-camera or legacy configuration document from TOML.
    pub(crate) fn parse_toml(contents: &str) -> Result<ValidatedProcessConfig, Error> {
        let input: Self = parse_toml_with_redaction(contents)?;
        input.validate()
    }

    /// Validate either a legacy single-camera input or an explicit multi-camera slot list,
    /// rejecting mixed legacy + multi-camera fields, duplicate identities, overlapping
    /// listeners, overlapping physical camera claims, and duplicate MQTT targets before opening any
    /// camera.
    pub(crate) fn validate(&self) -> Result<ValidatedProcessConfig, Error> {
        validate_log_level(&self.log_level)?;
        let Some(slot_inputs) = &self.cameras else {
            return self.resolve_legacy();
        };
        if let Some(legacy_key) = self.first_legacy_field() {
            return Err(Error::Validation {
                key: legacy_key,
                value: "cannot be combined with multi-camera `cameras` slots".into(),
            });
        }
        if slot_inputs.is_empty() {
            return Err(Error::Validation {
                key: "cameras",
                value: "must define at least one camera slot".into(),
            });
        }
        if slot_inputs.len() > MAX_CAMERA_SLOTS {
            return Err(Error::Validation {
                key: "cameras",
                value: format!("supports at most {MAX_CAMERA_SLOTS} camera slots"),
            });
        }
        validate_multi_slots(&self.log_level, slot_inputs)
    }

    fn first_legacy_field(&self) -> Option<&'static str> {
        [
            ("rtsp_address", self.rtsp_address.is_some()),
            ("rtsp_port", self.rtsp_port.is_some()),
            ("onvif_address", self.onvif_address.is_some()),
            ("onvif_port", self.onvif_port.is_some()),
            ("interface", self.interface.is_some()),
            ("camera_backend", self.camera_backend.is_some()),
            ("camera_serial", self.camera_serial.is_some()),
            ("camera_id", self.camera_id.is_some()),
            ("camera", self.camera.is_some()),
            ("device_name", self.device_name.is_some()),
            ("endpoint_uuid", self.endpoint_uuid.is_some()),
            ("streams", self.streams.is_some()),
            ("credentials", self.credentials.is_some()),
            ("detect", self.detect.is_some()),
            ("mqtt", self.mqtt.is_some()),
            ("events", self.events.is_some()),
        ]
        .into_iter()
        .find_map(|(key, present)| present.then_some(key))
    }

    fn resolve_legacy(&self) -> Result<ValidatedProcessConfig, Error> {
        let cfg = Config {
            rtsp_address: *require_legacy_field(self.rtsp_address.as_ref(), "rtsp_address")?,
            rtsp_port: *require_legacy_field(self.rtsp_port.as_ref(), "rtsp_port")?,
            onvif_address: *require_legacy_field(self.onvif_address.as_ref(), "onvif_address")?,
            onvif_port: *require_legacy_field(self.onvif_port.as_ref(), "onvif_port")?,
            interface: self.interface.clone(),
            camera_backend: self.camera_backend.unwrap_or_default(),
            camera_serial: self.camera_serial.clone(),
            camera_id: self.camera_id.clone(),
            camera: self.camera.clone().unwrap_or_default(),
            device_name: require_legacy_field(self.device_name.as_ref(), "device_name")?.clone(),
            log_level: self.log_level.clone(),
            endpoint_uuid: *require_legacy_field(self.endpoint_uuid.as_ref(), "endpoint_uuid")?,
            streams: require_legacy_field(self.streams.as_ref(), "streams")?.clone(),
            credentials: require_legacy_field(self.credentials.as_ref(), "credentials")?.clone(),
            detect: self.detect.clone().unwrap_or_default(),
            mqtt: self.mqtt.clone().unwrap_or_default(),
            events: self.events.unwrap_or_default(),
        };
        cfg.resolve_slots()
    }
}

fn require_legacy_field<'a, T>(field: Option<&'a T>, key: &'static str) -> Result<&'a T, Error> {
    field.ok_or_else(|| Error::Validation {
        key,
        value: "missing required configuration field".into(),
    })
}

pub(super) fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    normalized
}

fn selectors_disjoint(a: &CameraSlot, b: &CameraSlot) -> bool {
    let cam_a = a.camera();
    let cam_b = b.camera();
    let path_disjoint = a.camera_backend() == CameraBackend::V4l2
        && cam_a
            .device_path
            .as_deref()
            .zip(cam_b.device_path.as_deref())
            .is_some_and(|(pa, pb)| normalize_lexical_path(pa) != normalize_lexical_path(pb));
    let port_disjoint = cam_a
        .usb_port
        .as_deref()
        .zip(cam_b.usb_port.as_deref())
        .is_some_and(|(pa, pb)| pa != pb);
    let serial_disjoint = a
        .effective_camera_serial()
        .zip(b.effective_camera_serial())
        .is_some_and(|(sa, sb)| !sa.constant_time_eq(sb));
    let vendor_disjoint = cam_a
        .vendor_id_u16()
        .zip(cam_b.vendor_id_u16())
        .is_some_and(|(va, vb)| va != vb);
    let product_disjoint = cam_a
        .product_id_u16()
        .zip(cam_b.product_id_u16())
        .is_some_and(|(pa, pb)| pa != pb);
    path_disjoint || port_disjoint || serial_disjoint || vendor_disjoint || product_disjoint
}

fn mqtt_target(mqtt: &MqttConfig) -> (String, u16, &str) {
    (
        mqtt.broker_host.to_ascii_lowercase(),
        mqtt.broker_port,
        &mqtt.topic_prefix,
    )
}

fn validate_multi_slots(
    log_level: &str, slot_inputs: &[SlotInput],
) -> Result<ValidatedProcessConfig, Error> {
    let mut seen_ids = HashSet::with_capacity(slot_inputs.len());
    let mut seen_uuids: HashMap<uuid::Uuid, SlotId> = HashMap::with_capacity(slot_inputs.len());
    let mut bound_listeners: Vec<(SlotId, &'static str, ListenerEndpoint)> =
        Vec::with_capacity(slot_inputs.len() * 2);
    let mut slots: Vec<CameraSlot> = Vec::with_capacity(slot_inputs.len());

    for (idx, input) in slot_inputs.iter().enumerate() {
        let slot_id = SlotId::parse(&input.id).map_err(|failure| Error::Validation {
            key: failure.key,
            value: format!("slot[{idx}]: {}", failure.value),
        })?;
        if !seen_ids.insert(slot_id.clone()) {
            return Err(Error::Validation {
                key: "cameras.id",
                value: format!("duplicate slot identifier '{slot_id}'"),
            });
        }
        let listeners = ListenerPair::new(
            ListenerEndpoint::new(input.rtsp_address, input.rtsp_port),
            ListenerEndpoint::new(input.onvif_address, input.onvif_port),
        );
        listeners.validate_slot(&slot_id)?;
        validate_camera_bundle(&CameraBundleRef::from_slot(input)).map_err(|failure| {
            Error::Validation {
                key: failure.key,
                value: format!("slot '{slot_id}': {}", failure.value),
            }
        })?;
        if slot_inputs.len() > 1 && input.camera_backend == CameraBackend::Icc {
            return Err(Error::Validation {
                key: "cameras.camera_backend",
                value: format!(
                    "slot '{slot_id}': `icc` backend cannot be used with multiple camera slots"
                ),
            });
        }
        if let Some(prev_id) = seen_uuids.insert(input.endpoint_uuid, slot_id.clone()) {
            return Err(Error::Validation {
                key: "cameras.endpoint_uuid",
                value: format!(
                    "slots '{prev_id}' and '{slot_id}' share endpoint_uuid {}",
                    input.endpoint_uuid
                ),
            });
        }
        for (kind, endpoint) in [("rtsp", listeners.rtsp), ("onvif", listeners.onvif)] {
            for (prev_id, prev_kind, prev_ep) in &bound_listeners {
                if endpoint.overlaps(*prev_ep) {
                    return Err(Error::Validation {
                        key: "cameras.listeners",
                        value: format!(
                            "slot '{slot_id}' {kind} ({endpoint}) conflicts with slot '{prev_id}' {prev_kind} ({prev_ep})"
                        ),
                    });
                }
            }
            bound_listeners.push((slot_id.clone(), kind, endpoint));
        }
        let candidate = CameraSlot::from_slot_input(slot_id, input);
        for prev in &slots {
            if prev.camera_backend() == candidate.camera_backend()
                && !selectors_disjoint(prev, &candidate)
            {
                return Err(Error::Validation {
                    key: "cameras.camera",
                    value: format!(
                        "slots '{}' and '{}' share `{}` backend without disjoint physical selectors",
                        prev.id(),
                        candidate.id(),
                        candidate.camera_backend().as_str()
                    ),
                });
            }
            if prev.mqtt().enabled
                && candidate.mqtt().enabled
                && mqtt_target(prev.mqtt()) == mqtt_target(candidate.mqtt())
            {
                return Err(Error::Validation {
                    key: "cameras.mqtt",
                    value: format!(
                        "slots '{}' and '{}' share the same MQTT broker and topic_prefix",
                        prev.id(),
                        candidate.id()
                    ),
                });
            }
        }
        slots.push(candidate);
    }

    Ok(ValidatedProcessConfig {
        log_level: log_level.to_owned(),
        slots,
    })
}

pub(super) fn validate_single_config(cfg: &Config) -> Result<(), Error> {
    ListenerPair::new(
        ListenerEndpoint::new(cfg.rtsp_address, cfg.rtsp_port),
        ListenerEndpoint::new(cfg.onvif_address, cfg.onvif_port),
    )
    .validate_single_camera()?;
    validate_log_level(&cfg.log_level)?;
    validate_camera_bundle(&CameraBundleRef::from_config(cfg))?;
    Ok(())
}

pub(super) fn resolve_single_config(cfg: &Config) -> Result<ValidatedProcessConfig, Error> {
    validate_single_config(cfg)?;
    Ok(ValidatedProcessConfig {
        log_level: cfg.log_level.clone(),
        slots: vec![CameraSlot::from_config(cfg)],
    })
}
