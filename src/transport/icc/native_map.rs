//! Pure mappings between `image-capture` types and [`crate::transport::icc`] types.
//!
//! Kept apart from `native` so the real-hardware delegations there stay a line or two per call
//! and every error mapping, conversion and event-drain decision is enforced at 100% coverage on
//! macOS.
//!
//! References:
//! - <https://github.com/nredd/image-capture/blob/main/docs/native-contract.md>

use std::sync::mpsc::TryRecvError;

use image_capture::client::{CommandResult, DeviceId, Error, Timeout};
use image_capture::events::EventReceiver;

use super::{IccDeviceId, IccError, IccReply, IccTimeout};

/// Map the crate's error onto sanitized categories. Total over every variant.
pub(super) fn map_error(error: Error) -> IccError {
    match error {
        Error::InvalidInput => IccError::InvalidInput,
        Error::Busy => IccError::Busy,
        Error::AdmissionExpired => IccError::AdmissionExpired,
        Error::WaitExpired => IccError::DeadlineExceeded,
        Error::Disconnected => IccError::Disconnected,
        Error::NotFound => IccError::NotFound,
        Error::Ambiguous => IccError::Ambiguous,
        Error::LimitExceeded => IccError::LimitExceeded,
        Error::NativeFailure => IccError::NativeFailure,
        Error::InvalidResponse => IccError::MalformedCompletion,
        Error::CallbackFailure => IccError::CallbackFailure,
        Error::Quarantined => IccError::Quarantined,
        Error::NotMainThread
        | Error::AlreadyCreated
        | Error::IdentityExhausted
        | Error::WorkerPanicked
        | Error::WorkerStartFailed => IccError::Runtime,
    }
}

pub(super) fn native_timeout(limit: IccTimeout) -> Timeout {
    Timeout {
        admission: limit.admission(),
        wait: limit.wait(),
    }
}

pub(super) fn reply(result: CommandResult) -> IccReply {
    IccReply {
        code: result.response.code,
        params: result.response.parameters,
        data: result.data,
    }
}

pub(super) fn identifiers(devices: &[DeviceId]) -> Result<Vec<IccDeviceId>, IccError> {
    devices
        .iter()
        .map(|id| IccDeviceId::new(id.as_str().to_owned()))
        .collect()
}

/// One queued advisory event. Loss is reported before anything else, because events queued
/// around a loss cannot be trusted to be complete.
pub(super) fn next_event(events: &EventReceiver) -> Result<Option<Vec<u8>>, IccError> {
    if events.take_overflow() {
        return Err(IccError::EventOverflow);
    }
    match events.try_recv() {
        Ok(event) => Ok(Some(event.0)),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) => Err(IccError::Disconnected),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use image_capture::events::{Event, event_channel};
    use image_capture::framing::Response;

    use super::*;

    #[test]
    fn every_native_error_has_a_sanitized_category() {
        let table = [
            (Error::NotMainThread, IccError::Runtime),
            (Error::AlreadyCreated, IccError::Runtime),
            (Error::InvalidInput, IccError::InvalidInput),
            (Error::Busy, IccError::Busy),
            (Error::AdmissionExpired, IccError::AdmissionExpired),
            (Error::WaitExpired, IccError::DeadlineExceeded),
            (Error::Disconnected, IccError::Disconnected),
            (Error::NotFound, IccError::NotFound),
            (Error::Ambiguous, IccError::Ambiguous),
            (Error::LimitExceeded, IccError::LimitExceeded),
            (Error::NativeFailure, IccError::NativeFailure),
            (Error::InvalidResponse, IccError::MalformedCompletion),
            (Error::CallbackFailure, IccError::CallbackFailure),
            (Error::Quarantined, IccError::Quarantined),
            (Error::IdentityExhausted, IccError::Runtime),
            (Error::WorkerPanicked, IccError::Runtime),
            (Error::WorkerStartFailed, IccError::Runtime),
        ];
        for (native, expected) in table {
            assert_eq!(map_error(native), expected, "{native:?}");
        }
    }

    #[test]
    fn timeouts_replies_and_identifiers_convert_without_loss() {
        let wait = IccTimeout::new(Duration::from_secs(2), Duration::from_secs(9)).unwrap();
        let native = native_timeout(wait);
        assert_eq!(
            (native.admission, native.wait),
            (Duration::from_secs(2), Duration::from_secs(9))
        );
        let converted = reply(CommandResult {
            response: Response {
                code: 0x2001,
                transaction_id: 77,
                parameters: vec![1, 2],
            },
            data: vec![9, 8],
        });
        assert_eq!(
            converted,
            IccReply {
                code: 0x2001,
                params: vec![1, 2],
                data: vec![9, 8],
            }
        );
        let ids = [DeviceId::new("synthetic-a".into()).unwrap()];
        assert_eq!(
            identifiers(&ids).unwrap(),
            [IccDeviceId::new("synthetic-a".into()).unwrap()]
        );
        assert_eq!(identifiers(&[]), Ok(Vec::new()));
    }

    #[test]
    fn events_report_loss_first_then_drain_then_disconnect() {
        let (sender, receiver) = event_channel(2, 4);
        assert_eq!(next_event(&receiver), Ok(None));
        for bytes in [vec![1], vec![2], vec![3]] {
            let _ = sender.publish(Event(bytes));
        }
        assert_eq!(next_event(&receiver), Err(IccError::EventOverflow));
        assert_eq!(next_event(&receiver), Ok(Some(vec![1])));
        assert_eq!(next_event(&receiver), Ok(Some(vec![2])));
        assert_eq!(next_event(&receiver), Ok(None));
        drop(sender);
        assert_eq!(next_event(&receiver), Err(IccError::Disconnected));
    }
}
