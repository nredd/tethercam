//! Native multi-vendor USB listing and selection helpers over [`usb::Bus`](crate::transport::usb::Bus).
//!
//! References:
//! - `docs/usb.md`
//! - `docs/architecture.md`, camera actor contract

use std::io::Write;

use super::{Error, sanitize_device_text};
use crate::config::Config;
#[cfg(test)]
use crate::supervisor::OpenError;
use crate::supervisor::sanitize_usb_error;
#[cfg(test)]
use crate::transport::usb::UsbError;
use crate::transport::usb::{Bus, CameraInfo, UsbFilter, UsbVendor, camera, list_cameras};

#[cfg(test)]
pub(super) type Native<B> = crate::supervisor::UsbBusFactory<B>;

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;

#[cfg(test)]
fn sanitize(error: &UsbError) -> OpenError {
    sanitize_usb_error(error)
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

fn vendor_label(camera: &CameraInfo) -> &'static str {
    camera.vendor().map_or("unknown", UsbVendor::as_str)
}

/// Report candidate count, vendors, and modes without printing USB serials or OS bus paths.
pub(super) fn report<B: Bus>(bus: &B, out: &mut dyn Write) -> Result<(), Error> {
    let cameras = list_cameras(bus).map_err(|error| sanitize_usb_error(&error))?;
    writeln!(out, "Detected cameras: {}", cameras.len())?;
    for (index, camera) in cameras.iter().enumerate() {
        writeln!(
            out,
            "Camera {}: {} USB mode {}",
            index.saturating_add(1),
            vendor_label(camera),
            camera.mode
        )?;
    }
    Ok(())
}

/// List sanitized USB camera candidates for `tethercam cameras`.
///
/// Prints index, backend, `VID:PID`, sanitized USB port/bus topology, sanitized product label,
/// USB mode, and vendor. Raw USB serial numbers are never printed or logged.
pub(super) fn list<B: Bus>(bus: &B, filter: &UsbFilter, out: &mut dyn Write) -> Result<(), Error> {
    let cameras = list_cameras(bus).map_err(|error| sanitize_usb_error(&error))?;
    writeln!(out, "Detected cameras: {}", cameras.len())?;
    let has_filter = !filter.is_empty();
    let distinct_matches = camera::distinct_matching(&cameras, filter).len();
    for (index, camera) in cameras.iter().enumerate() {
        let selected = has_filter && filter.matches(camera);
        let location = location_tag(camera);
        let label = product_label(camera);
        let vendor = vendor_label(camera);
        let suffix = if selected { "  (selected)" } else { "" };
        writeln!(
            out,
            "{}  usb  {:04x}:{:04x}  {location}  {label}  mode={}{suffix}  vendor={vendor}",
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
