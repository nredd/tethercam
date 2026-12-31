//! ONVIF Events / `PullPoint` service (`ver10/events/wsdl`) and bounded event broker.
//!
//! This module implements an opt-in, authenticated ONVIF Events service supporting the
//! `PullPoint` subscription model consumed by Home Assistant (`python-onvif-zeep`) and other
//! standard ONVIF clients:
//!
//! - Service endpoint (`/onvif/events_service`): `GetServiceCapabilities`, `GetEventProperties`,
//!   `CreatePullPointSubscription`, `SetSynchronizationPoint`
//! - Subscription endpoint (`/onvif/events_subscription/<token>`): `PullMessages`, `Renew`,
//!   `Unsubscribe`, `SetSynchronizationPoint`
//!
//! All state is strictly bounded: at most [`MAX_SUBSCRIPTIONS`] live subscriptions, at most
//! [`MAX_EVENTS_PER_SUBSCRIPTION`] queued notifications per subscription (dropping the oldest
//! on overflow while preserving the latest transition), and at most [`MAX_CONCURRENT_PULLS`]
//! blocking `PullMessages` long-polls so concurrent event clients can never exhaust the HTTP
//! server's connection pool.
//!
//! Subscription tokens are 128-bit random hexadecimal values minted via `getrandom`, looked up
//! in constant time, and redacted from [`EventBroker`]'s `Debug` output. Calling
//! [`EventBroker::shutdown`] wakes all blocking `PullMessages` waits immediately so HTTP
//! server shutdown never stalls on a long-poll timeout.
//!
//! References:
//! - [ONVIF Core Specification, Events](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf)
//! - [ONVIF Events WSDL](https://www.onvif.org/ver10/events/wsdl/event.wsdl)
//! - [OASIS WS-BaseNotification 1.3](https://docs.oasis-open.org/wsn/wsn-ws_base_notification-1.3-spec-os.pdf)
//! - [XML Schema `duration`](https://www.w3.org/TR/xmlschema-2/#duration)

use std::collections::{BTreeSet, VecDeque};
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::detect::{DetectionEvent, EventKind, ObjectClass};

use super::auth::ct_eq;
use super::media::SOURCE_CONFIG_TOKEN;
use super::service::Context;
use super::soap::{Element, Fault, NS_EVENTS, NS_TOPICS, NS_WSA, NS_WSNT, NS_WSTOP, escape};
use super::time::{Clock, format_datetime, parse_datetime};
use super::xml::optional_child_text;

/// Path of the ONVIF Events service.
pub const EVENTS_PATH: &str = "/onvif/events_service";
/// Path prefix of `PullPoint` subscription endpoints; the 32-character hex token follows.
pub const SUBSCRIPTION_PREFIX: &str = "/onvif/events_subscription/";

/// Maximum simultaneous live `PullPoint` subscriptions.
pub const MAX_SUBSCRIPTIONS: usize = 8;
/// Maximum queued notifications per subscription before the oldest entry is dropped.
pub const MAX_EVENTS_PER_SUBSCRIPTION: usize = 64;
/// Maximum simultaneous blocking `PullMessages` long-polls.
pub const MAX_CONCURRENT_PULLS: usize = 4;

/// Minimum subscription lifetime in seconds (clamped floor).
pub const MIN_SUBSCRIPTION_TTL_SECS: u64 = 10;
/// Default subscription lifetime in seconds when omitted by the client.
pub const DEFAULT_SUBSCRIPTION_TTL_SECS: u64 = 60;
/// Maximum subscription lifetime in seconds (clamped ceiling).
pub const MAX_SUBSCRIPTION_TTL_SECS: u64 = 300;

/// Maximum `PullMessages` long-poll wait duration in seconds (clamped ceiling).
pub const MAX_PULL_TIMEOUT_SECS: u64 = 10;

/// Concrete ONVIF topic name emitted for motion state notifications.
pub const MOTION_TOPIC: &str = "tns1:RuleEngine/CellMotionDetector/Motion";

/// XML Schema namespace, declared on `GetEventPropertiesResponse` for `xs:string` / `xs:boolean`.
const NS_XSD: &str = "http://www.w3.org/2001/XMLSchema";

/// Why an `xs:duration` or termination time string was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid xs:duration")]
pub struct DurationError;

/// Parse an unsigned ASCII decimal integer with overflow checking.
fn parse_u64_digits(input: &str) -> Result<u64, DurationError> {
    if input.is_empty() {
        return Err(DurationError);
    }
    let mut value = 0_u64;
    for byte in input.bytes() {
        if !byte.is_ascii_digit() {
            return Err(DurationError);
        }
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or(DurationError)?;
    }
    Ok(value)
}

/// Parse 1 to 9 ASCII fractional-second digits into nanoseconds.
fn parse_frac_nanos(frac: &str) -> Result<u32, DurationError> {
    if frac.is_empty() || frac.len() > 9 {
        return Err(DurationError);
    }
    let mut nanos = 0_u32;
    let mut scale = 100_000_000_u32;
    for byte in frac.bytes() {
        if !byte.is_ascii_digit() {
            return Err(DurationError);
        }
        nanos += u32::from(byte - b'0') * scale;
        scale /= 10;
    }
    Ok(nanos)
}

/// Parse a non-negative ISO 8601 / XML Schema `xs:duration` string into a [`Duration`].
///
/// Accepts fixed-length components (`D`, `H`, `M`, `S` with optional 1-9 fractional second
/// digits), e.g. `PT60S`, `PT1M`, `PT1M30S`, `PT0S`, `PT5.5S`, `P0DT0H1M0S`. Rejects negative
/// values, variable-length calendar units (`Y`, calendar `M`), malformed syntax, and arithmetic
/// overflow. Total: never panics on any input.
///
/// # Errors
///
/// Returns [`DurationError`] when `input` is not a valid non-negative fixed-length `xs:duration`.
pub fn parse_xs_duration(input: &str) -> Result<Duration, DurationError> {
    let rest = input.strip_prefix('P').ok_or(DurationError)?;
    if rest.is_empty() {
        return Err(DurationError);
    }
    let (date_part, time_part) = match rest.split_once('T') {
        Some((date, time)) => {
            if time.is_empty() {
                return Err(DurationError);
            }
            (date, Some(time))
        }
        None => (rest, None),
    };

    let mut total_secs = 0_u64;
    let mut nanos = 0_u32;

    if !date_part.is_empty() {
        let days_str = date_part.strip_suffix('D').ok_or(DurationError)?;
        let days = parse_u64_digits(days_str)?;
        total_secs = days.checked_mul(86_400).ok_or(DurationError)?;
    }

    if let Some(mut time) = time_part {
        if let Some((hours_str, after_h)) = time.split_once('H') {
            let hours = parse_u64_digits(hours_str)?;
            let secs = hours.checked_mul(3_600).ok_or(DurationError)?;
            total_secs = total_secs.checked_add(secs).ok_or(DurationError)?;
            time = after_h;
        }
        if let Some((mins_str, after_m)) = time.split_once('M') {
            let mins = parse_u64_digits(mins_str)?;
            let secs = mins.checked_mul(60).ok_or(DurationError)?;
            total_secs = total_secs.checked_add(secs).ok_or(DurationError)?;
            time = after_m;
        }
        if !time.is_empty() {
            let secs_str = time.strip_suffix('S').ok_or(DurationError)?;
            let whole_str = match secs_str.split_once('.') {
                Some((whole, frac)) => {
                    nanos = parse_frac_nanos(frac)?;
                    whole
                }
                None => secs_str,
            };
            let secs = parse_u64_digits(whole_str)?;
            total_secs = total_secs.checked_add(secs).ok_or(DurationError)?;
        }
    }

    Ok(Duration::new(total_secs, nanos))
}

