//! Pure mappings between `nusb` types and this crate's types.
//!
//! Kept apart from `nusb_backend` so the real-hardware glue there stays
//! a line or two per call and every decision is tested here.
//!
//! References:
//! - nusb 0.2 `TransferError` and `ErrorKind`: <https://docs.rs/nusb/0.2>

use nusb::transfer::{Buffer, TransferError};
use nusb::{ErrorKind, Speed};

use super::UsbError;
use super::camera::BusSpeed;
use super::port::PortError;

/// Upper bound on recycled `nusb` transfer buffer capacity (256 KiB) so multi-MB still
/// transfers are released back to the allocator instead of retained indefinitely.
pub(super) const MAX_RECYCLED_BUFFER_CAP: usize = 256 * 1024;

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

/// Take a recycled IN transfer [`Buffer`] when its capacity fits `requested_len`, or allocate a
/// fresh one otherwise.
#[must_use]
pub(super) fn take_in_buffer(slot: &mut Option<Buffer>, requested_len: usize) -> Buffer {
    match slot.take() {
        Some(mut buf) if buf.capacity() >= requested_len => {
            buf.clear();
            buf.set_requested_len(requested_len);
            buf
        }
        _ => Buffer::new(requested_len),
    }
}

/// Take a recycled OUT transfer [`Buffer`] when its capacity fits `data`, or allocate a fresh one,
/// and fill it with `data`.
#[must_use]
pub(super) fn take_out_buffer(slot: &mut Option<Buffer>, data: &[u8]) -> Buffer {
    let mut buf = match slot.take() {
        Some(mut buf) if buf.capacity() >= data.len() => {
            buf.clear();
            buf
        }
        _ => Buffer::new(data.len()),
    };
    buf.extend_from_slice(data);
    buf
}

/// Return a completed [`Buffer`] to `slot` when its capacity does not exceed
/// [`MAX_RECYCLED_BUFFER_CAP`], clearing its initialized length first; oversized buffers are
/// dropped.
pub(super) fn recycle_buffer(slot: &mut Option<Buffer>, mut buf: Buffer) {
    if buf.capacity() <= MAX_RECYCLED_BUFFER_CAP {
        buf.clear();
        *slot = Some(buf);
    }
}

/// Complete an IN transfer: copy received bytes on success, map any error, and recycle `buffer`
/// when within [`MAX_RECYCLED_BUFFER_CAP`].
pub(super) fn finish_in(
    slot: &mut Option<Buffer>, destination: &mut [u8], status: Result<(), TransferError>,
    buffer: Buffer,
) -> Result<usize, PortError> {
    let result = status
        .map_err(transfer_error)
        .map(|()| copy_received(destination, &buffer));
    recycle_buffer(slot, buffer);
    result
}

