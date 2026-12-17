//! Fujifilm X-series PTP vendor extension: PC Tether handshake, live view, still capture, and
//! total property/event parsers.
//!
//! [`FujifilmCamera::run`] scopes a connected camera to a PTP session. The handshake, live-view
//! stream, still capture, teardown, and simulator contract are specified in `docs/architecture.md`,
//! "Fujifilm PTP driver contract".
//!
//! What this module provides:
//! - Vendor codes: [`codes`] (`VENDOR_ID = 0x04CB`, [`op`], [`prop`], [`handle`], [`usb_mode`],
//!   [`tether_mode`], [`capture_state`], [`event`], [`response`])
//! - Total parsers: [`parse_device_info`], [`parse_device_prop_desc`], [`parse_object_info`],
//!   [`parse_prop_scalar`], [`parse_events`], [`classify_event`], [`decode_live_view_frame`], and
//!   [`validate_live_view_jpeg`]
//! - Camera lifecycle: [`FujifilmCamera`], [`FujifilmConfig`], [`LiveViewMethod`],
//!   [`CapturedStill`]
//! - Simulator (under `test` or `test-support`): [`sim::SimFujifilmSession`]
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h` (`PTP_VENDOR_FUJI`, `0xD215` / `0xD21C` / `0xD212`,
//!   standard PTP `0x1008`/`0x1009`/`0x100A`/`0x100E`/`0x1014`/`0x1015`/`0x1016`)
//! - `libgphoto2` `camlibs/ptp2/library.c` & `config.c` (Fujifilm X-series USB tether mode,
//!   live-view handle `0x80000001`, and `InitiateCapture` + SDRAM object transfer)
//! - `docs/architecture.md`

mod camera;
pub mod codes;
mod error;
mod events;
mod live_view;
#[cfg(any(test, feature = "test-support"))]
pub mod sim;

pub use camera::{CapturedStill, FujifilmCamera, FujifilmConfig, LiveViewMethod};
pub use codes::{
    VENDOR_ID, capture_state, event, handle, op, prop, response, tether_mode, usb_mode,
};
pub use error::{EventParseError, FujifilmError, LiveViewError, PropParseError};
pub use events::{
    FujifilmEvent, MAX_EVENT_RECORDS, classify_event, parse_device_info, parse_device_prop_desc,
    parse_events, parse_object_info, parse_prop_scalar,
};
pub use live_view::{MAX_LIVE_VIEW_BYTES, decode_live_view_frame, validate_live_view_jpeg};

#[cfg(test)]
mod tests;
