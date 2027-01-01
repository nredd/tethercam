//! Shared multi-endpoint WS-Discovery dispatcher over one UDP socket set and rate limiter.
//!
//! Multiple cameras in one process share UDP `3702` without `SO_REUSEPORT` load-balancing probes
//! across sockets or multiplying reflected amplification by the number of cameras. Every
//! validated datagram spends one token from the single shared `GlobalLimiter` before parsing
//! (covering the first emitted reply), and every additional reply emitted for the same `Probe`
//! spends one more token from that same bucket. Sustained reflected traffic across all `N`
//! endpoints and all sources therefore remains bounded by
//! [`Limits::max_reflected_bytes_per_second`].
//!
//! References:
//! - [WS-Discovery 1.1](http://docs.oasis-open.org/ws-dd/discovery/1.1/os/wsdd-discovery-1.1-spec-os.html)
//! - [ONVIF Core Specification](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf),
//!   section 7 "Discovery"

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::{
    Admission, Announcement, Clock, Config, ConfigError, Dropped, Entropy, Error, Interface,
    Limits, MAX_INTERFACES, MAX_PACKET, MAX_PENDING, MAX_RETRY, Outgoing, POLL, Stats, Watch,
    advertisable, arrival_interface_in, build_announcement, build_reply, cap_interfaces,
    clamp_limits, next_sequence, request_matches, same_interfaces, settle_interfaces, xaddr_for,
};

use super::message::{Dialect, Target};
use super::net::Transport;

/// Maximum camera endpoints served by one shared [`Dispatcher`].
pub const MAX_ENDPOINTS: usize = 64;

const STATE_DORMANT: u8 = 0;
const STATE_ACTIVE: u8 = 1;
const STATE_STOPPED: u8 = 2;

/// Why a [`DispatcherConfig`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DispatcherError {
    /// No camera endpoints were registered.
    #[error("at least one discovery endpoint is required")]
    NoEndpoints,
    /// More than [`MAX_ENDPOINTS`] endpoints were registered.
    #[error("at most {MAX_ENDPOINTS} discovery endpoints are supported")]
    TooManyEndpoints,
    /// Two endpoints share the same `urn:uuid:` endpoint reference (case-insensitive).
    #[error("duplicate endpoint reference '{0}'")]
    DuplicateEndpoint(String),
    /// An endpoint description or combined interface set failed validation.
    #[error(transparent)]
    Config(#[from] ConfigError),
}

/// Lock-free single-owner lifecycle handle held by one camera slot sharing a [`Dispatcher`].
///
/// Endpoints start dormant (silent on probes and announcements) until [`Self::activate`] runs
/// after the camera produces its first frame. Calling [`Self::deactivate`] or dropping the handle
/// marks the endpoint stopped so the dispatcher emits `Bye` only for that endpoint and releases
/// its watch and exclusive interfaces without disturbing sibling cameras.
pub struct EndpointHandle {
    state: Arc<AtomicU8>,
}

impl EndpointHandle {
    fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(STATE_DORMANT)),
        }
    }

    #[cfg(test)]
    pub(crate) fn state_handle(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.state)
    }

    /// Announce this endpoint with `Hello` and begin answering matching requests.
    ///
    /// Idempotent. Has no effect after [`Self::deactivate`] has been called.
    pub fn activate(&self) {
        let _ = self.state.compare_exchange(
            STATE_DORMANT,
            STATE_ACTIVE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Mark this endpoint stopped so the dispatcher drops its pending replies, emits `Bye`, and
    /// releases its watch and exclusive interfaces.
    ///
    /// Idempotent. Dropping the handle calls this automatically.
    pub fn deactivate(&self) {
        self.state.store(STATE_STOPPED, Ordering::Release);
    }

    fn load(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }
}

impl Drop for EndpointHandle {
    fn drop(&mut self) {
        self.deactivate();
    }
}

impl fmt::Debug for EndpointHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.load() {
            STATE_DORMANT => "dormant",
            STATE_ACTIVE => "active",
            _ => "stopped",
        };
        f.debug_struct("EndpointHandle")
            .field("state", &state)
            .finish()
    }
}

/// Validated configuration for a shared multi-endpoint [`Dispatcher`].
#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    endpoints: Vec<Config>,
    interfaces: Vec<Interface>,
    limits: Limits,
}

impl DispatcherConfig {
    /// Validate all endpoints up front and compute their shared interface union.
    ///
    /// Scopes and service paths are validated earlier when each [`Config`] is constructed. This
    /// rejects empty lists, more than [`MAX_ENDPOINTS`] endpoints, duplicate `urn:uuid:` endpoint
    /// references, worst-case descriptions exceeding [`super::MAX_REPLY`] (including
    /// [`Config::idle`] endpoints using a maximum-length IPv6 literal), and combined interface
    /// unions exceeding the 8-interface limit (`ConfigError::TooManyInterfaces`).
    ///
    /// # Errors
    /// Returns [`DispatcherError`] on any invalid or conflicting endpoint configuration.
    pub fn new(endpoints: Vec<Config>) -> Result<Self, DispatcherError> {
        if endpoints.is_empty() {
            return Err(DispatcherError::NoEndpoints);
        }
        if endpoints.len() > MAX_ENDPOINTS {
            return Err(DispatcherError::TooManyEndpoints);
        }
        let mut seen = BTreeSet::new();
        let mut union = Vec::new();
        for config in &endpoints {
            let id = config.endpoint.as_str();
            if !seen.insert(id) {
                return Err(DispatcherError::DuplicateEndpoint(id.to_owned()));
            }
            config.check_worst_case_size()?;
            for &interface in &config.interfaces {
                if !union.contains(&interface) {
                    union.push(interface);
                }
            }
        }
        let interfaces = advertisable(union);
        if interfaces.len() > MAX_INTERFACES {
            return Err(DispatcherError::Config(ConfigError::TooManyInterfaces));
        }
        Ok(Self {
            endpoints,
            interfaces,
            limits: Limits::default(),
        })
    }

    /// Build a validated single-endpoint configuration preserving `config`'s rate limits.
    #[must_use]
    pub(crate) fn single(config: Config) -> Self {
        let interfaces = config.interfaces.clone();
        let limits = config.limits;
        Self {
            endpoints: vec![config],
            interfaces,
            limits,
        }
    }

    /// Replace the shared rate limits, clamped to exact representable bounds.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = clamp_limits(limits);
        self
    }

    /// The shared rate limits in force, after clamping.
    #[must_use]
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    /// The shared interface union served by the transport, in socket order.
    #[must_use]
    pub fn interfaces(&self) -> &[Interface] {
        &self.interfaces
    }

    /// Settle on the shared interfaces that actually bound on `transport`.
    #[must_use]
    pub fn serving<T: Transport>(mut self, transport: &mut T, usable: Vec<bool>) -> Self {
        self.interfaces = settle_interfaces(self.interfaces, transport, usable);
        self
    }
}

#[derive(Debug)]
struct EndpointState {
    config: Config,
    active: bool,
    announced: bool,
    stopped: bool,
    message_number: u32,
}

impl EndpointState {
    fn new(config: Config, active: bool) -> Self {
        Self {
            config,
            active,
            announced: false,
            stopped: false,
            message_number: 0,
        }
    }

    fn next_sequence(&mut self) -> super::AppSequence {
        next_sequence(self.config.instance_id, &mut self.message_number)
    }

    fn target<'a>(&'a self, xaddr: &'a str) -> Target<'a> {
        Target {
            endpoint: self.config.endpoint.as_str(),
            scopes: &self.config.scopes,
            xaddr,
            metadata_version: self.config.metadata_version,
        }
    }
}

#[derive(Debug)]
struct WatchState {
    watch: Option<Watch>,
    last_wanted: Vec<Interface>,
    next_poll: Instant,
}

impl WatchState {
    fn new(config: &Config, now: Instant) -> Self {
        let watch = config.watch.clone();
        let next_poll = now + watch.as_ref().map_or(Duration::ZERO, |w| w.0.every);
        Self {
            watch,
            last_wanted: config.interfaces.clone(),
            next_poll,
        }
    }

    fn clear(&mut self) {
        self.watch = None;
        self.last_wanted.clear();
    }
}