/// Complete an OUT transfer: return `actual_len` on success, map any error, and recycle `buffer`
/// when within [`MAX_RECYCLED_BUFFER_CAP`].
pub(super) fn finish_out(
    slot: &mut Option<Buffer>, status: Result<(), TransferError>, actual_len: usize, buffer: Buffer,
) -> Result<usize, PortError> {
    let result = status.map_err(transfer_error).map(|()| actual_len);
    recycle_buffer(slot, buffer);
    result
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

    #[test]
    fn recycles_in_and_out_buffers_up_to_cap() {
        // Cold IN slot allocates with exact requested_len.
        let mut in_slot = None;
        let mut buf = take_in_buffer(&mut in_slot, 512);
        assert!(in_slot.is_none());
        assert_eq!(buf.len(), 0);
        assert_eq!(buf.requested_len(), 512);
        assert!(buf.capacity() >= 512);
        buf.extend_from_slice(&[0xAA; 16]);
        let warm_cap = buf.capacity();

        // Recycling clears length and stores the buffer in the slot.
        recycle_buffer(&mut in_slot, buf);
        assert_eq!(in_slot.as_ref().map(Buffer::len), Some(0));
        assert_eq!(in_slot.as_ref().map(Buffer::capacity), Some(warm_cap));

        // Warm IN reuse with smaller requested_len keeps capacity, resets len and requested_len.
        let reused = take_in_buffer(&mut in_slot, 128);
        assert!(in_slot.is_none());
        assert_eq!(reused.len(), 0);
        assert_eq!(reused.requested_len(), 128);
        assert_eq!(reused.capacity(), warm_cap);

        // Warm IN request exceeding cached capacity allocates a fresh buffer without panicking.
        recycle_buffer(&mut in_slot, reused);
        let bigger = take_in_buffer(&mut in_slot, warm_cap + 64);
        assert!(in_slot.is_none());
        assert_eq!(bigger.len(), 0);
        assert_eq!(bigger.requested_len(), warm_cap + 64);
        assert!(bigger.capacity() >= warm_cap + 64);

        // Cap boundary: exact MAX_RECYCLED_BUFFER_CAP is retained, +1 is dropped.
        let at_cap = Buffer::new(MAX_RECYCLED_BUFFER_CAP);
        assert_eq!(at_cap.capacity(), MAX_RECYCLED_BUFFER_CAP);
        recycle_buffer(&mut in_slot, at_cap);
        assert!(in_slot.is_some());

        in_slot = None;
        let over_cap = Buffer::new(MAX_RECYCLED_BUFFER_CAP + 1);
        assert!(over_cap.capacity() > MAX_RECYCLED_BUFFER_CAP);
        recycle_buffer(&mut in_slot, over_cap);
        assert!(in_slot.is_none());

        // Cold OUT slot, warm reuse (clearing prior payload), ZLP, and warm grow.
        let mut out_slot = None;
        let first_out = take_out_buffer(&mut out_slot, &[1, 2, 3, 4]);
        assert_eq!(&*first_out, &[1, 2, 3, 4]);
        let out_cap = first_out.capacity();
        recycle_buffer(&mut out_slot, first_out);
        assert_eq!(out_slot.as_ref().map(Buffer::len), Some(0));

        let reused_out = take_out_buffer(&mut out_slot, &[9, 8]);
        assert_eq!(&*reused_out, &[9, 8]);
        assert_eq!(reused_out.capacity(), out_cap);

        recycle_buffer(&mut out_slot, reused_out);
        let zlp = take_out_buffer(&mut out_slot, &[]);
        assert!(zlp.is_empty());
        assert_eq!(zlp.capacity(), out_cap);

        recycle_buffer(&mut out_slot, zlp);
        let larger_payload = vec![0x55_u8; out_cap + 32];
        let grown = take_out_buffer(&mut out_slot, &larger_payload);
        assert_eq!(&*grown, larger_payload.as_slice());
        assert!(grown.capacity() >= larger_payload.len());
    }

    #[test]
    fn finish_in_and_out_copy_map_errors_and_recycle() {
        let mut in_slot = None;
        let mut dst = [0_u8; 4];
        let received = Buffer::from(vec![10, 20, 30]);
        assert_eq!(finish_in(&mut in_slot, &mut dst, Ok(()), received), Ok(3));
        assert_eq!(dst, [10, 20, 30, 0]);
        assert_eq!(in_slot.as_ref().map(Buffer::len), Some(0));

        // On transfer error, destination is untouched and buffer is still recycled.
        let mut err_dst = [7_u8; 4];
        let stale = Buffer::from(vec![1, 2, 3, 4]);
        in_slot = None;
        assert_eq!(
            finish_in(&mut in_slot, &mut err_dst, Err(TransferError::Stall), stale),
            Err(PortError::Stall)
        );
        assert_eq!(err_dst, [7, 7, 7, 7]);
        assert_eq!(in_slot.as_ref().map(Buffer::len), Some(0));

        // OUT completion returns actual_len on Ok, maps error on Err, and recycles in both cases.
        let mut out_slot = None;
        let sent = Buffer::from(vec![0xAA; 8]);
        assert_eq!(finish_out(&mut out_slot, Ok(()), 8, sent), Ok(8));
        assert_eq!(out_slot.as_ref().map(Buffer::len), Some(0));

        out_slot = None;
        let failed = Buffer::from(vec![0xBB; 8]);
        assert_eq!(
            finish_out(&mut out_slot, Err(TransferError::Disconnected), 0, failed),
            Err(PortError::Disconnected)
        );
        assert_eq!(out_slot.as_ref().map(Buffer::len), Some(0));
    }
}
