//! Runtime lifecycle and in-memory connection state.
//!
//! Connection state and the active secure channel live only here. Nothing in
//! this module writes SQLite.

pub mod channel;

/// Routed-source contract version this client speaks.
///
/// The value is negotiated independently of `PROTOCOL_VERSION`: a peer that
/// advertises zero predates routed sources and keeps serving base operations.
pub const ROUTING_VERSION: u32 = 1;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use whalerein_proto::CapabilitySet;

use crate::access::transport::TransportBudget;
use crate::api::{CoreError, CoreResult};
use crate::diagnostics::Metrics;
use crate::security::SecureChannel;
use crate::sync::SyncState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Offline,
    Revoked,
}

impl ConnectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Offline => "offline",
            Self::Revoked => "revoked",
        }
    }

    pub fn can_transition(self, next: Self) -> bool {
        if self == Self::Revoked {
            return false;
        }
        if self == next {
            return true;
        }
        if next == Self::Revoked {
            return true;
        }
        if matches!(next, Self::Disconnected | Self::Offline) {
            return true;
        }
        matches!(
            (self, next),
            (Self::Disconnected, Self::Connecting)
                | (Self::Connecting, Self::Connected)
                // A connection attempt that never subscribed still ends in a
                // reconnect, not in a silent Connecting state.
                | (Self::Connecting, Self::Reconnecting)
                | (Self::Connected, Self::Reconnecting)
                | (Self::Reconnecting, Self::Connecting)
                | (Self::Reconnecting, Self::Connected)
                | (Self::Offline, Self::Connecting)
                | (Self::Offline, Self::Reconnecting)
                // Hub presence can come back while the relay stayed subscribed:
                // a projected Offline recovers to Connected without reconnecting.
                | (Self::Offline, Self::Connected)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakePhase {
    Idle,
    Msg1Sent,
    #[cfg(test)]
    Msg2Received,

    Complete,
    Failed,
}

#[derive(Debug)]
struct HostRuntime {
    state: ConnectionState,
    channel: Option<SecureChannel>,
    /// Capabilities advertised by this channel's `ChannelReady`. `None` means
    /// no channel negotiation has completed for the Host.
    capabilities: Option<CapabilitySet>,
    sync: SyncState,
    reconnect_count: u32,
    handshake_phase: HandshakePhase,
    /// Receive limits advertised by this channel's `ChannelReady`.
    receive: Option<TransportBudget>,
    receive_generation: Option<u64>,
    /// Routed-source contract version advertised by this channel's
    /// `ChannelReady`. Zero means the peer predates the routed contract.
    routing_version: u32,
}

impl Default for HostRuntime {
    fn default() -> Self {
        Self {
            state: ConnectionState::Disconnected,
            channel: None,
            capabilities: None,
            sync: SyncState::Idle,
            reconnect_count: 0,
            handshake_phase: HandshakePhase::Idle,
            receive: None,
            receive_generation: None,
            routing_version: 0,
        }
    }
}

struct RuntimeInner {
    hosts: HashMap<String, HostRuntime>,
    revoked: bool,
    cloud_session: Option<String>,
    recent_errors: VecDeque<String>,
    metrics: Metrics,
    transport: TransportBudget,
    receive_generation: u64,
}

pub struct Runtime {
    inner: Mutex<RuntimeInner>,
    channel_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per-Host connectivity wake generation.
    ///
    /// A reconnect backoff sleep waits on this watch channel instead of only
    /// on a timer, so a Host whose transport becomes usable again (or a
    /// platform network-restored callback) can interrupt the sleep without
    /// touching the backoff counter. The value is a monotonic generation; the
    /// channel is created lazily per Host.
    connectivity: Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RuntimeInner {
                hosts: HashMap::new(),
                revoked: false,
                cloud_session: None,
                recent_errors: VecDeque::new(),
                metrics: Metrics::new(),
                transport: TransportBudget::default(),
                receive_generation: 0,
            }),
            channel_locks: Mutex::new(HashMap::new()),
            connectivity: Mutex::new(HashMap::new()),
        }
    }

    fn channel_lock(&self, host_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.channel_locks
            .lock()
            .expect("channel locks mutex")
            .entry(host_id.to_owned())
            .or_default()
            .clone()
    }

    pub fn metrics(&self) -> Vec<crate::diagnostics::MetricSample> {
        self.inner.lock().expect("runtime mutex").metrics.snapshot()
    }

    pub fn is_revoked(&self) -> bool {
        self.inner.lock().expect("runtime mutex").revoked
    }

    pub fn state(&self, host_id: &str) -> ConnectionState {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .map(|host| host.state)
            .unwrap_or(ConnectionState::Disconnected)
    }

    pub fn set_state(&self, host_id: &str, next: ConnectionState) -> CoreResult<()> {
        {
            let mut inner = self.inner.lock().expect("runtime mutex");
            if inner.revoked && next != ConnectionState::Revoked {
                return Err(CoreError::Revoked);
            }
            let host = inner.hosts.entry(host_id.to_owned()).or_default();
            if !host.state.can_transition(next) {
                return Err(CoreError::Internal(format!(
                    "invalid connection transition {} -> {}",
                    host.state.as_str(),
                    next.as_str()
                )));
            }
            host.state = next;
            if next == ConnectionState::Revoked {
                host.channel = None;
                host.capabilities = None;
                host.receive = None;
                host.receive_generation = None;
                host.routing_version = 0;
            }
            let metrics = &inner.metrics;
            metrics.record_connection(next.as_str());
        }
        // A Host that reports its transport usable again is exactly the signal
        // a sleeping reconnect backoff waits for. The wake itself never resets
        // the counter: only a proven handshake (`reset_reconnect`) or an
        // explicit network-restored notification may do that.
        if next == ConnectionState::Connected {
            self.notify_connectivity(host_id);
        }
        Ok(())
    }

    /// Wake every reconnect backoff sleeping for `host_id`.
    ///
    /// The wake only interrupts the sleep so the next attempt starts now; it
    /// never resets the backoff counter. `reset_reconnect` is what clears the
    /// counter (on a proven handshake or an explicit network-restored signal).
    pub fn notify_connectivity(&self, host_id: &str) {
        let sender = self.connectivity_sender(host_id);
        sender.send_modify(|generation| {
            *generation = generation.wrapping_add(1);
        });
    }

    /// Subscribe to connectivity wake-ups for one Host.
    ///
    /// The current generation is delivered by the initial value; callers wait
    /// on [`tokio::sync::watch::Receiver::changed`] to observe a wake raised
    /// after the subscription.
    pub fn subscribe_connectivity(&self, host_id: &str) -> tokio::sync::watch::Receiver<u64> {
        self.connectivity_sender(host_id).subscribe()
    }

    #[cfg(test)]
    pub fn connectivity_generation(&self, host_id: &str) -> u64 {
        *self.connectivity_sender(host_id).borrow()
    }

    /// Drop the per-Host connectivity channels when the Host runtime set is
    /// cleared. A Host that no longer exists cannot report itself usable, so
    /// keeping its channel would retain one entry per forgotten Host for the
    /// life of the process.
    fn clear_connectivity(&self) {
        self.connectivity
            .lock()
            .expect("connectivity mutex")
            .clear();
    }

    fn connectivity_sender(&self, host_id: &str) -> tokio::sync::watch::Sender<u64> {
        self.connectivity
            .lock()
            .expect("connectivity mutex")
            .entry(host_id.to_owned())
            .or_insert_with(|| tokio::sync::watch::channel(0u64).0)
            .clone()
    }

    pub fn channel(&self, host_id: &str) -> Option<SecureChannel> {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .and_then(|host| host.channel.clone())
    }

    pub fn set_channel(&self, host_id: &str, channel: SecureChannel) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.revoked {
            return;
        }
        inner.hosts.entry(host_id.to_owned()).or_default().channel = Some(channel);
    }

    pub fn clear_channel(&self, host_id: &str) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if let Some(host) = inner.hosts.get_mut(host_id) {
            host.channel = None;
            // Capabilities and receive budgets belong to this handshake.
            host.capabilities = None;
            host.receive = None;
            host.receive_generation = None;
            host.routing_version = 0;
        }
    }

    /// Routed-source contract version negotiated on the current channel.
    ///
    /// `0` means the peer advertised no routed contract (legacy Node Host).
    pub fn routing_version(&self, host_id: &str) -> u32 {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .map_or(0, |host| host.routing_version)
    }

    pub fn set_routing_version(&self, host_id: &str, routing_version: u32) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.revoked {
            return;
        }
        inner
            .hosts
            .entry(host_id.to_owned())
            .or_default()
            .routing_version = routing_version;
    }

    /// Capabilities advertised by the current channel's `ChannelReady`.
    pub fn capabilities(&self, host_id: &str) -> Option<CapabilitySet> {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .and_then(|host| host.capabilities.clone())
    }

    pub fn set_capabilities(&self, host_id: &str, capabilities: CapabilitySet) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.revoked {
            return;
        }
        inner
            .hosts
            .entry(host_id.to_owned())
            .or_default()
            .capabilities = Some(capabilities);
    }

    /// Install the profile resolved from the client configuration. It is
    /// fixed for this process; a configuration change takes effect on restart.
    pub(crate) fn set_transport_budget(&self, budget: TransportBudget) {
        self.inner.lock().expect("runtime mutex").transport = budget;
    }

    pub(crate) fn transport_budget(&self) -> TransportBudget {
        self.inner.lock().expect("runtime mutex").transport
    }

    /// Monotonic receive-advertisement generation. A new handshake never
    /// reuses the previous generation, so a delayed advertisement is fenced.
    pub(crate) fn next_receive_generation(&self) -> u64 {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner.receive_generation = inner.receive_generation.saturating_add(1).max(1);
        inner.receive_generation
    }

    pub(crate) fn set_channel_receive(
        &self,
        host_id: &str,
        budget: TransportBudget,
        generation: u64,
    ) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.revoked {
            return;
        }
        let host = inner.hosts.entry(host_id.to_owned()).or_default();
        host.receive = Some(budget);
        host.receive_generation = Some(generation);
    }

    #[cfg(test)]
    pub(crate) fn host_receive_generation(&self, host_id: &str) -> Option<u64> {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .and_then(|host| host.receive_generation)
    }

    /// The peer's current authenticated receive budget, if a channel has
    /// completed. Senders must not exceed this directional limit.
    pub(crate) fn host_receive(&self, host_id: &str) -> Option<TransportBudget> {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .and_then(|host| host.receive)
    }

    #[cfg(test)]
    pub fn handshake_phase(&self, host_id: &str) -> HandshakePhase {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .map(|host| host.handshake_phase)
            .unwrap_or(HandshakePhase::Idle)
    }

    pub fn set_handshake_phase(&self, host_id: &str, phase: HandshakePhase) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if !inner.revoked {
            inner
                .hosts
                .entry(host_id.to_owned())
                .or_default()
                .handshake_phase = phase;
        }
    }

    #[cfg(test)]
    pub fn sync_state(&self, host_id: &str) -> SyncState {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .map(|host| host.sync)
            .unwrap_or(SyncState::Idle)
    }

    pub fn set_sync_state(&self, host_id: &str, state: SyncState) {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .entry(host_id.to_owned())
            .or_default()
            .sync = state;
    }

    #[cfg(test)]
    pub fn reconnect_count(&self, host_id: &str) -> u32 {
        self.inner
            .lock()
            .expect("runtime mutex")
            .hosts
            .get(host_id)
            .map(|host| host.reconnect_count)
            .unwrap_or(0)
    }

    pub fn reset_reconnect(&self, host_id: &str) {
        {
            let mut inner = self.inner.lock().expect("runtime mutex");
            inner
                .hosts
                .entry(host_id.to_owned())
                .or_default()
                .reconnect_count = 0;
        }
        // An explicit network-restored notification must also interrupt a
        // sleeping backoff: `NetworkRestored` is the one signal allowed to
        // clear the counter and wake the sleeper in the same step.
        self.notify_connectivity(host_id);
    }

    /// Reset the reconnect backoff counter after a watch reattaches over an
    /// existing channel without pulsing connectivity waiters.
    pub fn clear_reconnect_backoff(&self, host_id: &str) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner
            .hosts
            .entry(host_id.to_owned())
            .or_default()
            .reconnect_count = 0;
    }

    /// Schedule the next reconnect attempt and return its backoff delay.
    pub fn next_reconnect_delay(&self, host_id: &str) -> Duration {
        let mut inner = self.inner.lock().expect("runtime mutex");
        let host = inner.hosts.entry(host_id.to_owned()).or_default();
        let attempt = host.reconnect_count;
        host.reconnect_count = host.reconnect_count.saturating_add(1);
        inner.metrics.record_reconnect();
        let jitter: f64 = rand::random();
        crate::access::backoff_delay(attempt, jitter)
    }

    pub fn record_error(&self, code: &str) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner.metrics.record_error_code(code);
        if !inner.recent_errors.iter().any(|existing| existing == code) {
            inner.recent_errors.push_back(code.to_owned());
            while inner.recent_errors.len() > 8 {
                inner.recent_errors.pop_front();
            }
        }
    }

    #[cfg(test)]
    pub fn recent_errors(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("runtime mutex")
            .recent_errors
            .iter()
            .cloned()
            .collect()
    }

    pub(crate) fn bind_cloud_session(&self, session: &str) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.cloud_session.as_deref() != Some(session) {
            inner.hosts.clear();
            inner.cloud_session = Some(session.to_owned());
            self.clear_connectivity();
        }
    }

    pub(crate) fn disconnect_cloud_session_if(&self, expected: Option<&str>) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        if inner.cloud_session.as_deref() == expected {
            inner.cloud_session = None;
            inner.hosts.clear();
            self.clear_connectivity();
        }
    }

    pub(crate) fn disconnect_cloud_session(&self) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner.cloud_session = None;
        inner.hosts.clear();
        self.clear_connectivity();
    }

    /// Allow a newly stored pairing to open channels after a revocation.
    pub fn accept_pairing(&self) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner.revoked = false;
        inner.hosts.clear();
        self.clear_connectivity();
    }

    /// Stop all reconnects and discard every channel.
    pub fn revoke(&self) {
        let mut inner = self.inner.lock().expect("runtime mutex");
        inner.revoked = true;
        for host in inner.hosts.values_mut() {
            host.channel = None;
            host.capabilities = None;
            host.state = ConnectionState::Revoked;
            host.handshake_phase = HandshakePhase::Failed;
        }
        inner
            .metrics
            .record_connection(ConnectionState::Revoked.as_str());
        self.clear_connectivity();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::SecureChannel;

    fn channel() -> SecureChannel {
        SecureChannel::from_split(([1u8; 32], [2u8; 32]), "chan", "h-1", "d-1").unwrap()
    }

    #[test]
    fn allows_only_defined_connection_state_transitions() {
        use ConnectionState::*;
        assert!(Disconnected.can_transition(Connecting));
        assert!(Connecting.can_transition(Connected));
        assert!(Connected.can_transition(Reconnecting));
        assert!(Reconnecting.can_transition(Connecting));
        assert!(Connecting.can_transition(Reconnecting));
        assert!(Connected.can_transition(Offline));
        // Hub presence recovery projects Offline back to Connected without
        // tearing down the relay subscription.
        assert!(Offline.can_transition(Connected));
        assert!(Connected.can_transition(Revoked));
        assert!(!Revoked.can_transition(Connecting));
        assert!(!Disconnected.can_transition(Connected));
        assert!(!Disconnected.can_transition(Reconnecting));
    }

    #[test]
    fn rejects_connection_state_transitions_outside_the_allowed_graph() {
        let runtime = Runtime::new();
        assert_eq!(runtime.state("h"), ConnectionState::Disconnected);
        assert!(matches!(
            runtime.set_state("h", ConnectionState::Connected),
            Err(CoreError::Internal(_))
        ));
        runtime.set_state("h", ConnectionState::Connecting).unwrap();
        // A connection attempt that never subscribed ends in a reconnect.
        runtime
            .set_state("h", ConnectionState::Reconnecting)
            .unwrap();
        runtime.set_state("h", ConnectionState::Connected).unwrap();
        assert!(matches!(
            runtime.set_state("h", ConnectionState::Connecting),
            Err(CoreError::Internal(_))
        ));
        assert_eq!(runtime.state("h"), ConnectionState::Connected);
    }

    #[test]
    fn rejects_all_state_transitions_after_revocation() {
        let runtime = Runtime::new();
        runtime.set_state("h", ConnectionState::Connecting).unwrap();
        runtime.revoke();
        assert!(runtime.is_revoked());
        assert_eq!(runtime.state("h"), ConnectionState::Revoked);
        assert!(matches!(
            runtime.set_state("h", ConnectionState::Connecting),
            Err(CoreError::Revoked)
        ));
    }

    #[test]
    fn replaces_channels_on_reconnect_and_clears_them_on_disconnect() {
        let runtime = Runtime::new();
        assert!(runtime.channel("h").is_none());
        let first = channel();
        runtime.set_channel("h", first.clone());
        assert_eq!(
            runtime.channel("h").unwrap().channel_id(),
            first.channel_id()
        );
        runtime.clear_channel("h");
        assert!(runtime.channel("h").is_none());
        runtime.set_channel("h", channel());
        runtime.revoke();
        assert!(runtime.channel("h").is_none());
        // A handshake which finishes after revocation cannot reinstall a key.
        runtime.set_channel("h", channel());
        assert!(runtime.channel("h").is_none());
    }

    #[test]
    fn capabilities_belong_to_the_current_channel() {
        let runtime = Runtime::new();
        assert!(runtime.capabilities("h").is_none());
        let advertised = crate::pairing::default_capabilities();
        runtime.set_capabilities("h", advertised.clone());
        assert_eq!(runtime.capabilities("h"), Some(advertised.clone()));
        runtime.clear_channel("h");
        assert!(runtime.capabilities("h").is_none());

        runtime.set_capabilities("h", advertised.clone());
        runtime.revoke();
        assert!(runtime.capabilities("h").is_none());
        // A handshake finishing after revocation cannot advertise capabilities.
        runtime.set_capabilities("h", advertised);
        assert!(runtime.capabilities("h").is_none());
    }

    #[test]
    fn reconnect_count_and_backoff_are_bounded() {
        let runtime = Runtime::new();
        let first = runtime.next_reconnect_delay("h");
        let second = runtime.next_reconnect_delay("h");
        assert!(first <= crate::access::BACKOFF_CAP);
        assert!(second <= crate::access::BACKOFF_CAP);
        assert_eq!(runtime.reconnect_count("h"), 2);
        runtime.reset_reconnect("h");
        assert_eq!(runtime.reconnect_count("h"), 0);
        assert_eq!(runtime.reconnect_count("missing"), 0);
    }

    #[tokio::test]
    async fn a_connectivity_wake_interrupts_a_sleep_without_resetting_the_counter() {
        let runtime = std::sync::Arc::new(Runtime::new());
        // Inflate the counter so a nominal wait is the 30 s cap.
        for _ in 0..8 {
            let _ = runtime.next_reconnect_delay("h");
        }
        let before = runtime.reconnect_count("h");
        let mut wake = runtime.subscribe_connectivity("h");
        let watcher = std::sync::Arc::clone(&runtime);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            // A pure wake: it must not touch the backoff counter.
            watcher.notify_connectivity("h");
        });
        let woken = tokio::time::timeout(Duration::from_secs(2), wake.changed())
            .await
            .expect("the wake must interrupt the wait");
        assert!(woken.is_ok(), "the sender stays alive for the runtime");
        let _ = task.await;
        assert_eq!(
            runtime.reconnect_count("h"),
            before,
            "a wake interrupts the sleep but never clears backoff"
        );
        assert_eq!(runtime.connectivity_generation("h"), 1);
    }

    #[tokio::test]
    async fn a_connected_transition_wakes_the_host_and_reset_clears_the_counter() {
        let runtime = Runtime::new();
        let mut wake = runtime.subscribe_connectivity("h");
        runtime
            .set_state("h", ConnectionState::Connecting)
            .expect("connecting");
        runtime
            .set_state("h", ConnectionState::Connected)
            .expect("connected");
        tokio::time::timeout(Duration::from_secs(1), wake.changed())
            .await
            .expect("a usable transport wakes the sleeper")
            .expect("sender alive");

        let _ = runtime.next_reconnect_delay("h");
        assert_eq!(runtime.reconnect_count("h"), 1);
        let mut wake = runtime.subscribe_connectivity("h");
        runtime.reset_reconnect("h");
        assert_eq!(
            runtime.reconnect_count("h"),
            0,
            "an explicit restore resets the counter"
        );
        tokio::time::timeout(Duration::from_secs(1), wake.changed())
            .await
            .expect("an explicit restore also wakes the sleeper")
            .expect("sender alive");
    }

    #[test]
    fn connectivity_wakes_are_per_host() {
        let runtime = Runtime::new();
        let other = runtime.subscribe_connectivity("other");
        runtime.notify_connectivity("h");
        assert_eq!(runtime.connectivity_generation("h"), 1);
        assert_eq!(runtime.connectivity_generation("other"), 0);
        assert!(!other.has_changed().expect("sender alive"));
    }

    #[test]
    fn recent_errors_are_deduplicated_and_bounded() {
        let runtime = Runtime::new();
        for index in 0..12 {
            runtime.record_error(&format!("code_{index}"));
        }
        runtime.record_error("code_11");
        let errors = runtime.recent_errors();
        assert_eq!(errors.len(), 8);
        assert_eq!(errors.last().unwrap(), "code_11");
    }

    #[test]
    fn stores_and_loads_sync_state_and_cursor() {
        let runtime = Runtime::new();
        assert_eq!(runtime.sync_state("h"), SyncState::Idle);
        runtime.set_sync_state("h", SyncState::Synced);
        assert_eq!(runtime.sync_state("h"), SyncState::Synced);
        assert_eq!(runtime.handshake_phase("h"), HandshakePhase::Idle);
        runtime.set_handshake_phase("h", HandshakePhase::Msg2Received);
        assert_eq!(runtime.handshake_phase("h"), HandshakePhase::Msg2Received);
    }

    #[test]
    fn metrics_are_recorded_without_ids() {
        let runtime = Runtime::new();
        runtime.set_state("h", ConnectionState::Connecting).unwrap();
        runtime.record_error("unauthorized");
        runtime.next_reconnect_delay("h");
        let samples = runtime.metrics();
        assert!(!samples.is_empty());
        let json = serde_json::to_string(&samples).unwrap();
        assert!(!json.contains("\"h\""));
    }
}