fn clamp_ttl_secs(secs: u64) -> u64 {
    secs.clamp(MIN_SUBSCRIPTION_TTL_SECS, MAX_SUBSCRIPTION_TTL_SECS)
}

/// Parse an optional `wsnt:AbsoluteOrRelativeTimeType` (`xs:duration` or `xs:dateTime`)
/// into a clamped TTL in seconds (`MIN_SUBSCRIPTION_TTL_SECS..=MAX_SUBSCRIPTION_TTL_SECS`).
fn parse_termination_ttl(raw: &str, now_unix: i64) -> Result<u64, DurationError> {
    if raw.starts_with('P') {
        let duration = parse_xs_duration(raw)?;
        Ok(clamp_ttl_secs(duration.as_secs()))
    } else {
        let target = parse_datetime(raw).map_err(|_| DurationError)?;
        if target < now_unix {
            return Err(DurationError);
        }
        let secs = u64::try_from(target.saturating_sub(now_unix)).unwrap_or(u64::MAX);
        Ok(clamp_ttl_secs(secs))
    }
}

/// Parse a positive `MessageLimit` integer, clamping valid values to
/// `1..=MAX_EVENTS_PER_SUBSCRIPTION`. Total: never panics on any input.
pub(crate) fn parse_message_limit(raw: &str) -> Option<usize> {
    let value = parse_u64_digits(raw).ok()?;
    if value == 0 {
        return None;
    }
    let clamped = value.min(MAX_EVENTS_PER_SUBSCRIPTION as u64);
    Some(usize::try_from(clamped).unwrap_or(MAX_EVENTS_PER_SUBSCRIPTION))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Parse a 32-character lowercase hexadecimal subscription token into 16 raw bytes.
///
/// Total: never panics on any input.
pub(crate) fn parse_subscription_token(raw: &str) -> Option<[u8; 16]> {
    let bytes = raw.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0_u8; 16];
    let (pairs, _) = bytes.as_chunks::<2>();
    for (slot, &[hi_b, lo_b]) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn format_token_hex(token: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in token {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PropertyOperation {
    Initialized,
    Changed,
}

impl PropertyOperation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Initialized => "Initialized",
            Self::Changed => "Changed",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MotionNotification {
    utc_secs: i64,
    operation: PropertyOperation,
    is_motion: bool,
}

struct PullPoint {
    subscription_token: [u8; 16],
    expires_at_unix: i64,
    queue: VecDeque<MotionNotification>,
}

impl PullPoint {
    fn push(&mut self, notification: MotionNotification, dropped: &AtomicU64) {
        if self.queue.len() >= MAX_EVENTS_PER_SUBSCRIPTION {
            let _ = self.queue.pop_front();
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.queue.push_back(notification);
    }

    fn drain(&mut self, limit: usize) -> Vec<MotionNotification> {
        let count = self.queue.len().min(limit);
        self.queue.drain(..count).collect()
    }

    fn pull(&mut self, now_unix: i64, limit: usize) -> PullResult {
        PullResult {
            current_time: now_unix,
            termination_time: self.expires_at_unix,
            messages: self.drain(limit),
        }
    }
}

struct BrokerState {
    subscriptions: Vec<PullPoint>,
    manual_motion: bool,
    active_classes: BTreeSet<ObjectClass>,
    shutting_down: bool,
}

impl BrokerState {
    fn is_motion_active(&self) -> bool {
        self.manual_motion || !self.active_classes.is_empty()
    }

    fn evict_expired(&mut self, now_unix: i64) -> bool {
        let before = self.subscriptions.len();
        self.subscriptions
            .retain(|sub| sub.expires_at_unix > now_unix);
        self.subscriptions.len() != before
    }

    /// Constant-time linear scan across at most [`MAX_SUBSCRIPTIONS`] entries.
    fn find_mut(&mut self, token: &[u8; 16]) -> Option<&mut PullPoint> {
        let mut found = None;
        for sub in &mut self.subscriptions {
            if ct_eq(&sub.subscription_token, token) {
                found = Some(sub);
            }
        }
        found
    }
}

struct PullGuard<'a>(&'a AtomicUsize);

impl Drop for PullGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PullResult {
    current_time: i64,
    termination_time: i64,
    messages: Vec<MotionNotification>,
}

struct BrokerInner {
    clock: Arc<dyn Clock>,
    entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
    state: Mutex<BrokerState>,
    notify: Condvar,
    active_pulls: AtomicUsize,
    dropped_events: AtomicU64,
}

/// Thread-safe, bounded ONVIF `PullPoint` event broker shared between event producers and
/// [`super::service::OnvifService`].
///
/// Cloning an [`EventBroker`] returns a handle to the same underlying broker state. `Debug`
/// output reports summary counts only and never includes subscription tokens.
#[derive(Clone)]
pub struct EventBroker(Arc<BrokerInner>);

impl fmt::Debug for EventBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock_state();
        f.debug_struct("EventBroker")
            .field("active_subscriptions", &state.subscriptions.len())
            .field("motion_active", &state.is_motion_active())
            .field("shutting_down", &state.shutting_down)
            .field("active_pulls", &self.active_pulls())
            .field("dropped_events", &self.dropped_events())
            .finish()
    }
}

impl EventBroker {
    /// Construct a new [`EventBroker`] using `clock` for subscription expiry and notification
    /// timestamps.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self::with_entropy(clock, getrandom::fill)
    }

    fn with_entropy(
        clock: Arc<dyn Clock>, entropy: fn(&mut [u8]) -> Result<(), getrandom::Error>,
    ) -> Self {
        Self(Arc::new(BrokerInner {
            clock,
            entropy,
            state: Mutex::new(BrokerState {
                subscriptions: Vec::new(),
                manual_motion: false,
                active_classes: BTreeSet::new(),
                shutting_down: false,
            }),
            notify: Condvar::new(),
            active_pulls: AtomicUsize::new(0),
            dropped_events: AtomicU64::new(0),
        }))
    }

    fn lock_state(&self) -> MutexGuard<'_, BrokerState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn evict_expired(&self, state: &mut BrokerState, now_unix: i64) {
        if state.evict_expired(now_unix) {
            self.0.notify.notify_all();
        }
    }

    fn push_motion_locked(&self, state: &mut BrokerState, utc_unix_secs: i64, now_unix: i64) {
        let is_motion = state.is_motion_active();
        self.evict_expired(state, now_unix);
        let notification = MotionNotification {
            utc_secs: utc_unix_secs,
            operation: PropertyOperation::Changed,
            is_motion,
        };
        for sub in &mut state.subscriptions {
            sub.push(notification, &self.0.dropped_events);
        }
    }

    /// Publish a motion state notification (`IsMotion = true|false`) at `utc_unix_secs`
    /// to every live subscription and wake any waiting `PullMessages` callers.
    pub fn publish_motion(&self, is_motion: bool, utc_unix_secs: i64) {
        let now_unix = self.0.clock.now_unix();
        {
            let mut state = self.lock_state();
            state.manual_motion = is_motion;
            if !is_motion {
                state.active_classes.clear();
            }
            self.push_motion_locked(&mut state, utc_unix_secs, now_unix);
        }
        self.0.notify.notify_all();
    }

    /// Map a local [`DetectionEvent`] onto an ONVIF motion notification and publish it.
    ///
    /// Tracks active detection classes alongside manual motion state so overlapping detections or
    /// an active [`Self::publish_motion`] override keep `IsMotion=true` until cleared:
    /// [`EventKind::Start`] and [`EventKind::Update`] record the class as active
    /// (`IsMotion=true`); [`EventKind::End`] removes the class and publishes `IsMotion=true` while
    /// manual motion or another class remains active, or `IsMotion=false` once none remain;
    /// [`EventKind::Unavailable`] clears both manual motion and all active classes
    /// (`IsMotion=false`).
    pub fn publish_detection_event(&self, event: &DetectionEvent) {
        let now_unix = self.0.clock.now_unix();
        let utc_secs = event.event_utc_ms.div_euclid(1_000);
        {
            let mut state = self.lock_state();
            match event.kind {
                EventKind::Start | EventKind::Update => {
                    state.active_classes.insert(event.class);
                }
                EventKind::End { .. } => {
                    state.active_classes.remove(&event.class);
                }
                EventKind::Unavailable => {
                    state.active_classes.clear();
                    state.manual_motion = false;
                }
            }
            self.push_motion_locked(&mut state, utc_secs, now_unix);
        }
        self.0.notify.notify_all();
    }

    /// Mark the camera as unavailable, clearing active motion to `false` and notifying
    /// subscribers if motion was currently active.
    pub fn set_camera_unavailable(&self) {
        let now_unix = self.0.clock.now_unix();
        let notify = {
            let mut state = self.lock_state();
            let was_active = state.is_motion_active();
            state.active_classes.clear();
            state.manual_motion = false;
            if was_active {
                self.push_motion_locked(&mut state, now_unix, now_unix);
                true
            } else {
                self.evict_expired(&mut state, now_unix);
                false
            }
        };
        if notify {
            self.0.notify.notify_all();
        }
    }

    /// Signal shutdown and immediately wake every blocked `PullMessages` wait. Idempotent.
    pub fn shutdown(&self) {
        {
            let mut state = self.lock_state();
            state.shutting_down = true;
        }
        self.0.notify.notify_all();
    }

    /// Whether [`EventBroker::shutdown`] has been called.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.lock_state().shutting_down
    }

    /// Current tracked motion state (`IsMotion`).
    #[must_use]
    pub fn motion_active(&self) -> bool {
        self.lock_state().is_motion_active()
    }

    /// Number of currently live (non-expired) subscriptions.
    #[must_use]
    pub fn active_subscriptions(&self) -> usize {
        let now_unix = self.0.clock.now_unix();
        let mut state = self.lock_state();
        self.evict_expired(&mut state, now_unix);
        state.subscriptions.len()
    }

    /// Number of currently blocked `PullMessages` long-polls.
    #[must_use]
    pub fn active_pulls(&self) -> usize {
        self.0.active_pulls.load(Ordering::Acquire)
    }

    /// Total notifications dropped across all subscriptions due to per-subscription queue
    /// overflow.
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.0.dropped_events.load(Ordering::Relaxed)
    }

    fn create_subscription(&self, ttl_secs: u64) -> Result<(String, i64, i64), Fault> {
        let now_unix = self.0.clock.now_unix();
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(Fault::internal());
        }
        self.evict_expired(&mut state, now_unix);
        if state.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            return Err(Fault::receiver(
                &["ter:Action", "ter:MaxPullPoints"],
                "Maximum number of pull point subscriptions reached",
            ));
        }
        let mut token = [0_u8; 16];
        (self.0.entropy)(&mut token).map_err(|_| Fault::internal())?;
        let expires_at_unix = now_unix.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
        let mut queue = VecDeque::with_capacity(1);
        queue.push_back(MotionNotification {
            utc_secs: now_unix,
            operation: PropertyOperation::Initialized,
            is_motion: state.is_motion_active(),
        });
        state.subscriptions.push(PullPoint {
            subscription_token: token,
            expires_at_unix,
            queue,
        });
        Ok((format_token_hex(&token), now_unix, expires_at_unix))
    }

    fn renew(&self, token: &[u8; 16], ttl_secs: u64) -> Result<(i64, i64), Fault> {
        let now_unix = self.0.clock.now_unix();
        let expires_at_unix = {
            let mut state = self.lock_state();
            self.evict_expired(&mut state, now_unix);
            let sub = state.find_mut(token).ok_or_else(no_subscription_fault)?;
            let expires_at_unix =
                now_unix.saturating_add(i64::try_from(ttl_secs).unwrap_or(i64::MAX));
            sub.expires_at_unix = expires_at_unix;
            expires_at_unix
        };
        self.0.notify.notify_all();
        Ok((now_unix, expires_at_unix))
    }

    fn unsubscribe(&self, token: &[u8; 16]) -> Result<(), Fault> {
        let now_unix = self.0.clock.now_unix();
        let removed = {
            let mut state = self.lock_state();
            self.evict_expired(&mut state, now_unix);
            let before = state.subscriptions.len();
            state
                .subscriptions
                .retain(|sub| !ct_eq(&sub.subscription_token, token));
            state.subscriptions.len() != before
        };
        if !removed {
            return Err(no_subscription_fault());
        }
        self.0.notify.notify_all();
        Ok(())
    }

    fn set_synchronization_point_all(&self) {
        let now_unix = self.0.clock.now_unix();
        {
            let mut state = self.lock_state();
            self.evict_expired(&mut state, now_unix);
            let notification = MotionNotification {
                utc_secs: now_unix,
                operation: PropertyOperation::Initialized,
                is_motion: state.is_motion_active(),
            };
            for sub in &mut state.subscriptions {
                sub.push(notification, &self.0.dropped_events);
            }
        }
        self.0.notify.notify_all();
    }

    fn set_synchronization_point(&self, token: &[u8; 16]) -> Result<(), Fault> {
        let now_unix = self.0.clock.now_unix();
        {
            let mut state = self.lock_state();
            self.evict_expired(&mut state, now_unix);
            let notification = MotionNotification {
                utc_secs: now_unix,
                operation: PropertyOperation::Initialized,
                is_motion: state.is_motion_active(),
            };
            let sub = state.find_mut(token).ok_or_else(no_subscription_fault)?;
            sub.push(notification, &self.0.dropped_events);
        }
        self.0.notify.notify_all();
        Ok(())
    }

    fn pull_messages(
        &self, token: &[u8; 16], timeout: Duration, limit: usize,
    ) -> Result<PullResult, Fault> {
        let mut state = self.lock_state();
        let mut now_unix = self.0.clock.now_unix();
        self.evict_expired(&mut state, now_unix);
        let shutting_down = state.shutting_down;
        let sub = state.find_mut(token).ok_or_else(no_subscription_fault)?;
        if !sub.queue.is_empty() || shutting_down || timeout.is_zero() {
            return Ok(sub.pull(now_unix, limit));
        }

        if self.0.active_pulls.load(Ordering::Acquire) >= MAX_CONCURRENT_PULLS {
            return Ok(sub.pull(now_unix, 0));
        }
        let mut sub_expires = sub.expires_at_unix;
        self.0.active_pulls.fetch_add(1, Ordering::AcqRel);
        let _pull_guard = PullGuard(&self.0.active_pulls);

        let now_mono = Instant::now();
        let deadline = now_mono.checked_add(timeout).unwrap_or(now_mono);
        loop {
            let ttl_left = Duration::from_secs(
                u64::try_from(sub_expires.saturating_sub(now_unix)).unwrap_or(0),
            );
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(ttl_left);
            let (next_state, _) = self
                .0
                .notify
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next_state;
            now_unix = self.0.clock.now_unix();
            self.evict_expired(&mut state, now_unix);
            let shutting_down = state.shutting_down;
            let sub = state.find_mut(token).ok_or_else(no_subscription_fault)?;
            if !sub.queue.is_empty() || shutting_down || Instant::now() >= deadline {
                return Ok(sub.pull(now_unix, limit));
            }
            sub_expires = sub.expires_at_unix;
        }
    }
}

