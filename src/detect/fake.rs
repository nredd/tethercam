//! Deterministic scripted [`Detector`] implementation for tests and benchmarks.
//!
//! [`FakeDetector`] lets lifecycle, runtime, and integration tests exercise detections and
//! error paths with zero ML weights or hardware dependencies.
//!
//! References:
//! - `docs/architecture.md`, object detection core contract

use std::collections::VecDeque;

use super::types::{Detection, RgbFrame};
use super::{DetectError, Detector};

/// A deterministic [`Detector`] driven by a queue of scripted responses.
///
/// Each [`Detector::detect`] call pops the next scripted entry; once the queue is empty it
/// returns the configured fallback (by default `Ok(Vec::new())`).
#[derive(Debug, Clone)]
pub struct FakeDetector {
    responses: VecDeque<Result<Vec<Detection>, DetectError>>,
    fallback: Result<Vec<Detection>, DetectError>,
    calls: u64,
    last_dimensions: Option<(u32, u32)>,
}

impl Default for FakeDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDetector {
    /// An empty detector that returns no detections until scripted responses are pushed.
    #[must_use]
    pub fn new() -> Self {
        Self {
            responses: VecDeque::new(),
            fallback: Ok(Vec::new()),
            calls: 0,
            last_dimensions: None,
        }
    }

    /// Construct a detector preloaded with an ordered sequence of scripted results.
    #[must_use]
    pub fn from_script<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<Vec<Detection>, DetectError>>,
    {
        Self {
            responses: responses.into_iter().collect(),
            fallback: Ok(Vec::new()),
            calls: 0,
            last_dimensions: None,
        }
    }

    /// Set the result returned once all scripted responses have been consumed.
    #[must_use]
    pub fn with_fallback(mut self, fallback: Result<Vec<Detection>, DetectError>) -> Self {
        self.fallback = fallback;
        self
    }

    /// Enqueue a successful detection result.
    pub fn push_detections(&mut self, detections: Vec<Detection>) {
        self.responses.push_back(Ok(detections));
    }

    /// Enqueue a detector error.
    pub fn push_error(&mut self, error: DetectError) {
        self.responses.push_back(Err(error));
    }

    /// Number of [`Detector::detect`] calls observed so far.
    #[must_use]
    pub const fn calls(&self) -> u64 {
        self.calls
    }

    /// Dimensions `(width, height)` of the most recent frame passed to [`Detector::detect`].
    #[must_use]
    pub const fn last_dimensions(&self) -> Option<(u32, u32)> {
        self.last_dimensions
    }

    /// Number of unconsumed scripted entries remaining in the queue.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.responses.len()
    }
}

impl Detector for FakeDetector {
    fn detect(&mut self, frame: &RgbFrame) -> Result<Vec<Detection>, DetectError> {
        self.calls = self.calls.saturating_add(1);
        self.last_dimensions = Some((frame.width(), frame.height()));
        self.responses
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::types::{NormalizedBox, ObjectClass};

    fn sample_person() -> Detection {
        Detection::new(
            ObjectClass::Person,
            0.85,
            NormalizedBox::new(0.1, 0.2, 0.4, 0.8).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn replays_scripted_detections_errors_and_fallback() {
        let frame = RgbFrame::new(8, 6, vec![0; 8 * 6 * 3]).unwrap();
        let person = sample_person();
        let mut detector = FakeDetector::from_script([
            Ok(vec![person]),
            Err(DetectError::Inference("timeout".into())),
        ])
        .with_fallback(Err(DetectError::Unavailable("stopped".into())));

        assert_eq!(detector.calls(), 0);
        assert_eq!(detector.last_dimensions(), None);
        assert_eq!(detector.remaining(), 2);

        assert_eq!(detector.detect(&frame), Ok(vec![person]));
        assert_eq!(detector.calls(), 1);
        assert_eq!(detector.last_dimensions(), Some((8, 6)));
        assert_eq!(detector.remaining(), 1);

        assert_eq!(
            detector.detect(&frame),
            Err(DetectError::Inference("timeout".into()))
        );
        assert_eq!(detector.remaining(), 0);

        assert_eq!(
            detector.detect(&frame),
            Err(DetectError::Unavailable("stopped".into()))
        );
        assert_eq!(detector.calls(), 3);
    }

    #[test]
    fn default_and_push_helpers_work() {
        let frame = RgbFrame::default();
        let person = sample_person();
        let mut detector = FakeDetector::default();
        assert_eq!(detector.detect(&frame), Ok(vec![]));

        detector.push_detections(vec![person]);
        detector.push_error(DetectError::InvalidFrame("bad".into()));
        assert_eq!(detector.remaining(), 2);
        assert_eq!(detector.detect(&frame), Ok(vec![person]));
        assert_eq!(
            detector.detect(&frame),
            Err(DetectError::InvalidFrame("bad".into()))
        );
        assert_eq!(detector.detect(&frame), Ok(vec![]));
        assert_eq!(detector.calls(), 4);
    }
}
