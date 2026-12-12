//! Native USB factory over the existing generic bus API; no protocol logic is duplicated.
//!
//! References:
//! - `docs/usb.md`
//! - `docs/architecture.md`, camera actor contract

use std::io::Write;
use std::time::Duration;

use super::{Error, sanitize_device_text};
use crate::config::Config;
use crate::supervisor::{CameraFactory, OpenError};
use crate::transport::usb::{
    Bus, CameraInfo, RawDevice, UsbError, UsbFilter, UsbTransport, camera, list_cameras, open,
};

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;

/// The only error material allowed out of a bus implementation is a fixed category.
fn sanitize(error: &UsbError) -> OpenError {
    match error {
        UsbError::PermissionDenied => OpenError::Permission,
        UsbError::WrongMode(_) => OpenError::Mode,
        UsbError::Busy => OpenError::Busy,
        UsbError::NoCamera | UsbError::Disconnected => OpenError::Disconnected,
        UsbError::Ambiguous => OpenError::Ambiguous,
        UsbError::Descriptor(_) | UsbError::Other(_) => OpenError::Discovery,
    }
}

/// Build the raw-USB selection filter from a validated configuration.
pub(super) fn filter_from_config(cfg: &Config) -> UsbFilter {
    UsbFilter {
        vendor_id: cfg.camera.vendor_id_u16(),
        product_id: cfg.camera.product_id_u16(),
        serial: cfg.effective_camera_serial().cloned(),
        usb_port: cfg.camera.usb_port.clone(),
    }
}

pub(super) fn format_location_tag(usb_port: Option<&str>, bus: &str) -> String {
    if let Some(port) = usb_port.map(sanitize_device_text).filter(|s| !s.is_empty()) {
        return format!("port={port}");
    }
    let bus = sanitize_device_text(bus);
    if bus.is_empty() {
        "port=unknown".into()
    } else {
        format!("bus={bus}")
    }
}

pub(super) fn format_device_label(raw: Option<&str>) -> String {
    raw.map(sanitize_device_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn location_tag(camera: &CameraInfo) -> String {
    format_location_tag(camera.usb_port.as_deref(), &camera.address.bus)
}

fn product_label(camera: &CameraInfo) -> String {
    format_device_label(camera.product.as_deref())
}

/// Report candidate count and modes without printing USB serials or OS bus paths.
pub(super) fn report<B: Bus>(bus: &B, out: &mut dyn Write) -> Result<(), Error> {
    let cameras = list_cameras(bus).map_err(|error| sanitize(&error))?;
    writeln!(out, "Detected cameras: {}", cameras.len())?;
    for (index, camera) in cameras.iter().enumerate() {
        writeln!(
            out,
            "Camera {}: USB mode {}",
            index.saturating_add(1),
            camera.mode
        )?;
    }
    Ok(())
}

/// List sanitized USB camera candidates for `tethercam cameras`.
///
/// Prints index, backend, `VID:PID`, sanitized USB port/bus topology, sanitized product label,
/// and USB mode. Raw USB serial numbers are never printed or logged.
pub(super) fn list<B: Bus>(bus: &B, filter: &UsbFilter, out: &mut dyn Write) -> Result<(), Error> {
    let cameras = list_cameras(bus).map_err(|error| sanitize(&error))?;
    writeln!(out, "Detected cameras: {}", cameras.len())?;
    let has_filter = !filter.is_empty();
    let distinct_matches = camera::distinct_matching(&cameras, filter).len();
    for (index, camera) in cameras.iter().enumerate() {
        let selected = has_filter && filter.matches(camera);
        let location = location_tag(camera);
        let label = product_label(camera);
        let suffix = if selected { "  (selected)" } else { "" };
        writeln!(
            out,
            "{}  usb  {:04x}:{:04x}  {location}  {label}  mode={}{suffix}",
            index.saturating_add(1),
            camera.vendor_id,
            camera.product_id,
            camera.mode,
        )?;
    }
    if has_filter && distinct_matches == 0 {
        writeln!(
            out,
            "Configured [camera] selector matches none of these devices; the service waits for a match and never falls back."
        )?;
    } else if has_filter && distinct_matches > 1 {
        writeln!(
            out,
            "Configured [camera] selector matches {distinct_matches} devices; refine `[camera]` (`usb_port`, `product_id`, or `serial`) so only one matches."
        )?;
    } else if !has_filter && distinct_matches > 1 {
        writeln!(
            out,
            "Multiple cameras detected; select one under `[camera]` (`vendor_id`, `product_id`, `usb_port`, or `serial`) or legacy `camera_serial`."
        )?;
    }
    writeln!(
        out,
        "Raw USB selects via `[camera]` (`vendor_id`, `product_id`, `usb_port`, `serial`) or legacy `camera_serial` (serials are never printed here); --describe is for camera_backend = \"icc\"."
    )?;
    Ok(())
}

pub(super) struct Native<B> {
    bus: B,
    filter: UsbFilter,
}

impl<B> Native<B> {
    /// Retain the selection criteria; construction never enumerates or opens a device.
    pub(super) fn new(bus: B, filter: UsbFilter) -> Self {
        Self { bus, filter }
    }
}

impl<B: Bus + Send> CameraFactory for Native<B> {
    type Camera = UsbTransport<<B::Device as RawDevice>::Port>;
    type Session = crate::ptp::session::Session<Self::Camera>;

    fn session(
        &self, camera: Self::Camera, mut cfg: crate::ptp::session::SessionConfig,
        clock: fn() -> std::time::Instant,
    ) -> Self::Session {
        cfg.max_packet_size = camera.bulk_max_packet_size();
        Self::Session::new(camera, cfg).with_clock(clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }

    async fn connect(&mut self) -> Result<Option<Self::Camera>, OpenError> {
        let cameras = list_cameras(&self.bus).map_err(|error| sanitize(&error))?;
        let camera = match camera::select(&cameras, &self.filter) {
            Ok(camera) => camera,
            Err(UsbError::NoCamera) => return Ok(None),
            Err(UsbError::Ambiguous) => {
                tracing::warn!(
                    event = "usb_ambiguous_cameras",
                    candidates = camera::distinct_matching(&cameras, &self.filter).len()
                );
                return Err(OpenError::Ambiguous);
            }
            Err(error) => return Err(sanitize(&error)),
        };
        open(&self.bus, camera)
            .await
            .map(Some)
            .map_err(|error| sanitize(&error))
    }

    fn release(&mut self, camera: Self::Camera) {
        drop(camera);
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}