fn no_subscription_fault() -> Fault {
    Fault::invalid_arg(
        "ter:NoSubscription",
        "Subscription does not exist or has expired",
    )
}

/// Events service `<tev:Capabilities>` XML element, shared between `GetServices` and
/// `GetServiceCapabilities`.
pub(crate) fn capabilities_xml() -> &'static str {
    r#"<tev:Capabilities xmlns:tev="http://www.onvif.org/ver10/events/wsdl" WSSubscriptionPolicySupport="false" WSPullPointSupport="true" WSPausableSubscriptionManagerInterfaceSupport="false" MaxNotificationProducers="1" MaxPullPoints="8" PersistentNotificationStorage="false"/>"#
}

/// Answer an operation on `/onvif/events_service` with the inner XML of the response body.
pub(crate) fn handle_service(
    op: &Element, ctx: &Context<'_>, broker: &EventBroker,
) -> Result<String, Fault> {
    if op.namespace.as_deref() != Some(NS_EVENTS) {
        return Err(Fault::action_not_supported());
    }
    match op.name.as_str() {
        "GetServiceCapabilities" => Ok(format!(
            r#"<tev:GetServiceCapabilitiesResponse xmlns:tev="{NS_EVENTS}">{}</tev:GetServiceCapabilitiesResponse>"#,
            capabilities_xml()
        )),
        "GetEventProperties" => Ok(event_properties_xml()),
        "CreatePullPointSubscription" => create_pull_point_subscription(op, ctx, broker),
        "SetSynchronizationPoint" => {
            broker.set_synchronization_point_all();
            Ok(format!(
                r#"<tev:SetSynchronizationPointResponse xmlns:tev="{NS_EVENTS}"/>"#
            ))
        }
        _ => Err(Fault::action_not_supported()),
    }
}

