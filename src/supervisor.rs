//! Single-owner camera actor and bounded, on-demand live-view pipeline.
//!
//! Cancellation is a request, never cancellation of an active camera transaction. The actor
//! observes it between completed session operations (or while idling in `park_idle` / reconnect
//! backoff) and always awaits [`CameraSource::run_session`] through session close.
//!
//! References:
//! - `docs/architecture.md`, Sony driver and streams contracts
//! - [RTP, RFC 3550](https://www.rfc-editor.org/rfc/rfc3550)

mod actor;
mod control;
mod coordinator;
mod counters;
mod detect;
mod event_still;
mod pipeline;
mod runtime;
mod sony_control;
mod sony_source;
mod source;
#[cfg(test)]
pub(crate) mod testing;
mod v4l2_control;
mod v4l2_source;
mod vendor_source;

pub use actor::{CameraFactory, CameraStatus, Control, OpenError, Supervisor, SupervisorError};
pub use control::CameraControl;
pub(crate) use coordinator::{PreparedSlot, SlotOutcome, coordinate_slots};
pub use counters::CounterSnapshot;
#[cfg(feature = "test-support")]
pub use counters::{STATUS_CORE_COUNTERS, STATUS_OPTIONAL_COUNTERS};
pub use pipeline::{PipelineError, RuntimeSource};
pub(crate) use pipeline::{PipelineSettings, check_first_payload};
#[cfg(feature = "test-support")]
pub use runtime::serve_source_ephemeral;
#[cfg(all(test, feature = "macos-icc"))]
pub(crate) use runtime::serve_until;
pub use runtime::{RunError, serve, serve_source};
pub(crate) use runtime::{device_description, listener_address};
#[cfg(test)]
pub(crate) use runtime::{
    ephemeral_ports, model, verify_distinct_slot, verify_distinct_slot_dims,
    with_ephemeral_listeners,
};
pub use sony_source::{SonySession, SonySource};
pub use source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, ProbeSummary, SessionBody,
    SourceCapabilities, StillObject,
};
pub use v4l2_source::{V4l2Session, V4l2Source};
pub(crate) use v4l2_source::{map_open_error, v4l2_camera_config, v4l2_select_filter};
#[cfg(test)]
pub(crate) use vendor_source::{UsbBusFactory, VendorFactory};
pub(crate) use vendor_source::{UsbPtpSource, sanitize_usb_error};