fn clear_stopped(ep: &mut EndpointState, ws: &mut WatchState) {
    ep.stopped = true;
    ep.config.interfaces.clear();
    ws.clear();
}

fn served_entries(shared: &[Interface], ep: &EndpointState) -> Vec<(usize, Interface)> {
    advertisable(
        ep.config
            .interfaces
            .iter()
            .copied()
            .filter(|i| shared.contains(i))
            .collect(),
    )
    .into_iter()
    .filter_map(|iface| {
        shared
            .iter()
            .position(|s| *s == iface)
            .map(|transport_idx| (transport_idx, iface))
    })
    .collect()
}

fn should_skip_announcement(chosen: Interface, skip: &[Interface]) -> bool {
    skip.contains(&chosen) || matches!(chosen.addr, IpAddr::V6(a) if a.is_unicast_link_local())
}

#[derive(Debug, PartialEq, Eq)]
struct TaggedReply {
    endpoint: usize,
    iface: Interface,
    xaddr: String,
    out: Outgoing,
}

/// Pure sans-I/O protocol core matching requests across multiple registered endpoints with one
/// shared de-duplication window and one shared global/per-source rate limiter.
pub(super) struct MultiEngine<E> {
    interfaces: Vec<Interface>,
    entropy: E,
    admission: Admission,
    endpoints: Vec<EndpointState>,
    next_endpoint: usize,
}

impl<E> fmt::Debug for MultiEngine<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiEngine")
            .field("interfaces_len", &self.interfaces.len())
            .field("endpoints_len", &self.endpoints.len())
            .field("next_endpoint", &self.next_endpoint)
            .field("admission", &self.admission)
            .finish_non_exhaustive()
    }
}

impl<E: Entropy> MultiEngine<E> {
    /// Create a multi-endpoint engine with every endpoint initially dormant.
    #[must_use]
    fn new(config: DispatcherConfig, entropy: E) -> Self {
        Self::with_active(config, entropy, false)
    }

    /// Create a single-endpoint engine with that endpoint immediately active.
    #[must_use]
    pub(super) fn single(config: Config, entropy: E) -> Self {
        Self::with_active(DispatcherConfig::single(config), entropy, true)
    }

    fn with_active(config: DispatcherConfig, entropy: E, active: bool) -> Self {
        let admission = Admission::new(config.limits);
        let endpoints = config
            .endpoints
            .into_iter()
            .map(|ep| EndpointState::new(ep, active))
            .collect();
        Self {
            interfaces: config.interfaces,
            entropy,
            admission,
            endpoints,
            next_endpoint: 0,
        }
    }

    #[cfg(test)]
    fn set_active(&mut self, index: usize, active: bool) -> bool {
        let Some(ep) = self.endpoints.get_mut(index) else {
            return false;
        };
        ep.active = active;
        true
    }

    #[cfg(test)]
    fn handle(
        &mut self, now: Instant, source: SocketAddr, data: &[u8],
    ) -> Result<Vec<Outgoing>, Dropped> {
        self.handle_tagged(now, source, data, usize::MAX)
            .map(|(first, rest)| {
                std::iter::once(first)
                    .chain(rest)
                    .map(|entry| entry.out)
                    .collect()
            })
    }

    pub(super) fn handle_single(
        &mut self, now: Instant, source: SocketAddr, data: &[u8],
    ) -> Result<Outgoing, Dropped> {
        self.handle_tagged(now, source, data, 1)
            .map(|(first, _)| first.out)
    }

    fn handle_tagged(
        &mut self, now: Instant, source: SocketAddr, data: &[u8], max_replies: usize,
    ) -> Result<(TaggedReply, Vec<TaggedReply>), Dropped> {
        let admitted = self.admission.admit(&self.interfaces, now, source, data)?;
        if max_replies == 0 {
            self.admission.forget_replied(&admitted.replied);
            return Err(Dropped::RateLimited);
        }

        let count = self.endpoints.len();
        let split = self.next_endpoint.min(count);
        let (head, tail) = self.endpoints.split_at_mut(split);
        let mut first: Option<TaggedReply> = None;
        let mut rest: Vec<TaggedReply> = Vec::new();
        let mut last_emitted = 0;
        for (idx, ep) in (split..)
            .zip(tail.iter_mut())
            .chain((0..split).zip(head.iter_mut()))
        {
            if !ep.active {
                continue;
            }
            let entries = served_entries(&self.interfaces, ep);
            let served: Vec<Interface> = entries.iter().map(|(_, i)| *i).collect();
            let Some(&(transport_idx, chosen)) =
                arrival_interface_in(&served, source).and_then(|i| entries.get(i))
            else {
                continue;
            };
            if !request_matches(
                &admitted.request,
                ep.config.endpoint.as_str(),
                &ep.config.scopes,
            ) {
                continue;
            }
            // The first emitted reply uses the global token already spent before parsing; every
            // additional reply spends one more token so reflection never multiplies by `N`.
            if first.is_some()
                && (rest.len() >= max_replies.saturating_sub(1)
                    || !self.admission.allow_global(now))
            {
                break;
            }
            let xaddr = xaddr_for(&served, &chosen, &ep.config.service);
            let seq = ep.next_sequence();
            let target = ep.target(&xaddr);
            let payload = build_reply(&admitted.request, &mut self.entropy, seq, &target);
            let due = super::delayed(now, &mut self.entropy);
            let reply = TaggedReply {
                endpoint: idx,
                iface: chosen,
                xaddr,
                out: Outgoing {
                    due,
                    dest: source,
                    interface: transport_idx,
                    payload,
                    replied: None,
                },
            };
            if first.is_none() {
                first = Some(reply);
            } else {
                rest.push(reply);
            }
            last_emitted = idx;
        }
        let Some(mut first) = first else {
            return Err(Dropped::NoMatch);
        };
        self.next_endpoint = (last_emitted + 1).checked_rem(count).unwrap_or(0);
        // Attach rollback metadata only when exactly one reply was emitted, so a send failure on
        // one camera cannot wipe `dedup` and make another camera re-send its reply.
        if rest.is_empty() {
            first.out.replied = Some(admitted.replied);
        }
        Ok((first, rest))
    }

    fn served_snapshot(&self) -> Vec<Vec<(usize, Interface, String)>> {
        self.endpoints
            .iter()
            .map(|ep| {
                let entries = served_entries(&self.interfaces, ep);
                let served: Vec<Interface> = entries.iter().map(|(_, i)| *i).collect();
                entries
                    .iter()
                    .map(|(transport_idx, iface)| {
                        (
                            *transport_idx,
                            *iface,
                            xaddr_for(&served, iface, &ep.config.service),
                        )
                    })
                    .collect()
            })
            .collect()
    }

    pub(super) fn announce_single(&mut self, now: Instant, hello: bool) -> Vec<Outgoing> {
        self.announce_endpoint(0, now, hello, &[])
            .into_iter()
            .map(|t| t.out)
            .collect()
    }

    fn announce_endpoint(
        &mut self, index: usize, now: Instant, hello: bool, skip: &[Interface],
    ) -> Vec<TaggedReply> {
        let Some(ep) = self.endpoints.get_mut(index) else {
            return Vec::new();
        };
        let entries = served_entries(&self.interfaces, ep);
        let served: Vec<Interface> = entries.iter().map(|(_, i)| *i).collect();
        let mut out = Vec::new();
        for (transport_idx, chosen) in entries {
            if should_skip_announcement(chosen, skip) {
                continue;
            }
            let xaddr = xaddr_for(&served, &chosen, &ep.config.service);
            for dialect in Dialect::ALL {
                let seq = ep.next_sequence();
                let target = ep.target(&xaddr);
                out.push(TaggedReply {
                    endpoint: index,
                    iface: chosen,
                    xaddr: xaddr.clone(),
                    out: build_announcement(
                        &Announcement {
                            dialect,
                            hello,
                            seq,
                            target: &target,
                            dest: chosen.group(),
                            interface: transport_idx,
                            now,
                        },
                        &mut self.entropy,
                    ),
                });
            }
        }
        out
    }