/// Answer an operation on `/onvif/events_subscription/<token>` with the inner XML of the
/// response body.
pub(crate) fn handle_subscription(
    raw_token: &str, op: &Element, ctx: &Context<'_>, broker: &EventBroker,
) -> Result<String, Fault> {
    let token = parse_subscription_token(raw_token).ok_or_else(no_subscription_fault)?;
    match (op.namespace.as_deref(), op.name.as_str()) {
        (Some(NS_EVENTS), "PullMessages") => pull_messages(op, &token, broker),
        (Some(NS_EVENTS), "SetSynchronizationPoint") => {
            broker.set_synchronization_point(&token)?;
            Ok(format!(
                r#"<tev:SetSynchronizationPointResponse xmlns:tev="{NS_EVENTS}"/>"#
            ))
        }
        (Some(NS_WSNT), "Renew") => renew(op, &token, ctx, broker),
        (Some(NS_WSNT), "Unsubscribe") => {
            broker.unsubscribe(&token)?;
            Ok(format!(
                r#"<wsnt:UnsubscribeResponse xmlns:wsnt="{NS_WSNT}"/>"#
            ))
        }
        _ => Err(Fault::action_not_supported()),
    }
}

fn event_properties_xml() -> String {
    format!(
        concat!(
            r#"<tev:GetEventPropertiesResponse xmlns:tev="{tev}" xmlns:wsnt="{wsnt}" "#,
            r#"xmlns:wstop="{wstop}" xmlns:tns1="{topics}" xmlns:xs="{xsd}">"#,
            "<tev:TopicNamespaceLocation>http://www.onvif.org/onvif/ver10/topics/topicns.xml</tev:TopicNamespaceLocation>",
            "<wsnt:FixedTopicSet>true</wsnt:FixedTopicSet>",
            "<wstop:TopicSet><tns1:RuleEngine><CellMotionDetector>",
            r#"<Motion wstop:topic="true"><tt:MessageDescription IsProperty="true">"#,
            "<tt:Source>",
            r#"<tt:SimpleItemDescription Name="VideoSourceConfigurationToken" Type="tt:ReferenceToken"/>"#,
            r#"<tt:SimpleItemDescription Name="VideoAnalyticsConfigurationToken" Type="tt:ReferenceToken"/>"#,
            r#"<tt:SimpleItemDescription Name="Rule" Type="xs:string"/>"#,
            "</tt:Source>",
            "<tt:Data>",
            r#"<tt:SimpleItemDescription Name="IsMotion" Type="xs:boolean"/>"#,
            "</tt:Data>",
            "</tt:MessageDescription></Motion>",
            "</CellMotionDetector></tns1:RuleEngine></wstop:TopicSet>",
            "<wsnt:TopicExpressionDialect>http://www.onvif.org/ver10/tev/topicExpression/ConcreteSet</wsnt:TopicExpressionDialect>",
            "<wsnt:TopicExpressionDialect>http://docs.oasis-open.org/wsn/t-1/TopicExpression/Concrete</wsnt:TopicExpressionDialect>",
            "<tev:MessageContentFilterDialect>http://www.onvif.org/ver10/tev/messageContentFilter/ItemFilter</tev:MessageContentFilterDialect>",
            "<tev:MessageContentSchemaLocation>http://www.onvif.org/onvif/ver10/schema/onvif.xsd</tev:MessageContentSchemaLocation>",
            "</tev:GetEventPropertiesResponse>"
        ),
        tev = NS_EVENTS,
        wsnt = NS_WSNT,
        wstop = NS_WSTOP,
        topics = NS_TOPICS,
        xsd = NS_XSD,
    )
}

fn create_pull_point_subscription(
    op: &Element, ctx: &Context<'_>, broker: &EventBroker,
) -> Result<String, Fault> {
    let ttl_secs = match optional_child_text(op, "InitialTerminationTime") {
        Some(raw) => parse_termination_ttl(raw, ctx.now)
            .map_err(|_| Fault::invalid_arg("ter:InvalidArgs", "Invalid InitialTerminationTime"))?,
        None => DEFAULT_SUBSCRIPTION_TTL_SECS,
    };
    let (token_hex, current_time, termination_time) = broker.create_subscription(ttl_secs)?;
    let url = format!("http://{}{SUBSCRIPTION_PREFIX}{token_hex}", ctx.local);
    Ok(format!(
        concat!(
            r#"<tev:CreatePullPointSubscriptionResponse xmlns:tev="{tev}" xmlns:wsnt="{wsnt}" xmlns:wsa="{wsa}">"#,
            "<tev:SubscriptionReference><wsa:Address>{addr}</wsa:Address></tev:SubscriptionReference>",
            "<wsnt:CurrentTime>{current}</wsnt:CurrentTime>",
            "<wsnt:TerminationTime>{term}</wsnt:TerminationTime>",
            "</tev:CreatePullPointSubscriptionResponse>"
        ),
        tev = NS_EVENTS,
        wsnt = NS_WSNT,
        wsa = NS_WSA,
        addr = escape(&url),
        current = format_datetime(current_time),
        term = format_datetime(termination_time),
    ))
}

