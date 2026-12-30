//! Pure mappings between `nusb` types and this crate's types.
//!
//! Kept apart from `nusb_backend` so the real-hardware glue there stays
//! a line or two per call and every decision is tested here.
//!
//! References:
//! - nusb 0.2 `TransferError` and `ErrorKind`: <https://docs.rs/nusb/0.2>

use nusb::transfer::TransferError;
use nusb::{ErrorKind, Speed};

use super::UsbError;
use super::camera::BusSpeed;
use super::port::PortError;

/// Map a reported connection speed.
#[must_use]
pub(super) fn speed(speed: Option<Speed>) -> BusSpeed {
    match speed {
        Some(Speed::Low) => BusSpeed::Low,
        Some(Speed::Full) => BusSpeed::Full,
        Some(Speed::High) => BusSpeed::High,
        Some(Speed::Super) => BusSpeed::Super,
        Some(Speed::SuperPlus) => BusSpeed::SuperPlus,
        _ => BusSpeed::Unknown,
    }
}

/// Map an `nusb` open, enumeration or claim error.
#[must_use]
pub(super) fn usb_error(kind: ErrorKind, message: String) -> UsbError {
    match kind {
        ErrorKind::Disconnected => UsbError::Disconnected,
        ErrorKind::Busy => UsbError::Busy,
        ErrorKind::PermissionDenied => UsbError::PermissionDenied,
        _ => UsbError::Other(message),
    }
}

/// Map an `nusb` error on an already-open device.
#[must_use]
pub(super) fn port_error_from_kind(kind: ErrorKind, message: String) -> PortError {
    match kind {
        ErrorKind::Disconnected => PortError::Disconnected,
        _ => PortError::Other(message),
    }
}

/// Map a failed transfer.
#[must_use]
pub(super) fn transfer_error(error: TransferError) -> PortError {
    match error {
        TransferError::Stall => PortError::Stall,
        TransferError::Disconnected => PortError::Disconnected,
        TransferError::Cancelled => PortError::Timeout,
        other => PortError::Other(other.to_string()),
    }
}

/// Format a stable USB topology port path (`"<bus>-<p1>.<p2>..."`) from `nusb`'s `bus_id` and
/// `port_chain`. Returns `None` when either component is absent.
#[must_use]
pub(super) fn usb_port(bus_id: &str, port_chain: &[u8]) -> Option<String> {
    if bus_id.is_empty() || port_chain.is_empty() {
        return None;
    }
    let bus = if bus_id.bytes().all(|b| b.is_ascii_digit()) {
        let trimmed = bus_id.trim_start_matches('0');
        if trimmed.is_empty() { "0" } else { trimmed }
    } else {
        bus_id
    };
    let mut path = String::from(bus);
    path.push('-');
    for (index, port) in port_chain.iter().enumerate() {
        if index > 0 {
            path.push('.');
        }
        path.push_str(&port.to_string());
    }
    Some(path)
}

/// Copy a completed transfer into the caller's buffer; returns the bytes the device sent.
///
/// The count is what the device transferred, even when `destination` is smaller, so a caller
/// can detect an oversized transfer.
#[must_use]
pub(super) fn copy_received(destination: &mut [u8], received: &[u8]) -> usize {
    let copied = received.len().min(destination.len());
    let (dst, _) = destination.split_at_mut(copied);
    let (src, _) = received.split_at(copied);
    dst.copy_from_slice(src);
    received.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_speed() {
        assert_eq!(speed(Some(Speed::Low)), BusSpeed::Low);
        assert_eq!(speed(Some(Speed::Full)), BusSpeed::Full);
        assert_eq!(speed(Some(Speed::High)), BusSpeed::High);
        assert_eq!(speed(Some(Speed::Super)), BusSpeed::Super);
        assert_eq!(speed(Some(Speed::SuperPlus)), BusSpeed::SuperPlus);
        assert_eq!(speed(None), BusSpeed::Unknown);
    }

    #[test]
    fn maps_open_errors() {
        let map = |kind| usb_error(kind, "detail".into());
        assert_eq!(map(ErrorKind::Disconnected), UsbError::Disconnected);
        assert_eq!(map(ErrorKind::Busy), UsbError::Busy);
        assert_eq!(map(ErrorKind::PermissionDenied), UsbError::PermissionDenied);
        assert_eq!(map(ErrorKind::NotFound), UsbError::Other("detail".into()));
        assert_eq!(map(ErrorKind::Other), UsbError::Other("detail".into()));
    }

    #[test]
    fn maps_device_errors() {
        assert_eq!(
            port_error_from_kind(ErrorKind::Disconnected, "x".into()),
            PortError::Disconnected
        );
        assert_eq!(
            port_error_from_kind(ErrorKind::Busy, "x".into()),
            PortError::Other("x".into())
        );
    }

    #[test]
    fn maps_transfer_errors() {
        assert_eq!(transfer_error(TransferError::Stall), PortError::Stall);
        assert_eq!(
            transfer_error(TransferError::Disconnected),
            PortError::Disconnected
        );
        assert_eq!(transfer_error(TransferError::Cancelled), PortError::Timeout);
        assert_eq!(
            transfer_error(TransferError::Fault),
            PortError::Other("hardware fault or protocol violation".into())
        );
    }

    #[test]
    fn copies_what_fits_and_reports_what_arrived() {
        let mut empty = [];
        assert_eq!(copy_received(&mut empty, &[]), 0);
        assert_eq!(copy_received(&mut empty, &[1, 2, 3]), 3);

        let mut untouched = [7_u8; 3];
        assert_eq!(copy_received(&mut untouched, &[]), 0);
        assert_eq!(untouched, [7, 7, 7]);

        let mut small = [0_u8; 2];
        assert_eq!(copy_received(&mut small, &[1, 2, 3]), 3);
        assert_eq!(small, [1, 2]);

        let mut exact = [0_u8; 3];
        assert_eq!(copy_received(&mut exact, &[4, 5, 6]), 3);
        assert_eq!(exact, [4, 5, 6]);

        let mut large = [9_u8; 4];
        assert_eq!(copy_received(&mut large, &[1, 2]), 2);
        assert_eq!(large, [1, 2, 9, 9]);
    }

    #[test]
    fn formats_usb_topology_port_paths() {
        assert_eq!(usb_port("", &[1]), None);
        assert_eq!(usb_port("002", &[]), None);
        assert_eq!(usb_port("002", &[1]).as_deref(), Some("2-1"));
        assert_eq!(usb_port("001", &[2, 3]).as_deref(), Some("1-2.3"));
        assert_eq!(usb_port("000", &[4]).as_deref(), Some("0-4"));
        assert_eq!(usb_port("0a", &[1, 2, 3]).as_deref(), Some("0a-1.2.3"));
    }
}