    pub(super) fn forget(&mut self, out: &Outgoing) {
        self.admission.forget(out);
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn arrival_interface(&self, source: SocketAddr) -> Option<usize> {
        arrival_interface_in(&self.interfaces, source)
    }
}

/// Drives multiple camera endpoints over one shared [`Transport`] with per-endpoint activation handles.
///
/// `Debug` omits the transport, receive buffer, and queued payloads without requiring `Debug` on
/// `T`, `E`, or `C`.
pub struct Dispatcher<T, E, C> {
    engine: MultiEngine<E>,
    states: Vec<Arc<AtomicU8>>,
    watches: Vec<WatchState>,
    transport: T,
    clock: C,
    pending: Vec<TaggedReply>,
    buf: Vec<u8>,
    stats: Stats,
    desired: Vec<Interface>,
    base_retry_every: Duration,
    unbound: bool,
    dirty_union: bool,
    retry_at: Instant,
    retry_every: Duration,
}

impl<T, E, C> fmt::Debug for Dispatcher<T, E, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dispatcher")
            .field("endpoints", &self.states.len())
            .field("pending", &self.pending.len())
            .field("buf_cap", &self.buf.capacity())
            .field("stats", &self.stats)
            .field("desired_interfaces", &self.desired.len())
            .field("unbound", &self.unbound)
            .finish_non_exhaustive()
    }
}

impl<T: Transport, E: Entropy, C: Clock> Dispatcher<T, E, C> {
    /// Assemble a shared dispatcher and return one dormant [`EndpointHandle`] per registered
    /// endpoint (in the same order as `config`).
    #[must_use]
    pub fn new(
        config: DispatcherConfig, entropy: E, transport: T, clock: C,
    ) -> (Self, Vec<EndpointHandle>) {
        let now = clock.now();
        let settled = config.interfaces.clone();
        let base_retry_every = config
            .endpoints
            .iter()
            .filter_map(|c| c.watch.as_ref().map(|w| w.0.every))
            .min()
            .unwrap_or(Duration::ZERO);
        let watches: Vec<_> = config
            .endpoints
            .iter()
            .map(|c| WatchState::new(c, now))
            .collect();
        let handles: Vec<_> = (0..config.endpoints.len())
            .map(|_| EndpointHandle::new())
            .collect();
        let states: Vec<_> = handles.iter().map(|h| Arc::clone(&h.state)).collect();
        let engine = MultiEngine::new(config, entropy);
        let mut dispatcher = Self {
            engine,
            states,
            watches,
            transport,
            clock,
            pending: Vec::new(),
            buf: vec![0; MAX_PACKET + 1],
            stats: Stats::default(),
            desired: settled.clone(),
            base_retry_every,
            unbound: false,
            dirty_union: false,
            retry_at: now + base_retry_every,
            retry_every: base_retry_every,
        };
        // If `DispatcherConfig::serving` masked out startup interfaces from the union, mark them
        // unbound and back off immediately so `poll_watch` retries at `base, 2*base, 4*base`.
        let unmasked = dispatcher.union_capped(&[]);
        if !same_interfaces(&unmasked, &settled) {
            dispatcher.desired = unmasked;
            dispatcher.unbound = true;
            dispatcher.back_off(now);
        }
        (dispatcher, handles)
    }

    pub(super) fn enable_without_hello(&mut self) {
        for ep in &mut self.engine.endpoints {
            ep.active = true;
            ep.announced = false;
        }
    }

    #[cfg(test)]
    pub(super) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    #[cfg(test)]
    pub(super) fn retry_every(&self) -> Duration {
        self.retry_every
    }

    fn union_capped(&self, preferred: &[Interface]) -> Vec<Interface> {
        let mut union = Vec::new();
        for ep in &self.engine.endpoints {
            if ep.stopped {
                continue;
            }
            for &interface in &ep.config.interfaces {
                if !union.contains(&interface) {
                    union.push(interface);
                }
            }
        }
        cap_interfaces(advertisable(union), preferred)
    }