fn renew(
    op: &Element, token: &[u8; 16], ctx: &Context<'_>, broker: &EventBroker,
) -> Result<String, Fault> {
    let ttl_secs = match optional_child_text(op, "TerminationTime") {
        Some(raw) => parse_termination_ttl(raw, ctx.now)
            .map_err(|_| Fault::invalid_arg("ter:InvalidArgs", "Invalid TerminationTime"))?,
        None => DEFAULT_SUBSCRIPTION_TTL_SECS,
    };
    let (current_time, termination_time) = broker.renew(token, ttl_secs)?;
    Ok(format!(
        concat!(
            r#"<wsnt:RenewResponse xmlns:wsnt="{wsnt}">"#,
            "<wsnt:TerminationTime>{term}</wsnt:TerminationTime>",
            "<wsnt:CurrentTime>{current}</wsnt:CurrentTime>",
            "</wsnt:RenewResponse>"
        ),
        wsnt = NS_WSNT,
        term = format_datetime(termination_time),
        current = format_datetime(current_time),
    ))
}

fn pull_messages(op: &Element, token: &[u8; 16], broker: &EventBroker) -> Result<String, Fault> {
    let timeout = match optional_child_text(op, "Timeout") {
        Some(raw) => parse_xs_duration(raw)
            .map_err(|_| Fault::invalid_arg("ter:InvalidArgs", "Invalid PullMessages timeout"))?
            .min(Duration::from_secs(MAX_PULL_TIMEOUT_SECS)),
        None => Duration::ZERO,
    };
    let limit = match optional_child_text(op, "MessageLimit") {
        Some(raw) => parse_message_limit(raw)
            .ok_or_else(|| Fault::invalid_arg("ter:InvalidArgs", "Invalid MessageLimit"))?,
        None => MAX_EVENTS_PER_SUBSCRIPTION,
    };
    let pulled = broker.pull_messages(token, timeout, limit)?;
    let mut messages_xml = String::new();
    for msg in &pulled.messages {
        let _ = write!(
            messages_xml,
            concat!(
                "<wsnt:NotificationMessage>",
                r#"<wsnt:Topic Dialect="http://www.onvif.org/ver10/tev/topicExpression/ConcreteSet">{topic}</wsnt:Topic>"#,
                "<wsnt:Message>",
                r#"<tt:Message UtcTime="{utc}" PropertyOperation="{op}">"#,
                "<tt:Source>",
                r#"<tt:SimpleItem Name="VideoSourceConfigurationToken" Value="{source_config}"/>"#,
                r#"<tt:SimpleItem Name="VideoAnalyticsConfigurationToken" Value="analytics_0"/>"#,
                r#"<tt:SimpleItem Name="Rule" Value="MotionDetector"/>"#,
                "</tt:Source>",
                "<tt:Data>",
                r#"<tt:SimpleItem Name="IsMotion" Value="{is_motion}"/>"#,
                "</tt:Data>",
                "</tt:Message>",
                "</wsnt:Message>",
                "</wsnt:NotificationMessage>"
            ),
            topic = MOTION_TOPIC,
            source_config = SOURCE_CONFIG_TOKEN,
            utc = format_datetime(msg.utc_secs),
            op = msg.operation.as_str(),
            is_motion = msg.is_motion,
        );
    }
    Ok(format!(
        concat!(
            r#"<tev:PullMessagesResponse xmlns:tev="{tev}" xmlns:wsnt="{wsnt}" xmlns:tns1="{topics}">"#,
            "<tev:CurrentTime>{current}</tev:CurrentTime>",
            "<tev:TerminationTime>{term}</tev:TerminationTime>",
            "{messages}",
            "</tev:PullMessagesResponse>"
        ),
        tev = NS_EVENTS,
        wsnt = NS_WSNT,
        topics = NS_TOPICS,
        current = format_datetime(pulled.current_time),
        term = format_datetime(pulled.termination_time),
        messages = messages_xml,
    ))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::detect::EndReason;
    use crate::onvif::model::example_model;
    use crate::onvif::soap::{Envelope, NS_SOAP12, NS_XSI, SoapLimits, envelope};
    use crate::onvif::time::ManualClock;

    const NOW: i64 = 1_750_000_000;

    fn make_op(ns: Option<&str>, name: &str, args: &[(&str, &str)]) -> Element {
        Element {
            namespace: ns.map(str::to_owned),
            name: name.to_owned(),
            text: String::new(),
            attributes: Vec::new(),
            children: args
                .iter()
                .map(|(child_name, text)| Element {
                    namespace: None,
                    name: (*child_name).to_owned(),
                    text: (*text).to_owned(),
                    attributes: Vec::new(),
                    children: Vec::new(),
                    xsi_nil: false,
                })
                .collect(),
            xsi_nil: false,
        }
    }

    fn make_ctx(model: &crate::onvif::model::DeviceModel, now: i64) -> Context<'_> {
        Context {
            model,
            local: "192.0.2.10:8080".parse().unwrap(),
            now,
            snapshot: false,
            events: true,
            ptz: None,
            imaging: None,
            authenticated: true,
            network_interface: None,
        }
    }

    fn fuzz_events_soap(bytes: &[u8], broker: &EventBroker, ctx: &Context<'_>) {
        if let Ok(env) = Envelope::parse(bytes, &SoapLimits::default()) {
            let _ = handle_service(&env.operation, ctx, broker);
            let _ = handle_subscription(
                "0123456789abcdef0123456789abcdef",
                &env.operation,
                ctx,
                broker,
            );
        }
    }

    fn extract_token(create_xml: &str) -> String {
        let env = Envelope::parse(envelope(create_xml).as_bytes(), &SoapLimits::default()).unwrap();
        let addr = env
            .operation
            .child("SubscriptionReference")
            .unwrap()
            .child_text("Address")
            .unwrap();
        addr.strip_prefix("http://192.0.2.10:8080/onvif/events_subscription/")
            .unwrap()
            .to_owned()
    }

    #[test]
    fn parse_xs_duration_accepts_valid_forms_and_rejects_invalid() {
        for (input, expected) in [
            ("PT0S", Duration::ZERO),
            ("PT60S", Duration::from_secs(60)),
            ("PT1M", Duration::from_secs(60)),
            ("PT1M30S", Duration::from_secs(90)),
            ("PT2H", Duration::from_secs(7_200)),
            ("PT5.5S", Duration::from_millis(5_500)),
            ("PT0.000000001S", Duration::from_nanos(1)),
            ("P0DT0H1M0S", Duration::from_secs(60)),
            ("P1D", Duration::from_hours(24)),
            (
                "P1DT2H3M4.25S",
                Duration::new(86_400 + 7_200 + 180 + 4, 250_000_000),
            ),
        ] {
            assert_eq!(parse_xs_duration(input), Ok(expected), "{input}");
        }

        for bad in [
            "",
            "P",
            "PT",
            "P1DT",
            "-PT10S",
            "PT-10S",
            "60S",
            "P1Y",
            "P1M",
            "PD",
            "P1D2D",
            "P1D1H",
            "P1000000000000000D",
            "PT1H2H",
            "PT1M2M",
            "PT1S1M",
            "PT1.5M",
            "PT.5S",
            "PT5.S",
            "PT5.1234567890S",
            "PT5.12aS",
            "PT1X",
            "PTH",
            "PTaH",
            "PTaS",
            "PT18446744073709551616S",
            "PT99999999999999999H",
            "P1DT18446744073709551615S",
            "PT1H18446744073709551615S",
            "PT1M18446744073709551615S",
            "PT999999999999999999M",
            "PT18446744073709551615H",
            "P213503982334601DT86400S",
            "P1DT5124095576030431H",
            "P1DT307445734561825860M",
        ] {
            assert_eq!(parse_xs_duration(bad), Err(DurationError), "{bad}");
        }
        assert_eq!(DurationError.to_string(), "invalid xs:duration");
    }

    #[test]
    fn termination_time_and_message_limit_and_token_parsing() {
        assert_eq!(
            parse_termination_ttl("PT1S", NOW),
            Ok(MIN_SUBSCRIPTION_TTL_SECS)
        );
        assert_eq!(parse_termination_ttl("PT120S", NOW), Ok(120));
        assert_eq!(
            parse_termination_ttl("PT999S", NOW),
            Ok(MAX_SUBSCRIPTION_TTL_SECS)
        );
        assert_eq!(parse_termination_ttl("PTbad", NOW), Err(DurationError));
        assert_eq!(
            parse_termination_ttl(&format_datetime(NOW + 45), NOW),
            Ok(45)
        );
        assert_eq!(
            parse_termination_ttl(&format_datetime(NOW + 2), NOW),
            Ok(MIN_SUBSCRIPTION_TTL_SECS)
        );
        assert_eq!(
            parse_termination_ttl(&format_datetime(NOW + 900), NOW),
            Ok(MAX_SUBSCRIPTION_TTL_SECS)
        );
        assert_eq!(
            parse_termination_ttl(&format_datetime(NOW - 1), NOW),
            Err(DurationError)
        );
        assert_eq!(parse_termination_ttl("not-a-date", NOW), Err(DurationError));

        assert_eq!(parse_message_limit("1"), Some(1));
        assert_eq!(
            parse_message_limit("100"),
            Some(MAX_EVENTS_PER_SUBSCRIPTION)
        );
        assert_eq!(parse_message_limit("0"), None);
        assert_eq!(parse_message_limit("-1"), None);
        assert_eq!(parse_message_limit(""), None);

        let token = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let hex = format_token_hex(&token);
        assert_eq!(parse_subscription_token(&hex), Some(token));
        assert_eq!(parse_subscription_token("short"), None);
        assert_eq!(
            parse_subscription_token("0123456789abcdefABCDEF0123456789"),
            None
        );
        assert_eq!(
            parse_subscription_token("0123456789abcdef0123456789abcdez"),
            None
        );
        assert_eq!(
            parse_subscription_token("z123456789abcdef0123456789abcdef"),
            None
        );
    }

    #[test]
    fn service_capabilities_properties_and_detection_mapping() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let model = example_model();
        let ctx = make_ctx(&model, NOW);

        assert!(!broker.motion_active());
        assert!(!broker.is_shutting_down());
        assert_eq!(broker.active_subscriptions(), 0);
        assert_eq!(broker.active_pulls(), 0);
        assert_eq!(broker.dropped_events(), 0);

        let caps = handle_service(
            &make_op(Some(NS_EVENTS), "GetServiceCapabilities", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(caps.contains("WSPullPointSupport=\"true\""));
        assert!(caps.contains("MaxPullPoints=\"8\""));
        Envelope::parse(envelope(&caps).as_bytes(), &SoapLimits::default()).unwrap();

        let props = handle_service(
            &make_op(Some(NS_EVENTS), "GetEventProperties", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(props.contains("tns1:RuleEngine"));
        assert!(props.contains("Name=\"IsMotion\""));
        Envelope::parse(envelope(&props).as_bytes(), &SoapLimits::default()).unwrap();

        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        assert_eq!(broker.active_subscriptions(), 1);
        let debug = format!("{broker:?}");
        assert!(!debug.contains(&token));
        assert!(debug.contains("active_subscriptions: 1"));

        // Initial pull receives the `Initialized` IsMotion=false notification immediately.
        let initial = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(initial.contains("PropertyOperation=\"Initialized\""));
        assert!(
            initial
                .contains(r#"Name="VideoSourceConfigurationToken" Value="video_source_config_0""#)
        );
        assert!(initial.contains("Name=\"IsMotion\" Value=\"false\""));
        Envelope::parse(envelope(&initial).as_bytes(), &SoapLimits::default()).unwrap();

        let sample_event = |kind, utc_ms| DetectionEvent {
            event_id: "run-1".to_owned(),
            session_gen: 1,
            frame_seq: Some(1),
            class: ObjectClass::Person,
            kind,
            confidence: 0.9,
            peak_confidence: 0.9,
            bbox: None,
            started_utc_ms: utc_ms,
            event_utc_ms: utc_ms,
        };
        broker.publish_detection_event(&sample_event(EventKind::Start, (NOW + 1) * 1_000));
        assert!(broker.motion_active());
        broker.publish_detection_event(&sample_event(EventKind::Update, (NOW + 2) * 1_000));
        broker.publish_detection_event(&sample_event(
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
            (NOW + 3) * 1_000,
        ));
        assert!(!broker.motion_active());
        broker.publish_detection_event(&sample_event(EventKind::Unavailable, (NOW + 4) * 1_000));

        let batch = handle_subscription(
            &token,
            &make_op(
                Some(NS_EVENTS),
                "PullMessages",
                &[("Timeout", "PT0S"), ("MessageLimit", "2")],
            ),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(batch.matches("<wsnt:NotificationMessage>").count(), 2);
        assert!(batch.contains("PropertyOperation=\"Changed\""));
        assert!(batch.contains("Name=\"IsMotion\" Value=\"true\""));

        let rest = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("MessageLimit", "10")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(rest.matches("<wsnt:NotificationMessage>").count(), 2);
        assert!(rest.contains("Name=\"IsMotion\" Value=\"false\""));
    }

    #[test]
    fn overlapping_detection_classes_preserve_motion_until_last_ends_or_unavailable() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let model = example_model();
        let ctx = make_ctx(&model, NOW);
        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        let _ = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();

        let ev = |class, kind, utc_secs| DetectionEvent {
            event_id: "overlap-1".to_owned(),
            session_gen: 1,
            frame_seq: Some(1),
            class,
            kind,
            confidence: 0.9,
            peak_confidence: 0.9,
            bbox: None,
            started_utc_ms: utc_secs * 1_000,
            event_utc_ms: utc_secs * 1_000,
        };

        broker.publish_detection_event(&ev(ObjectClass::Vehicle, EventKind::Start, NOW + 1));
        assert!(broker.motion_active());
        broker.publish_detection_event(&ev(ObjectClass::Person, EventKind::Start, NOW + 2));
        assert!(broker.motion_active());
        // Vehicle ending while Person is still active keeps IsMotion=true.
        broker.publish_detection_event(&ev(
            ObjectClass::Vehicle,
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
            NOW + 3,
        ));
        assert!(broker.motion_active());

        let active_batch = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("MessageLimit", "10")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(
            active_batch
                .matches(r#"Name="IsMotion" Value="true""#)
                .count(),
            3
        );
        assert!(!active_batch.contains(r#"Name="IsMotion" Value="false""#));

        // Ending the last active class transitions IsMotion to false.
        broker.publish_detection_event(&ev(
            ObjectClass::Person,
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
            NOW + 4,
        ));
        assert!(!broker.motion_active());
        // Idempotent End on an already-empty active set stays false.
        broker.publish_detection_event(&ev(
            ObjectClass::Vehicle,
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
            NOW + 5,
        ));
        assert!(!broker.motion_active());

        let ended_batch = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("MessageLimit", "10")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(
            ended_batch
                .matches(r#"Name="IsMotion" Value="false""#)
                .count(),
            2
        );
        assert!(!ended_batch.contains(r#"Name="IsMotion" Value="true""#));

        // Unavailable clears multiple active classes at once.
        broker.publish_detection_event(&ev(ObjectClass::Vehicle, EventKind::Start, NOW + 6));
        broker.publish_detection_event(&ev(ObjectClass::Person, EventKind::Start, NOW + 7));
        assert!(broker.motion_active());
        broker.publish_detection_event(&ev(ObjectClass::Person, EventKind::Unavailable, NOW + 8));
        assert!(!broker.motion_active());
        // Subsequent End after Unavailable stays false (set was cleared).
        broker.publish_detection_event(&ev(
            ObjectClass::Vehicle,
            EventKind::End {
                reason: EndReason::Shutdown,
            },
            NOW + 9,
        ));
        assert!(!broker.motion_active());
    }

    #[test]
    fn manual_motion_survives_detection_end_until_cleared_or_unavailable() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let model = example_model();
        let ctx = make_ctx(&model, NOW);
        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        let _ = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();

        let person_event = |kind, utc_secs| DetectionEvent {
            event_id: "manual-mix-1".to_owned(),
            session_gen: 1,
            frame_seq: Some(1),
            class: ObjectClass::Person,
            kind,
            confidence: 0.9,
            peak_confidence: 0.9,
            bbox: None,
            started_utc_ms: utc_secs * 1_000,
            event_utc_ms: utc_secs * 1_000,
        };

        // Manual motion active + Person Start + Person End must keep IsMotion=true.
        broker.publish_motion(true, NOW + 1);
        assert!(broker.motion_active());
        broker.publish_detection_event(&person_event(EventKind::Start, NOW + 2));
        assert!(broker.motion_active());
        broker.publish_detection_event(&person_event(
            EventKind::End {
                reason: EndReason::IdleTimeout,
            },
            NOW + 3,
        ));
        assert!(broker.motion_active());

        let active_batch = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("MessageLimit", "10")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(
            active_batch
                .matches(r#"Name="IsMotion" Value="true""#)
                .count(),
            3
        );
        assert!(!active_batch.contains(r#"Name="IsMotion" Value="false""#));

        // Explicit manual clear transitions IsMotion to false.
        broker.publish_motion(false, NOW + 4);
        assert!(!broker.motion_active());
        let cleared_batch = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("MessageLimit", "10")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(
            cleared_batch
                .matches(r#"Name="IsMotion" Value="false""#)
                .count(),
            1
        );

        // Detection Unavailable clears manual_motion so later End stays false.
        broker.publish_motion(true, NOW + 5);
        assert!(broker.motion_active());
        broker.publish_detection_event(&person_event(EventKind::Unavailable, NOW + 6));
        assert!(!broker.motion_active());
        broker.publish_detection_event(&person_event(
            EventKind::End {
                reason: EndReason::Shutdown,
            },
            NOW + 7,
        ));
        assert!(!broker.motion_active());

        // set_camera_unavailable also clears manual_motion.
        broker.publish_motion(true, NOW + 8);
        assert!(broker.motion_active());
        broker.set_camera_unavailable();
        assert!(!broker.motion_active());
        broker.publish_detection_event(&person_event(
            EventKind::End {
                reason: EndReason::Shutdown,
            },
            NOW + 9,
        ));
        assert!(!broker.motion_active());
    }

    #[test]
    fn camera_unavailable_clears_active_motion_only() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let model = example_model();
        let ctx = make_ctx(&model, NOW);
        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        let _ = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();

        broker.set_camera_unavailable();
        let empty = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[("Timeout", "PT0S")]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(empty.matches("<wsnt:NotificationMessage>").count(), 0);

        broker.publish_motion(true, NOW + 5);
        assert!(broker.motion_active());
        broker.set_camera_unavailable();
        assert!(!broker.motion_active());
        let cleared = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(cleared.matches("<wsnt:NotificationMessage>").count(), 2);
    }

    #[test]
    fn renew_sync_point_and_unsubscribe_lifecycle() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let model = example_model();
        let ctx = make_ctx(&model, NOW);
        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        let _ = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();

        clock.advance(20);
        let ctx_later = make_ctx(&model, NOW + 20);
        let renewed = handle_subscription(
            &token,
            &make_op(Some(NS_WSNT), "Renew", &[("TerminationTime", "PT120S")]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert!(renewed.contains(&format_datetime(NOW + 140)));
        Envelope::parse(envelope(&renewed).as_bytes(), &SoapLimits::default()).unwrap();

        let renewed_default = handle_subscription(
            &token,
            &make_op(Some(NS_WSNT), "Renew", &[]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert!(renewed_default.contains(&format_datetime(NOW + 80)));

        let sync_all = handle_service(
            &make_op(Some(NS_EVENTS), "SetSynchronizationPoint", &[]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert!(sync_all.contains("SetSynchronizationPointResponse"));
        let sync_one = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "SetSynchronizationPoint", &[]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert!(sync_one.contains("SetSynchronizationPointResponse"));
        let synced = handle_subscription(
            &token,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert_eq!(
            synced.matches("PropertyOperation=\"Initialized\"").count(),
            2
        );

        let unsub = handle_subscription(
            &token,
            &make_op(Some(NS_WSNT), "Unsubscribe", &[]),
            &ctx_later,
            &broker,
        )
        .unwrap();
        assert!(unsub.contains("UnsubscribeResponse"));
        assert_eq!(broker.active_subscriptions(), 0);
        assert!(
            handle_subscription(
                &token,
                &make_op(Some(NS_EVENTS), "PullMessages", &[]),
                &ctx_later,
                &broker,
            )
            .is_err()
        );
        assert!(
            handle_subscription(
                &token,
                &make_op(Some(NS_WSNT), "Unsubscribe", &[]),
                &ctx_later,
                &broker,
            )
            .is_err()
        );
    }

    #[test]
    fn empty_and_nil_termination_time_fall_back_to_default_ttl() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let model = example_model();
        let ctx = make_ctx(&model, NOW);
        let expected_term = format_datetime(NOW + 60);
        let parse_op = |body: &str| {
            let xml = format!(
                r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tev="{NS_EVENTS}" xmlns:wsnt="{NS_WSNT}" xmlns:xsi="{NS_XSI}"><s:Body>{body}</s:Body></s:Envelope>"#
            );
            Envelope::parse(xml.as_bytes(), &SoapLimits::default())
                .unwrap()
                .operation
        };

        let created_empty = handle_service(
            &parse_op(
                "<tev:CreatePullPointSubscription><tev:InitialTerminationTime/></tev:CreatePullPointSubscription>",
            ),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(created_empty.contains(&expected_term));
        let token = extract_token(&created_empty);

        let created_nil = handle_service(
            &parse_op(
                r#"<tev:CreatePullPointSubscription><tev:InitialTerminationTime xsi:nil="1">ignored-when-nil</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#,
            ),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(created_nil.contains(&expected_term));

        let renewed_empty = handle_subscription(
            &token,
            &parse_op("<wsnt:Renew><wsnt:TerminationTime>   </wsnt:TerminationTime></wsnt:Renew>"),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(renewed_empty.contains(&expected_term));

        let renewed_nil = handle_subscription(
            &token,
            &parse_op(
                r#"<wsnt:Renew><wsnt:TerminationTime xsi:nil="true">ignored-when-nil</wsnt:TerminationTime></wsnt:Renew>"#,
            ),
            &ctx,
            &broker,
        )
        .unwrap();
        assert!(renewed_nil.contains(&expected_term));

        // Unprefixed nil="true" and foreign foo:nil="1" are not xsi:nil and remain rejected.
        for bad in [
            r#"<tev:CreatePullPointSubscription><tev:InitialTerminationTime nil="true">bad</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#,
            r#"<tev:CreatePullPointSubscription xmlns:foo="urn:other"><tev:InitialTerminationTime foo:nil="1">bad</tev:InitialTerminationTime></tev:CreatePullPointSubscription>"#,
        ] {
            assert!(
                handle_service(&parse_op(bad), &ctx, &broker).is_err(),
                "{bad}"
            );
        }

        // PullMessages Timeout and MessageLimit accept empty, whitespace, and xsi:nil as defaults.
        for pull_body in [
            "<tev:PullMessages><tev:Timeout/><tev:MessageLimit/></tev:PullMessages>",
            "<tev:PullMessages><tev:Timeout>   </tev:Timeout><tev:MessageLimit>   </tev:MessageLimit></tev:PullMessages>",
            r#"<tev:PullMessages><tev:Timeout xsi:nil="true">bad</tev:Timeout><tev:MessageLimit xsi:nil="1">0</tev:MessageLimit></tev:PullMessages>"#,
        ] {
            let pulled = handle_subscription(&token, &parse_op(pull_body), &ctx, &broker).unwrap();
            assert!(pulled.contains("PullMessagesResponse"), "{pull_body}");
        }
        for bad_pull in [
            r#"<tev:PullMessages><tev:Timeout xsi:nil="false">bad</tev:Timeout></tev:PullMessages>"#,
            r#"<tev:PullMessages><tev:Timeout nil="true">bad</tev:Timeout></tev:PullMessages>"#,
            r#"<tev:PullMessages xmlns:foo="urn:other"><tev:MessageLimit foo:nil="1">0</tev:MessageLimit></tev:PullMessages>"#,
            r#"<tev:PullMessages><tev:MessageLimit xsi:nil="false">0</tev:MessageLimit></tev:PullMessages>"#,
        ] {
            assert!(
                handle_subscription(&token, &parse_op(bad_pull), &ctx, &broker).is_err(),
                "{bad_pull}"
            );
        }
    }

    #[test]
    fn service_and_subscription_argument_errors() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let model = example_model();
        let ctx = make_ctx(&model, NOW);

        assert!(handle_service(&make_op(None, "GetEventProperties", &[]), &ctx, &broker).is_err());
        assert!(
            handle_service(&make_op(Some(NS_EVENTS), "UnknownOp", &[]), &ctx, &broker).is_err()
        );
        assert!(
            handle_service(
                &make_op(
                    Some(NS_EVENTS),
                    "CreatePullPointSubscription",
                    &[("InitialTerminationTime", "bad")],
                ),
                &ctx,
                &broker,
            )
            .is_err()
        );
        assert!(
            handle_subscription(
                "not-hex",
                &make_op(Some(NS_EVENTS), "PullMessages", &[]),
                &ctx,
                &broker,
            )
            .is_err()
        );

        let created = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        let token = extract_token(&created);
        for (ns, name, args) in [
            (NS_EVENTS, "PullMessages", [("Timeout", "bad")].as_slice()),
            (
                NS_EVENTS,
                "PullMessages",
                [("MessageLimit", "0")].as_slice(),
            ),
            (NS_WSNT, "Renew", [("TerminationTime", "bad")].as_slice()),
            (NS_EVENTS, "UnknownSubOp", [].as_slice()),
        ] {
            assert!(
                handle_subscription(&token, &make_op(Some(ns), name, args), &ctx, &broker).is_err(),
                "{name}"
            );
        }

        let failing = EventBroker::with_entropy(clock, |_| Err(getrandom::Error::UNEXPECTED));
        let err = failing
            .create_subscription(DEFAULT_SUBSCRIPTION_TTL_SECS)
            .unwrap_err();
        assert_eq!(err.http_status(), 500);
    }

    #[test]
    fn bounded_subscriptions_eviction_and_queue_overflow() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock.clone());
        let model = example_model();
        let ctx = make_ctx(&model, NOW);

        let mut tokens = Vec::new();
        for _ in 0..MAX_SUBSCRIPTIONS {
            let xml = handle_service(
                &make_op(
                    Some(NS_EVENTS),
                    "CreatePullPointSubscription",
                    &[("InitialTerminationTime", "PT15S")],
                ),
                &ctx,
                &broker,
            )
            .unwrap();
            tokens.push(extract_token(&xml));
        }
        let full = handle_service(
            &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
            &ctx,
            &broker,
        )
        .unwrap_err();
        assert_eq!(full.subcodes, vec!["ter:Action", "ter:MaxPullPoints"]);

        let first = tokens.first().unwrap().clone();
        for i in 0..70 {
            broker.publish_motion(i % 2 == 0, NOW + i64::from(i));
        }
        assert!(broker.dropped_events() > 0);
        let drained = handle_subscription(
            &first,
            &make_op(Some(NS_EVENTS), "PullMessages", &[]),
            &ctx,
            &broker,
        )
        .unwrap();
        assert_eq!(
            drained.matches("<wsnt:NotificationMessage>").count(),
            MAX_EVENTS_PER_SUBSCRIPTION
        );

        clock.advance(20);
        let ctx_expired = make_ctx(&model, NOW + 20);
        assert!(
            handle_subscription(
                &first,
                &make_op(Some(NS_EVENTS), "SetSynchronizationPoint", &[]),
                &ctx_expired,
                &broker,
            )
            .is_err()
        );
        assert!(
            handle_subscription(
                &first,
                &make_op(Some(NS_WSNT), "Renew", &[]),
                &ctx_expired,
                &broker,
            )
            .is_err()
        );
        assert!(
            handle_service(
                &make_op(Some(NS_EVENTS), "CreatePullPointSubscription", &[]),
                &ctx_expired,
                &broker,
            )
            .is_ok()
        );
        assert_eq!(broker.active_subscriptions(), 1);
    }

    #[test]
    fn pull_timeout_and_shutdown_reject_new_subscriptions() {
        let clock = Arc::new(ManualClock::new(NOW));
        let broker = EventBroker::new(clock);
        let (tok_hex, _, _) = broker.create_subscription(60).unwrap();
        let tok = parse_subscription_token(&tok_hex).unwrap();
        assert_eq!(
            broker
                .pull_messages(&tok, Duration::ZERO, 10)
                .unwrap()
                .messages
                .len(),
            1
        );

        let timed_out = broker
            .pull_messages(&tok, Duration::from_millis(25), 10)
            .unwrap();
        assert!(timed_out.messages.is_empty());
        assert_eq!(broker.active_pulls(), 0);

        broker.shutdown();
        assert!(broker.is_shutting_down());
        assert!(broker.create_subscription(60).is_err());
        assert!(
            broker
                .pull_messages(&tok, Duration::from_secs(10), 10)
                .unwrap()
                .messages
                .is_empty()
        );
    }

    proptest! {
        #[test]
        fn duration_parser_never_panics(s in ".*") {
            let _ = parse_xs_duration(&s);
        }

        #[test]
        fn termination_and_limit_and_token_parsers_never_panic(s in ".*") {
            let _ = parse_termination_ttl(&s, NOW);
            let _ = parse_message_limit(&s);
            let _ = parse_subscription_token(&s);
        }

        #[test]
        fn events_soap_handling_never_panics(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            arg in "[A-Za-z0-9:._+-]{0,32}",
        ) {
            let broker = EventBroker::new(Arc::new(ManualClock::new(NOW)));
            let model = example_model();
            let ctx = make_ctx(&model, NOW);
            fuzz_events_soap(&bytes, &broker, &ctx);
            let xml = envelope(&format!(
                r#"<tev:PullMessages xmlns:tev="{NS_EVENTS}"><tev:Timeout>{arg}</tev:Timeout><tev:MessageLimit>{arg}</tev:MessageLimit></tev:PullMessages>"#
            ));
            fuzz_events_soap(xml.as_bytes(), &broker, &ctx);
        }
    }
}
