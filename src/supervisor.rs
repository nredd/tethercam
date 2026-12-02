//! Single-owner camera actor and bounded, on-demand live-view pipeline.
//!
//! Cancellation is a request, never cancellation of a camera future. The actor observes it
//! only between completed Sony operations and always awaits `SonyCamera::run` through close.
//!
//! References:
//! - `docs/architecture.md`, Sony driver and streams contracts
//! - [RTP, RFC 3550](https://www.rfc-editor.org/rfc/rfc3550)

mod actor;
mod counters;
mod detect;
mod event_still;
mod pipeline;
mod runtime;
#[cfg(test)]
pub(crate) mod testing;

pub use actor::{CameraFactory, CameraStatus, Control, OpenError, Supervisor, SupervisorError};
pub use counters::CounterSnapshot;
pub(crate) use pipeline::check_first_frame;
pub use pipeline::{PipelineError, RuntimeSource};
pub(crate) use runtime::device_description;
#[cfg(test)]
pub(crate) use runtime::model;
#[cfg(all(test, feature = "macos-icc"))]
pub(crate) use runtime::serve_until;
pub use runtime::{RunError, serve};