    /// Counters since creation.
    #[must_use]
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    /// The shared interfaces currently served in socket order.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn interfaces(&self) -> &[Interface] {
        &self.engine.interfaces
    }

    /// Reconcile endpoint lifecycle states against their handles, queueing `Hello` for newly
    /// active endpoints, immediately sending `Bye` for newly stopped ones, and releasing watches
    /// and exclusive interfaces of stopped endpoints.
    fn reconcile_endpoints(&mut self, now: Instant) {
        let mut activate = Vec::new();
        let mut stop = Vec::new();
        for (idx, ((state, ep), ws)) in self
            .states
            .iter()
            .zip(&mut self.engine.endpoints)
            .zip(&mut self.watches)
            .enumerate()
        {
            match (state.load(Ordering::Acquire), ep.active) {
                (STATE_ACTIVE, false) => {
                    ep.active = true;
                    ep.announced = true;
                    activate.push(idx);
                }
                (STATE_STOPPED, true) => {
                    ep.active = false;
                    stop.push(idx);
                }
                (STATE_STOPPED, false) if !ep.stopped => {
                    clear_stopped(ep, ws);
                    self.dirty_union = true;
                }
                _ => {}
            }
        }
        for idx in activate {
            let hellos = self.engine.announce_endpoint(idx, now, true, &[]);
            self.pending.extend(hellos);
        }
        for idx in &stop {
            self.discard_endpoint_pending(*idx);
            for entry in self.engine.announce_endpoint(*idx, now, false, &[]) {
                self.send(&entry.out);
            }
        }
        if !stop.is_empty() {
            for (idx, (ep, ws)) in self
                .engine
                .endpoints
                .iter_mut()
                .zip(&mut self.watches)
                .enumerate()
            {
                if stop.contains(&idx) {
                    clear_stopped(ep, ws);
                }
            }
            self.dirty_union = true;
        }
    }

    /// Reconcile any endpoints activated before [`Self::run`] and warn if no shared interface is
    /// currently bound.
    pub fn start(&mut self) {
        if self.engine.interfaces.is_empty() {
            log::warn!("No usable network interface for discovery yet; waiting for one");
        }
        let now = self.clock.now();
        self.reconcile_endpoints(now);
        let to_announce: Vec<usize> = self
            .engine
            .endpoints
            .iter_mut()
            .enumerate()
            .filter_map(|(idx, ep)| {
                if ep.active && !ep.announced {
                    ep.announced = true;
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();
        for idx in to_announce {
            let hellos = self.engine.announce_endpoint(idx, now, true, &[]);
            self.pending.extend(hellos);
        }
    }

    /// Wait up to `max_wait` for one datagram (less if a queued message falls due sooner),
    /// reconcile endpoint activations/stops, handle any datagram, and flush due sends.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if receiving fails. Send failures are counted in [`Stats`], not
    /// fatal.
    pub fn step(&mut self, max_wait: Duration) -> Result<(), Error> {
        let before = self.clock.now();
        self.reconcile_endpoints(before);
        let wait = self
            .pending
            .iter()
            .map(|p| p.out.due.saturating_duration_since(before))
            .min()
            .map_or(max_wait, |d| d.min(max_wait));
        let received = self.transport.recv(&mut self.buf, wait)?;
        let now = self.clock.now();
        self.reconcile_endpoints(now);
        if let Some(datagram) = received {
            self.stats.received += 1;
            let data = self.buf.get(..datagram.len).unwrap_or_default();
            let space = MAX_PENDING.saturating_sub(self.pending.len());
            match self.engine.handle_tagged(now, datagram.source, data, space) {
                Ok((first, rest)) => self.pending.extend(std::iter::once(first).chain(rest)),
                Err(_) => self.stats.dropped += 1,
            }
        }
        self.flush_due(now);
        Ok(())
    }

    /// Discard pending messages and send `Bye` immediately for every currently active endpoint.
    pub fn shutdown(&mut self) {
        self.discard_pending();
        let now = self.clock.now();
        let active: Vec<usize> = self
            .engine
            .endpoints
            .iter_mut()
            .enumerate()
            .filter_map(|(idx, ep)| std::mem::replace(&mut ep.active, false).then_some(idx))
            .collect();
        for idx in active {
            for entry in self.engine.announce_endpoint(idx, now, false, &[]) {
                self.send(&entry.out);
            }
        }
    }

    /// Run the shared dispatcher until `stop` is set, then send `Bye` for remaining active
    /// endpoints.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if receiving fails. `Bye` is still attempted for active endpoints.
    pub fn run(&mut self, stop: &AtomicBool) -> Result<(), Error> {
        let now = self.clock.now();
        for ws in &mut self.watches {
            ws.next_poll = now;
        }
        self.poll_watch();
        self.discard_pending();
        self.start();
        let mut result = Ok(());
        while !stop.load(Ordering::Relaxed) {
            if let Err(err) = self.step(POLL) {
                result = Err(err);
                break;
            }
            self.poll_watch();
        }
        self.shutdown();
        result
    }

    pub(super) fn poll_watch(&mut self) {
        let now = self.clock.now();
        let before = self.engine.served_snapshot();
        let mut any_changed = std::mem::take(&mut self.dirty_union);
        if !self.base_retry_every.is_zero() {
            for (ep, ws) in self.engine.endpoints.iter_mut().zip(&mut self.watches) {
                if ep.stopped {
                    continue;
                }
                let Some(watch) = ws.watch.clone() else {
                    continue;
                };
                if now < ws.next_poll {
                    continue;
                }
                ws.next_poll = now + watch.0.every;
                let Some(wanted) = watch.poll() else {
                    continue;
                };
                if same_interfaces(&wanted, &ws.last_wanted) {
                    continue;
                }
                let prev_ep = ep.config.interfaces.clone();
                match ep
                    .config
                    .clone()
                    .with_interfaces_capped(wanted.clone(), &prev_ep)
                {
                    Ok(updated) => ep.config.interfaces = updated.interfaces,
                    Err(ConfigError::DescriptionTooLarge(_)) => {
                        log::warn!(
                            "Discovery cannot serve endpoint interfaces: description exceeds reply size limit"
                        );
                        ep.config.interfaces.clear();
                    }
                    Err(_) => {
                        log::warn!(
                            "Discovery cannot serve endpoint interfaces: invalid interface configuration"
                        );
                        ep.config.interfaces.clear();
                    }
                }
                ws.last_wanted = wanted;
                any_changed |= !same_interfaces(&prev_ep, &ep.config.interfaces);
            }
        }
        let retry_due = !self.base_retry_every.is_zero() && self.unbound && now >= self.retry_at;
        if !any_changed && !retry_due {
            return;
        }
        if any_changed {
            self.retry_every = self.base_retry_every;
        }
        let desired = self.union_capped(&self.desired);
        if self.unbound || !same_interfaces(&desired, &self.desired) {
            match self.transport.rebind(&desired) {
                Ok(usable) => {
                    let served = settle_interfaces(desired.clone(), &mut self.transport, usable);
                    log::warn!(
                        "Discovery now serves {} of {} interface(s)",
                        served.len(),
                        desired.len()
                    );
                    self.unbound = served.len() < desired.len();
                    if self.unbound {
                        self.back_off(now);
                    }
                    self.engine.interfaces = served;
                }
                Err(error) => {
                    log::warn!("Discovery has no usable socket, advertising nothing: {error}");
                    self.fail_closed(now);
                    return;
                }
            }
            self.desired = desired;
        }
        self.remap_pending();
        let active_prev: Vec<(usize, Vec<Interface>)> = self
            .engine
            .endpoints
            .iter()
            .enumerate()
            .filter(|(_, ep)| ep.active)
            .map(|(idx, _)| {
                let prev = before
                    .get(idx)
                    .map(|entries| entries.iter().map(|(_, i, _)| *i).collect())
                    .unwrap_or_default();
                (idx, prev)
            })
            .collect();
        for (idx, prev) in active_prev {
            let hellos = self.engine.announce_endpoint(idx, now, true, &prev);
            self.pending.extend(hellos);
        }
    }

    /// Serve nothing until a later poll can bind sockets again, discarding and forgetting queued
    /// replies so clients can retransmit once an interface returns.
    fn fail_closed(&mut self, now: Instant) {
        self.engine.interfaces.clear();
        self.desired.clear();
        self.unbound = true;
        self.back_off(now);
        self.remap_pending();
    }

    fn back_off(&mut self, now: Instant) {
        self.retry_at = now + self.retry_every;
        self.retry_every = (self.retry_every * 2).min(MAX_RETRY);
    }

    fn remap_pending(&mut self) {
        let after = self.engine.served_snapshot();
        for mut entry in std::mem::take(&mut self.pending) {
            let moved = after.get(entry.endpoint).and_then(|new_list| {
                new_list
                    .iter()
                    .find(|(_, i, x)| *i == entry.iface && *x == entry.xaddr)
                    .map(|(transport_idx, _, _)| *transport_idx)
            });
            if let Some(new_idx) = moved {
                entry.out.interface = new_idx;
                self.pending.push(entry);
            } else {
                self.engine.forget(&entry.out);
            }
        }
    }

    fn discard_endpoint_pending(&mut self, endpoint: usize) {
        let mut keep = Vec::new();
        for entry in std::mem::take(&mut self.pending) {
            if entry.endpoint == endpoint {
                self.engine.forget(&entry.out);
            } else {
                keep.push(entry);
            }
        }
        self.pending = keep;
    }

    fn discard_pending(&mut self) {
        for entry in std::mem::take(&mut self.pending) {
            self.engine.forget(&entry.out);
        }
    }

    fn flush_due(&mut self, now: Instant) {
        let (mut due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.out.due <= now);
        self.pending = later;
        due.sort_by_key(|p| p.out.due);
        for entry in &due {
            self.send(&entry.out);
        }
    }

    fn send(&mut self, out: &Outgoing) {
        if self
            .transport
            .send(out.interface, out.dest, &out.payload)
            .is_ok()
        {
            self.stats.sent += 1;
        } else {
            self.stats.send_errors += 1;
            self.engine.forget(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;
    use std::rc::Rc;
    use std::sync::Mutex;

    use super::*;
    use crate::onvif::discovery::{Datagram, EndpointReference, MAX_DELAY, ServiceAddress};

    const UUID_A: &str = "urn:uuid:00000000-0000-4000-8000-00000000000a";
    const UUID_B: &str = "urn:uuid:00000000-0000-4000-8000-00000000000b";
    const UUID_C: &str = "urn:uuid:00000000-0000-4000-8000-00000000000c";

    struct SeqEntropy(u64);
    impl Entropy for SeqEntropy {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            self.0
        }
    }

    #[derive(Clone)]
    struct TestClock(Rc<Cell<Instant>>);
    impl TestClock {
        fn new() -> Self {
            Self(Rc::new(Cell::new(Instant::now())))
        }
        fn advance(&self, by: Duration) {
            self.0.set(self.0.get() + by);
        }
    }
    impl Clock for TestClock {
        fn now(&self) -> Instant {
            self.0.get()
        }
    }

    #[derive(Default)]
    struct Wire {
        inbox: VecDeque<(SocketAddr, Vec<u8>)>,
        sent: Vec<(usize, SocketAddr, Vec<u8>)>,
        fail_sends: bool,
        fail_receives: bool,
        fail_rebind: bool,
        rebind_calls: usize,
        unbindable: Vec<Interface>,
        stop_after_recv: Option<Arc<AtomicBool>>,
    }

    #[derive(Clone, Default)]
    struct MemTransport(Rc<RefCell<Wire>>);
    impl Transport for MemTransport {
        fn recv(&mut self, buf: &mut [u8], _timeout: Duration) -> Result<Option<Datagram>, Error> {
            let mut wire = self.0.borrow_mut();
            if let Some(stop) = &wire.stop_after_recv {
                stop.store(true, Ordering::Relaxed);
            }
            if wire.fail_receives {
                return Err(std::io::Error::other("synthetic recv error").into());
            }
            let Some((source, data)) = wire.inbox.pop_front() else {
                return Ok(None);
            };
            let len = data.len().min(buf.len());
            buf[..len].copy_from_slice(&data[..len]);
            Ok(Some(Datagram { len, source }))
        }
        fn send(
            &mut self, interface: usize, dest: SocketAddr, payload: &[u8],
        ) -> Result<(), Error> {
            let mut wire = self.0.borrow_mut();
            if wire.fail_sends {
                return Err(std::io::Error::other("synthetic send error").into());
            }
            wire.sent.push((interface, dest, payload.to_vec()));
            Ok(())
        }
        fn rebind(&mut self, interfaces: &[Interface]) -> Result<Vec<bool>, Error> {
            let mut wire = self.0.borrow_mut();
            wire.rebind_calls += 1;
            if wire.fail_rebind {
                return Err(std::io::Error::other("synthetic rebind error").into());
            }
            Ok(interfaces
                .iter()
                .map(|i| !wire.unbindable.contains(i))
                .collect())
        }
    }

    fn iface(last: u8) -> Interface {
        Interface {
            addr: Ipv4Addr::new(192, 0, 2, last).into(),
            prefix_len: 24,
            index: u32::from(last),
        }
    }

    fn iface_net(net: u8, last: u8) -> Interface {
        let addr = if net == 0 {
            Ipv4Addr::new(192, 0, 2, last)
        } else {
            Ipv4Addr::new(198, 51, 100, last)
        };
        Interface {
            addr: addr.into(),
            prefix_len: 24,
            index: u32::from(net) * 100 + u32::from(last),
        }
    }

    fn peer(net: u8, last: u8) -> SocketAddr {
        let addr = if net == 0 {
            Ipv4Addr::new(192, 0, 2, last)
        } else {
            Ipv4Addr::new(198, 51, 100, last)
        };
        SocketAddr::from((addr, 40000))
    }

    fn ep_cfg(uuid: &str, port: u16, ifaces: Vec<Interface>, scopes: Vec<&str>) -> Config {
        Config::idle(
            EndpointReference::parse(uuid).unwrap(),
            scopes.into_iter().map(str::to_owned).collect(),
            ServiceAddress {
                port,
                path: "/onvif/device_service".into(),
            },
        )
        .unwrap()
        .with_interfaces(ifaces)
        .unwrap()
    }

    fn probe(msg_id: &str, scopes: &str) -> Vec<u8> {
        let scopes_xml = if scopes.is_empty() {
            String::new()
        } else {
            format!("<d:Scopes>{scopes}</d:Scopes>")
        };
        format!(
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Header><w:MessageID>{msg_id}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe>{scopes_xml}</d:Probe></e:Body></e:Envelope>"#
        )
        .into_bytes()
    }

    fn resolve(msg_id: &str, uuid: &str) -> Vec<u8> {
        format!(
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Header><w:MessageID>{msg_id}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Resolve</w:Action></e:Header><e:Body><d:Resolve><w:EndpointReference><w:Address>{uuid}</w:Address></w:EndpointReference></d:Resolve></e:Body></e:Envelope>"#
        )
        .into_bytes()
    }

    fn payload_str(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn near_limit_config(interface: Interface) -> Config {
        let build = |scopes: &[String]| {
            Config::new(
                EndpointReference::parse(UUID_A).unwrap(),
                scopes.to_vec(),
                vec![interface],
                ServiceAddress {
                    port: 8080,
                    path: "/onvif/device_service".into(),
                },
            )
        };
        let full = format!("a:{}", "b".repeat(126));
        let mut scopes = Vec::new();
        while build(&scopes).is_ok() {
            scopes.push(full.clone());
        }
        scopes.pop();
        let mut best = build(&scopes).unwrap();
        for k in 0..=super::super::MAX_REPLY {
            let mut trial = scopes.clone();
            trial.push(format!("a:{}", "c".repeat(k)));
            match build(&trial) {
                Ok(config) => best = config,
                Err(_) => break,
            }
        }
        best
    }

    #[test]
    fn dispatcher_config_validates_endpoints_duplicates_limits_and_interfaces() {
        assert_eq!(
            DispatcherConfig::new(vec![]).unwrap_err(),
            DispatcherError::NoEndpoints
        );
        let too_many: Vec<Config> = (0..=MAX_ENDPOINTS)
            .map(|n| {
                ep_cfg(
                    &format!("urn:uuid:00000000-0000-4000-8000-{n:012x}"),
                    8080 + u16::try_from(n).unwrap(),
                    vec![iface(10)],
                    vec!["onvif://www.onvif.org/name/cam"],
                )
            })
            .collect();
        assert_eq!(
            DispatcherConfig::new(too_many).unwrap_err(),
            DispatcherError::TooManyEndpoints
        );
        let a = ep_cfg(UUID_A, 8080, vec![iface(10)], vec![]);
        let dup = ep_cfg(UUID_A, 8081, vec![iface(10)], vec![]);
        assert_eq!(
            DispatcherConfig::new(vec![a.clone(), dup]).unwrap_err(),
            DispatcherError::DuplicateEndpoint(UUID_A.to_owned())
        );
        let nine: Vec<Config> = (1..=9)
            .map(|n| {
                ep_cfg(
                    &format!("urn:uuid:00000000-0000-4000-8000-{n:012x}"),
                    8080 + u16::from(n),
                    vec![iface(n)],
                    vec![],
                )
            })
            .collect();
        assert_eq!(
            DispatcherConfig::new(nine).unwrap_err(),
            DispatcherError::Config(ConfigError::TooManyInterfaces)
        );
        let oversized_idle = Config::idle(
            EndpointReference::parse(UUID_A).unwrap(),
            (0..16)
                .map(|i| format!("onvif://www.onvif.org/name/{i:02}-{}", "a".repeat(98)))
                .collect(),
            ServiceAddress {
                port: 8080,
                path: "/onvif/device_service".into(),
            },
        )
        .unwrap();
        assert!(matches!(
            DispatcherConfig::new(vec![oversized_idle]),
            Err(DispatcherError::Config(ConfigError::DescriptionTooLarge(_)))
        ));
        let short_v6 = Interface {
            addr: "2001:db8::1".parse().unwrap(),
            prefix_len: 64,
            index: 1,
        };
        let near_limit_v6 = near_limit_config(short_v6);
        assert!(matches!(
            DispatcherConfig::new(vec![near_limit_v6]),
            Err(DispatcherError::Config(ConfigError::DescriptionTooLarge(_)))
        ));
        let mut t = MemTransport::default();
        t.0.borrow_mut().unbindable.push(iface(20));
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10), iface(20)], vec![]),
            ep_cfg(UUID_B, 8081, vec![iface(10)], vec![]),
        ])
        .unwrap()
        .with_limits(Limits {
            global_burst: 0,
            global_per_second: 0,
            source_burst: 0,
            source_refill: Duration::ZERO,
            source_capacity: 0,
        });
        assert_eq!(cfg.limits().global_burst, 1);
        assert_eq!(cfg.limits().global_per_second, 1);
        assert_eq!(cfg.interfaces(), &[iface(10), iface(20)]);
        let settled = cfg.serving(&mut t, vec![true, false]);
        assert_eq!(settled.interfaces(), &[iface(10)]);
    }

    #[test]
    fn multi_engine_amplification_bound_and_round_robin_fairness() {
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10)], vec![]),
            ep_cfg(UUID_B, 8081, vec![iface(10)], vec![]),
            ep_cfg(UUID_C, 8082, vec![iface(10)], vec![]),
        ])
        .unwrap()
        .with_limits(Limits {
            global_burst: 2,
            global_per_second: 2,
            source_burst: 10,
            source_refill: Duration::from_secs(1),
            source_capacity: 16,
        });
        let mut engine = MultiEngine::new(cfg, SeqEntropy(1));
        assert!(!engine.set_active(99, true));
        for idx in 0..3 {
            assert!(engine.set_active(idx, true));
        }
        let t0 = Instant::now();
        // Global burst is 2: first probe matching 3 cameras emits only 2 (A, B).
        let first = engine
            .handle(
                t0,
                peer(0, 50),
                &probe("urn:uuid:11111111-1111-4111-8111-111111111111", ""),
            )
            .unwrap();
        assert_eq!(first.len(), 2);
        let texts: Vec<_> = first.iter().map(|o| payload_str(&o.payload)).collect();
        assert!(texts[0].contains(UUID_A) && texts[1].contains(UUID_B));
        assert!(first.iter().all(|o| o.replied.is_none()));
        // Immediate follow-up probe is rate-limited until refill.
        assert_eq!(
            engine
                .handle(
                    t0,
                    peer(0, 50),
                    &probe("urn:uuid:22222222-2222-4222-8222-222222222222", "")
                )
                .unwrap_err(),
            Dropped::RateLimited
        );
        // After 500 ms one token refills: round-robin cursor starts at C so C is never starved.
        let t1 = t0 + Duration::from_millis(500);
        let second = engine
            .handle(
                t1,
                peer(0, 50),
                &probe("urn:uuid:33333333-3333-4333-8333-333333333333", ""),
            )
            .unwrap();
        assert_eq!(second.len(), 1);
        assert!(payload_str(&second[0].payload).contains(UUID_C));
        assert!(second[0].replied.is_some());

        // Single-reply probe error handling: duplicate raw, duplicate msg_id, malformed,
        // off-link, bad source, too large, no-match, and Resolve.
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(
            engine.handle(t2, peer(0, 50), &vec![0; MAX_PACKET + 1]),
            Err(Dropped::TooLarge)
        );
        assert_eq!(
            engine.handle(
                t2,
                SocketAddr::from((Ipv4Addr::new(198, 51, 100, 1), 40000)),
                &probe("urn:uuid:44444444-4444-4444-8444-444444444444", "")
            ),
            Err(Dropped::OffLink)
        );
        let dup_raw = probe("urn:uuid:55555555-5555-4555-8555-555555555555", "");
        assert_eq!(
            engine.handle_tagged(t2, peer(0, 50), &dup_raw, 0),
            Err(Dropped::RateLimited)
        );
        assert!(matches!(
            engine.handle(t2, peer(0, 50), b"not-xml"),
            Err(Dropped::Malformed(
                crate::onvif::discovery::ParseError::Xml(_)
            ))
        ));
        let t3 = t2 + Duration::from_secs(10);
        let res_a = resolve("urn:uuid:66666666-6666-4666-8666-666666666666", UUID_A);
        let resolved = engine.handle(t3, peer(0, 50), &res_a).unwrap();
        assert_eq!(resolved.len(), 1);
        assert!(payload_str(&resolved[0].payload).contains(":8080/onvif/device_service"));
        assert_eq!(
            engine.handle(t3, peer(0, 50), &res_a),
            Err(Dropped::Duplicate)
        );
        let res_a_new_id = resolve("urn:uuid:77777777-7777-4777-8777-777777777777", UUID_A);
        let resolved_again = engine.handle(t3, peer(0, 50), &res_a_new_id).unwrap();
        assert_eq!(resolved_again.len(), 1);
        assert!(payload_str(&resolved_again[0].payload).contains(":8080/onvif/device_service"));
    }

    #[test]
    fn multi_engine_filters_dormant_interfaces_scopes_and_dedup() {
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(
                UUID_A,
                8080,
                vec![iface_net(0, 10)],
                vec!["onvif://www.onvif.org/name/a"],
            ),
            ep_cfg(
                UUID_B,
                8081,
                vec![iface_net(1, 20)],
                vec!["onvif://www.onvif.org/name/b"],
            ),
            ep_cfg(
                UUID_C,
                8082,
                vec![iface_net(0, 10)],
                vec!["onvif://www.onvif.org/name/c"],
            ),
        ])
        .unwrap();
        let mut engine = MultiEngine::new(cfg, SeqEntropy(2));
        let t0 = Instant::now();
        // All dormant -> NoMatch.
        assert_eq!(
            engine.handle(
                t0,
                peer(0, 50),
                &probe("urn:uuid:aaaa0000-0000-4000-8000-000000000001", "")
            ),
            Err(Dropped::NoMatch)
        );
        // Same MessageID with different payload hits message-id dedup and removes raw token.
        assert_eq!(
            engine.handle(
                t0,
                peer(0, 50),
                &probe(
                    "urn:uuid:aaaa0000-0000-4000-8000-000000000001",
                    "onvif://www.onvif.org/name/a"
                )
            ),
            Err(Dropped::Duplicate)
        );
        engine.set_active(0, true);
        engine.set_active(1, true);
        engine.set_active(2, true);
        // Simulate B's interface missing from shared transport (masked out) so B is skipped.
        engine.interfaces.retain(|i| *i != iface_net(1, 20));
        // Scope matches only A, skipping C.
        let out = engine
            .handle(
                t0,
                peer(0, 50),
                &probe(
                    "urn:uuid:aaaa0000-0000-4000-8000-000000000002",
                    "onvif://www.onvif.org/name/a",
                ),
            )
            .unwrap();
        assert_eq!(out.len(), 1);
        assert!(payload_str(&out[0].payload).contains(UUID_A));
        // Re-add B's interface and verify B matches on net 1 while A and C do not.
        engine.interfaces.push(iface_net(1, 20));
        let out_b = engine
            .handle(
                t0,
                peer(1, 50),
                &probe("urn:uuid:aaaa0000-0000-4000-8000-000000000003", ""),
            )
            .unwrap();
        assert_eq!(out_b.len(), 1);
        assert_eq!(out_b[0].interface, 1);
        assert!(payload_str(&out_b[0].payload).contains(UUID_B));
        // Exercise `announce_endpoint` skipping existing interface and out-of-bounds index.
        assert_eq!(engine.announce_endpoint(99, t0, true, &[]).len(), 0);
        assert_eq!(
            engine
                .announce_endpoint(0, t0, true, &[iface_net(0, 10)])
                .len(),
            0
        );
    }

    #[test]
    fn dispatcher_emits_hello_and_bye_per_endpoint_and_handles_drop_and_errors() {
        let clock = TestClock::new();
        let transport = MemTransport::default();
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10)], vec![]),
            ep_cfg(UUID_B, 8081, vec![iface(10)], vec![]),
        ])
        .unwrap();
        let (mut disp, handles) =
            Dispatcher::new(cfg, SeqEntropy(3), transport.clone(), clock.clone());
        let h_a = &handles[0];
        let h_b = &handles[1];
        assert!(format!("{h_a:?}").contains("dormant"));
        disp.start();
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(transport.0.borrow().sent.len(), 0);

        // Activate A only; advance past MAX_DELAY so Hello flushes.
        h_a.activate();
        assert!(format!("{h_a:?}").contains("active"));
        disp.step(Duration::ZERO).unwrap();
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(transport.0.borrow().sent.len(), 2);
        assert!(
            transport.0.borrow().sent.iter().all(
                |(_, _, p)| payload_str(p).contains(UUID_A) && payload_str(p).contains("Hello")
            )
        );

        // Activate B while A stays active, then deactivate A -> Bye only for A; B keeps answering.
        h_b.activate();
        disp.step(Duration::ZERO).unwrap();
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        transport.0.borrow_mut().sent.clear();
        h_a.deactivate();
        assert!(format!("{h_a:?}").contains("stopped"));
        h_a.activate();
        assert!(format!("{h_a:?}").contains("stopped"));
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(transport.0.borrow().sent.len(), 2);
        assert!(
            transport
                .0
                .borrow()
                .sent
                .iter()
                .all(|(_, _, p)| payload_str(p).contains(UUID_A) && payload_str(p).contains("Bye"))
        );

        // Probe arrives: only B responds.
        transport.0.borrow_mut().sent.clear();
        transport.0.borrow_mut().inbox.push_back((
            peer(0, 50),
            probe("urn:uuid:bbbb0000-0000-4000-8000-000000000001", ""),
        ));
        disp.step(Duration::ZERO).unwrap();
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(transport.0.borrow().sent.len(), 1);
        assert!(payload_str(&transport.0.borrow().sent[0].2).contains(UUID_B));

        // Send failure increments send_errors and forgets single-reply dedup.
        transport.0.borrow_mut().fail_sends = true;
        let retry_probe = probe("urn:uuid:bbbb0000-0000-4000-8000-000000000002", "");
        transport
            .0
            .borrow_mut()
            .inbox
            .push_back((peer(0, 50), retry_probe.clone()));
        disp.step(Duration::ZERO).unwrap();
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(disp.stats().send_errors, 1);
        transport.0.borrow_mut().fail_sends = false;
        transport
            .0
            .borrow_mut()
            .inbox
            .push_back((peer(0, 50), retry_probe));
        clock.advance(Duration::from_secs(2));
        disp.step(Duration::ZERO).unwrap();
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        assert!(disp.stats().received >= 2);

        // Discard pending entry for stopped endpoint when deactivating before flush.
        drop(handles);
        disp.shutdown();
    }

    #[test]
    fn dispatcher_run_reports_receive_errors_and_exits_cleanly_on_stop() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        // Empty-interface start warning + `run` receive error path.
        let empty_cfg = DispatcherConfig::new(vec![ep_cfg(UUID_A, 8080, vec![], vec![])]).unwrap();
        let err_transport = MemTransport::default();
        err_transport.0.borrow_mut().fail_receives = true;
        let (mut err_disp, err_handles) =
            Dispatcher::new(empty_cfg, SeqEntropy(4), err_transport, clock);
        err_handles[0].activate();
        assert!(err_disp.run(&AtomicBool::new(false)).is_err());

        // Normal `run` loop exits when stop flips.
        let stop = Arc::new(AtomicBool::new(false));
        let ok_transport = MemTransport::default();
        ok_transport.0.borrow_mut().stop_after_recv = Some(Arc::clone(&stop));
        let ok_cfg =
            DispatcherConfig::new(vec![ep_cfg(UUID_A, 8080, vec![iface(10)], vec![])]).unwrap();
        let (mut ok_disp, ok_handles) = Dispatcher::new(
            ok_cfg,
            SeqEntropy(5),
            ok_transport.clone(),
            TestClock::new(),
        );
        ok_handles[0].activate();
        ok_disp.run(&stop).unwrap();
        assert!(
            ok_transport
                .0
                .borrow()
                .sent
                .iter()
                .any(|(_, _, p)| payload_str(p).contains("Bye"))
        );
    }

    #[test]
    fn dispatcher_watch_rebinds_remaps_pending_backs_off_and_fails_closed() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        let transport = MemTransport::default();
        let list_a: Arc<Mutex<Option<Vec<Interface>>>> = Arc::new(Mutex::new(None));
        let list_b: Arc<Mutex<Option<Vec<Interface>>>> =
            Arc::new(Mutex::new(Some(vec![iface(10)])));
        let watch_a = Watch::new(Duration::from_millis(10), {
            let list_a = Arc::clone(&list_a);
            move || list_a.lock().unwrap().clone()
        });
        let watch_b = Watch::new(Duration::from_millis(10), {
            let list_b = Arc::clone(&list_b);
            move || list_b.lock().unwrap().clone()
        });
        let a = ep_cfg(UUID_A, 8080, vec![iface(10)], vec![]).with_watch(watch_a);
        let b = ep_cfg(UUID_B, 8081, vec![iface(10)], vec![]).with_watch(watch_b);
        let c = ep_cfg(UUID_C, 8082, vec![iface(10)], vec![]);
        let cfg = DispatcherConfig::new(vec![a, b, c]).unwrap();
        let (mut disp, handles) =
            Dispatcher::new(cfg, SeqEntropy(6), transport.clone(), clock.clone());
        assert_eq!(disp.interfaces(), &[iface(10)]);
        handles[0].activate();
        handles[1].activate();
        disp.start();
        disp.step(Duration::ZERO).unwrap();

        // Pre-interval poll does not rebind.
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, 0);

        // Advance past poll: watch_a returns None (kept), watch_b unchanged -> no rebind.
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), &[iface(10)]);
        assert_eq!(transport.0.borrow().rebind_calls, 0);

        // watch_a adds iface(20) while keeping iface(10) -> rebind, remap pending, Hello for iface(20).
        *list_a.lock().unwrap() = Some(vec![iface(20), iface(10)]);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), &[iface(20), iface(10)]);
        assert_eq!(transport.0.borrow().rebind_calls, 1);

        // watch_b also gains iface(20) (already bound in union) -> no transport rebind, Hello emitted.
        *list_b.lock().unwrap() = Some(vec![iface(20), iface(10)]);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, 1);

        // watch_a emits an invalid interface -> endpoint A cleared, B keeps serving iface(10), iface(20).
        *list_a.lock().unwrap() = Some(vec![Interface {
            addr: Ipv4Addr::UNSPECIFIED.into(),
            prefix_len: 24,
            index: 1,
        }]);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert!(
            crate::onvif::discovery::test_log::lines()
                .iter()
                .any(|l| l.contains(
                    "Discovery cannot serve endpoint interfaces: invalid interface configuration"
                ))
        );

        // Rebind partially fails (`unbindable`) -> triggers backoff and masks out iface(30) while keeping iface(10).
        transport.0.borrow_mut().unbindable.push(iface(30));
        *list_b.lock().unwrap() = Some(vec![iface(30)]);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert!(disp.unbound);
        assert_eq!(disp.interfaces(), &[iface(10)]);
        let after_partial = transport.0.borrow().rebind_calls;
        // Before retry_at nothing runs; after retry_at it retries and recovers when unbindable clears.
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_partial);
        transport.0.borrow_mut().unbindable.clear();
        clock.advance(Duration::from_millis(20));
        disp.poll_watch();
        assert!(!disp.unbound);
        assert_eq!(disp.interfaces(), &[iface(30), iface(10)]);
        assert_eq!(transport.0.borrow().rebind_calls, after_partial + 1);

        // Fatal rebind error fails closed (clears served and desired) and recovers on retry.
        transport.0.borrow_mut().fail_rebind = true;
        *list_b.lock().unwrap() = Some(vec![iface(40)]);
        clock.advance(Duration::from_millis(50));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), []);
        assert_eq!(disp.desired.as_slice(), []);
        assert!(disp.unbound);
        transport.0.borrow_mut().fail_rebind = false;
        clock.advance(Duration::from_millis(20));
        disp.poll_watch();
        assert!(!disp.unbound);
        // Endpoint C remains static on `iface(10)`, so the recovered union includes both.
        assert_eq!(disp.interfaces(), &[iface(40), iface(10)]);

        // No-op poll_watch when dispatcher has no watch attached.
        let static_cfg =
            DispatcherConfig::new(vec![ep_cfg(UUID_A, 8080, vec![iface(10)], vec![])]).unwrap();
        let (mut static_disp, _) = Dispatcher::new(static_cfg, SeqEntropy(7), transport, clock);
        static_disp.poll_watch();
    }

    #[test]
    fn dispatcher_watch_warns_without_details_when_description_overflows() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        let transport = MemTransport::default();
        // Watch update whose full-length IPv6 literal overflows MAX_REPLY clears only that endpoint
        // with the static description-size warning (no IP, URI, or byte count logged).
        let long_v6 = Interface {
            addr: std::net::Ipv6Addr::new(
                0xfd00, 0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666, 0x7777,
            )
            .into(),
            prefix_len: 128,
            index: 1,
        };
        let v4_list: Arc<Mutex<Option<Vec<Interface>>>> = Arc::new(Mutex::new(Some(vec![long_v6])));
        let v4_watch = Watch::new(Duration::from_millis(10), {
            let v4_list = Arc::clone(&v4_list);
            move || v4_list.lock().unwrap().clone()
        });
        let near_v4 = near_limit_config(iface(10)).with_watch(v4_watch);
        let (mut size_disp, _) = Dispatcher::new(
            DispatcherConfig::new(vec![near_v4]).unwrap(),
            SeqEntropy(10),
            transport,
            clock.clone(),
        );
        clock.advance(Duration::from_millis(10));
        size_disp.poll_watch();
        assert_eq!(size_disp.interfaces(), []);
        let logs = crate::onvif::discovery::test_log::lines();
        assert!(logs.iter().any(|l| l.contains(
            "Discovery cannot serve endpoint interfaces: description exceeds reply size limit"
        )));
        assert!(!logs.iter().any(|l| l.contains("fd00:1111")));
    }

    #[test]
    fn dispatcher_retries_startup_unbound_interfaces_and_releases_stopped_endpoints() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        let transport = MemTransport::default();
        transport.0.borrow_mut().unbindable.push(iface(20));
        let first_watch_calls = Arc::new(AtomicU8::new(0));
        let second_watch_calls = Arc::new(AtomicU8::new(0));
        let watch_a = Watch::new(Duration::from_millis(10), {
            let calls = Arc::clone(&first_watch_calls);
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                Some(vec![iface(10), iface(20)])
            }
        });
        let watch_b = Watch::new(Duration::from_millis(10), {
            let calls = Arc::clone(&second_watch_calls);
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                Some(vec![iface(10), iface(30)])
            }
        });
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10), iface(20)], vec![]).with_watch(watch_a),
            ep_cfg(UUID_B, 8081, vec![iface(10), iface(30)], vec![]).with_watch(watch_b),
        ])
        .unwrap()
        .serving(&mut transport.clone(), vec![true, false, true]);
        assert_eq!(cfg.interfaces(), &[iface(10), iface(30)]);
        let after_serving = transport.0.borrow().rebind_calls;
        let (mut disp, handles) =
            Dispatcher::new(cfg, SeqEntropy(9), transport.clone(), clock.clone());
        assert!(disp.unbound);
        handles[0].activate();
        disp.start();
        // Before the base interval (10 ms) elapses, startup-unbound iface(20) is not retried yet.
        disp.poll_watch();
        assert!(disp.unbound);
        assert_eq!(disp.interfaces(), &[iface(10), iface(30)]);
        assert_eq!(transport.0.borrow().rebind_calls, after_serving);
        // Retry 1 at +10 ms (base) keeps iface(20) unbound and doubles gap to 20 ms (2*base).
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        let after_retry_1 = transport.0.borrow().rebind_calls;
        assert_eq!(after_retry_1, after_serving + 2);
        assert!(disp.unbound);
        // At +20 ms (+10 ms since retry 1), backoff prevents a second retry before +30 ms.
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_retry_1);
        // Retry 2 at +30 ms (2*base) keeps iface(20) unbound and doubles gap to 40 ms (4*base).
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        let after_retry_2 = transport.0.borrow().rebind_calls;
        assert_eq!(after_retry_2, after_retry_1 + 2);
        assert!(disp.unbound);
        // At +60 ms (+30 ms since retry 2), backoff prevents retry 3 before +70 ms.
        clock.advance(Duration::from_millis(30));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_retry_2);
        // Retry 3 at +70 ms (4*base) recovers once iface(20) becomes bindable.
        clock.advance(Duration::from_millis(10));
        transport.0.borrow_mut().unbindable.clear();
        disp.poll_watch();
        assert!(!disp.unbound);
        assert_eq!(disp.interfaces(), &[iface(10), iface(20), iface(30)]);
        assert_eq!(transport.0.borrow().rebind_calls, after_retry_2 + 1);

        // Stopping dormant B releases its watch and exclusive iface(30) from the shared union.
        let after_recovered = transport.0.borrow().rebind_calls;
        let mut handles_iter = handles.into_iter();
        let h_a = handles_iter.next().unwrap();
        let h_b = handles_iter.next().unwrap();
        drop(h_b);
        disp.step(Duration::ZERO).unwrap();
        let b_calls = second_watch_calls.load(Ordering::Relaxed);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), &[iface(10), iface(20)]);
        assert_eq!(second_watch_calls.load(Ordering::Relaxed), b_calls);
        assert_eq!(transport.0.borrow().rebind_calls, after_recovered + 1);
        // Re-running reconcile and polling while B is stopped does not rebind again.
        disp.step(Duration::ZERO).unwrap();
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_recovered + 1);

        // Stopping active A sends Bye, releases its watch and remaining interfaces.
        h_a.deactivate();
        disp.step(Duration::ZERO).unwrap();
        let a_calls = first_watch_calls.load(Ordering::Relaxed);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), []);
        assert_eq!(first_watch_calls.load(Ordering::Relaxed), a_calls);
        assert_eq!(transport.0.borrow().rebind_calls, after_recovered + 2);
        // Subsequent poll with all endpoints stopped does not rebind.
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_recovered + 2);
    }

    #[test]
    fn dispatcher_watch_noop_normalization_preserves_backoff() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        let transport = MemTransport::default();
        transport.0.borrow_mut().unbindable.push(iface(20));
        let wanted = Arc::new(Mutex::new(Some(vec![iface(10), iface(20)])));
        let watch = Watch::new(Duration::from_millis(10), {
            let wanted = Arc::clone(&wanted);
            move || wanted.lock().unwrap().clone()
        });
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10), iface(20)], vec![]).with_watch(watch),
        ])
        .unwrap()
        .serving(&mut transport.clone(), vec![true, false]);
        let (mut disp, _handles) =
            Dispatcher::new(cfg, SeqEntropy(11), transport.clone(), clock.clone());
        // Retry 1 at +10 ms leaves `iface(20)` unbound and backs off `retry_at` by 20 ms.
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        let after_retry_1 = transport.0.borrow().rebind_calls;
        let retry_every_after_1 = disp.retry_every();
        // Adding a lone link-local IPv6 address changes `wanted` but normalizes to the same set,
        // so backoff must not reset and no rebind may run before `retry_at`.
        let lone_link_local = Interface {
            addr: "fe80::1".parse().unwrap(),
            prefix_len: 64,
            index: 9,
        };
        *wanted.lock().unwrap() = Some(vec![iface(10), iface(20), lone_link_local]);
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(transport.0.borrow().rebind_calls, after_retry_1);
        assert_eq!(disp.retry_every(), retry_every_after_1);
    }

    #[test]
    fn dispatcher_watch_detects_change_from_duplicate_startup_interfaces() {
        crate::onvif::discovery::test_log::install();
        let clock = TestClock::new();
        let transport = MemTransport::default();
        let watch = Watch::new(Duration::from_millis(10), || {
            Some(vec![iface(10), iface(20)])
        });
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10), iface(10)], vec![]).with_watch(watch),
        ])
        .unwrap();
        let (mut disp, _handles) = Dispatcher::new(cfg, SeqEntropy(12), transport, clock.clone());
        assert!(same_interfaces(&[iface(10), iface(10)], &[iface(10)]));
        clock.advance(Duration::from_millis(10));
        disp.poll_watch();
        assert_eq!(disp.interfaces(), &[iface(10), iface(20)]);
    }

    #[test]
    fn dispatcher_drops_pending_for_deactivated_endpoint_and_reports_pending_drop() {
        let clock = TestClock::new();
        let transport = MemTransport::default();
        let cfg = DispatcherConfig::new(vec![
            ep_cfg(UUID_A, 8080, vec![iface(10)], vec![]),
            ep_cfg(UUID_B, 8081, vec![iface(10)], vec![]),
        ])
        .unwrap();
        let (mut disp, handles) =
            Dispatcher::new(cfg, SeqEntropy(8), transport.clone(), clock.clone());
        handles[0].activate();
        handles[1].activate();
        disp.step(Duration::ZERO).unwrap();
        // Queue a reply for A and B before flushing Hello.
        transport.0.borrow_mut().inbox.push_back((
            peer(0, 50),
            probe("urn:uuid:cccc0000-0000-4000-8000-000000000001", ""),
        ));
        disp.step(Duration::ZERO).unwrap();
        // Queue an invalid datagram to hit stats.dropped in step.
        transport
            .0
            .borrow_mut()
            .inbox
            .push_back((peer(0, 50), b"bad".to_vec()));
        disp.step(Duration::ZERO).unwrap();
        assert_eq!(disp.stats().dropped, 1);
        // Stop A before flushing pending -> A's pending Hello/reply are discarded, B's stay.
        handles[0].deactivate();
        disp.step(Duration::ZERO).unwrap();
        assert!(
            transport
                .0
                .borrow()
                .sent
                .iter()
                .all(|(_, _, p)| payload_str(p).contains(UUID_B) || payload_str(p).contains("Bye"))
        );
        clock.advance(MAX_DELAY + Duration::from_millis(1));
        disp.step(Duration::ZERO).unwrap();
        assert!(
            transport.0.borrow().sent.iter().any(
                |(_, _, p)| payload_str(p).contains(UUID_B) && payload_str(p).contains("Hello")
            )
        );
    }
}
