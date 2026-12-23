//! Single owner of Host channels and their session watches.
//!
//! Every lifecycle change goes through [`ChannelRegistry`]: a handshake
//! installs a channel, a request opens or expires it, a watch attaches to one
//! channel, and close/prune/reset/revocation remove both entries and cancel the
//! watch forwarding tasks. The registry owns both maps, so there is no second
//! location that can drift from it.
//!
//! Cleanup removes entries under one lock, then drops the lock and cancels the
//! collected watch senders. A cancelled watch task drops its event receiver,
//! which releases the Hub isolation permit deterministically instead of
//! waiting for an unrelated request.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::runtime::snapshot::{
    ChannelState as SnapshotChannelState, ChannelSummary, WatchState as SnapshotWatchState,
    WatchSummary, HOST_SOURCE,
};
use crate::transport::crypto::SecureChannel;

/// A channel that has carried no request for this long is disconnected.
pub(crate) const CHANNEL_IDLE_TTL_MS: i64 = 30 * 60_000;

/// Whether a channel currently owns any live watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChannelState {
    Idle,
    Watching,
}

/// Why a channel lookup or handshake install failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegistryError {
    UnknownChannel,
    DeviceMismatch,
    MissingGrant,
    ChannelConflict,
    StalePresence,
}

struct Channel {
    device: String,
    grant_id: String,
    secure: Arc<SecureChannel>,
    /// The client advertised `ChannelHello.catalog_changed_events`, so it can
    /// decode the additive `HostCatalogChanged` payload. Older clients reject
    /// an event whose payload carries only that field, so they must never
    /// receive one.
    catalog_changed_events: bool,
    opened_at_unix_ms: i64,
    last_used_unix_ms: i64,
    last_activity_unix_ms: i64,
    state: ChannelState,
    session: Option<(String, String)>,
}

/// One channel installation request: the authenticated identity bound at
/// `FINISH` plus the client capabilities captured from `ChannelHello`.
pub(crate) struct ChannelInstall {
    pub channel_id: String,
    pub device: String,
    pub grant_id: String,
    pub secure: Arc<SecureChannel>,
    pub catalog_changed_events: bool,
}

struct Watch {
    channel_id: String,
    device: String,
    session: String,
    agent: Option<String>,
    started_unix_ms: i64,
    expires_at_unix_ms: i64,
    /// Watches this entry superseded when it was installed. Matches the
    /// replacement count reported in snapshots.
    replacements: u64,
    history_head: Option<String>,
    state_revision: u64,
    /// Wire `RunPhase` value of the state transition that produced
    /// [`Self::state_revision`]. Written under the same lock as the revision so
    /// the pair always describes one emitted state; `CheckVersions` reads the
    /// pair in one snapshot instead of sampling the adapter.
    state_run_phase: i32,
    question_interest: bool,
    cancel: oneshot::Sender<()>,
}

#[derive(Default)]
pub(crate) struct ClientPresence {
    pub(crate) connected_at: i64,
    pub(crate) last_activity: i64,
    pub(crate) agents: BTreeSet<String>,
    pub(crate) sessions: BTreeSet<String>,
    pub(crate) watches: usize,
}

#[derive(Default)]
struct State {
    channels: HashMap<String, Channel>,
    watches: HashMap<String, Watch>,
    /// Watches removed by [`ChannelRegistry::prepare_watch`] for one Device
    /// session, waiting for the replacement watch to be installed. The next
    /// install consumes the count so the surviving watch reports how many
    /// baselines it replaced.
    prepared_replacements: HashMap<(String, String), u64>,
    offline_epochs: HashMap<String, u64>,
}

/// The only owner of channel and watch state.
#[derive(Default)]
pub(crate) struct ChannelRegistry {
    inner: Mutex<State>,
}

impl ChannelRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Return every catalog-capable Noise channel currently connected.
    ///
    /// Multiple channels for one Device can coexist (for example an active
    /// watch channel and a separate command connection), and each connection
    /// only observes frames sealed for its own channel, so the broadcast goes
    /// to all of them. A Device that did not advertise
    /// `catalog_changed_events` in its `ChannelHello` is omitted; the Hub must
    /// not send it a payload variant its reader treats as a fatal malformed
    /// event.
    pub(crate) fn catalog_event_channels(&self) -> Vec<(String, Arc<SecureChannel>)> {
        let state = self.lock();
        state
            .channels
            .values()
            .filter(|channel| channel.catalog_changed_events)
            .map(|channel| (channel.device.clone(), Arc::clone(&channel.secure)))
            .collect()
    }

    /// Whether at least one authenticated Device channel is currently connected.
    ///
    /// The catalog reconciler uses this liveness gate so an idle Host performs
    /// no local polling, while still reconciling for older clients that did not
    /// advertise catalog events. Catalog notification fan-out remains gated
    /// separately by [`Self::catalog_event_channels`].
    pub(crate) fn has_connected_device_channel(&self) -> bool {
        !self.lock().channels.is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Install a completed handshake.
    ///
    /// Reusing a channel id replaces that channel only. Other channels for the
    /// same Device are reclaimed only while idle: a sibling with a live watch
    /// keeps its own connection, so a send and an observation can coexist.
    #[cfg(test)]
    pub(crate) fn install(&self, install: ChannelInstall, now: i64) -> Result<(), RegistryError> {
        self.install_inner(install, now, None)
    }

    /// Install only if the Device has not gone offline since the handshake
    /// opened. Presence and installation share the registry lock, so an offline
    /// transition cannot slide between the check and the insert.
    pub(crate) fn install_fenced(
        &self,
        install: ChannelInstall,
        now: i64,
        offline_epoch: u64,
    ) -> Result<(), RegistryError> {
        self.install_inner(install, now, Some(offline_epoch))
    }

    fn install_inner(
        &self,
        install: ChannelInstall,
        now: i64,
        expected_offline_epoch: Option<u64>,
    ) -> Result<(), RegistryError> {
        let ChannelInstall {
            channel_id,
            device,
            grant_id,
            secure,
            catalog_changed_events,
        } = install;
        let channel_id = channel_id.as_str();
        let device = device.as_str();
        let mut state = self.lock();
        if expected_offline_epoch.is_some_and(|expected| {
            state.offline_epochs.get(device).copied().unwrap_or(0) != expected
        }) {
            return Err(RegistryError::StalePresence);
        }
        if state
            .channels
            .get(channel_id)
            .is_some_and(|channel| channel.device != device)
        {
            return Err(RegistryError::ChannelConflict);
        }
        let mut cancelled = Vec::new();
        if state.channels.remove(channel_id).is_some() {
            cancelled.extend(take_channel_watches(&mut state, channel_id));
        }
        let idle_siblings: Vec<String> = state
            .channels
            .iter()
            .filter(|(id, channel)| {
                id.as_str() != channel_id
                    && channel.device == device
                    && (channel.state == ChannelState::Idle || channel.secure.rotation_required())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for sibling in idle_siblings {
            state.channels.remove(&sibling);
            cancelled.extend(take_channel_watches(&mut state, &sibling));
        }
        state.channels.insert(
            channel_id.to_string(),
            Channel {
                device: device.to_string(),
                grant_id,
                secure,
                catalog_changed_events,
                opened_at_unix_ms: now,
                last_used_unix_ms: now,
                last_activity_unix_ms: now,
                state: ChannelState::Idle,
                session: None,
            },
        );
        drop(state);
        cancel_watches(cancelled);
        Ok(())
    }

    pub(crate) fn offline_epoch(&self, device: &str) -> u64 {
        self.lock().offline_epochs.get(device).copied().unwrap_or(0)
    }

    pub(crate) fn contains(&self, channel_id: &str) -> bool {
        self.lock().channels.contains_key(channel_id)
    }

    /// Resolve a channel for an encrypted request and refresh its idle lease.
    pub(crate) fn open_channel(
        &self,
        channel_id: &str,
        device: &str,
        now: i64,
    ) -> Result<Arc<SecureChannel>, RegistryError> {
        let mut state = self.lock();
        let secure = {
            let Some(channel) = state.channels.get_mut(channel_id) else {
                return Err(RegistryError::UnknownChannel);
            };
            if channel.device != device {
                return Err(RegistryError::DeviceMismatch);
            }
            if channel.grant_id.is_empty() {
                return Err(RegistryError::MissingGrant);
            }
            channel.last_used_unix_ms = now.max(channel.last_used_unix_ms);
            channel.last_activity_unix_ms = now.max(channel.last_activity_unix_ms);
            Arc::clone(&channel.secure)
        };
        // A connection-bound watch ends with its channel, so activity on the
        // channel extends the same deadline for its watches.
        let deadline = now.saturating_add(CHANNEL_IDLE_TTL_MS);
        for watch in state
            .watches
            .values_mut()
            .filter(|watch| watch.channel_id == channel_id)
        {
            watch.expires_at_unix_ms = deadline;
        }
        Ok(secure)
    }

    /// Resolve the channel that owns a watch without touching its lease. The
    /// enclosing encrypted request already refreshed it.
    pub(crate) fn channel_for_watch(
        &self,
        channel_id: &str,
        device: &str,
    ) -> Result<Arc<SecureChannel>, RegistryError> {
        let state = self.lock();
        let Some(channel) = state.channels.get(channel_id) else {
            return Err(RegistryError::UnknownChannel);
        };
        if channel.device != device {
            return Err(RegistryError::DeviceMismatch);
        }
        Ok(Arc::clone(&channel.secure))
    }

    /// Release the previous watch for one Device session before a replacement
    /// asks the Hub for another permit. Returns how many watches were
    /// superseded so the caller can count the replacement once.
    pub(crate) fn prepare_watch(&self, device: &str, session: &str) -> usize {
        let mut state = self.lock();
        let ids: Vec<String> = state
            .watches
            .iter()
            .filter(|(_, watch)| watch.device == device && watch.session == session)
            .map(|(id, _)| id.clone())
            .collect();
        let mut cancelled = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(watch) = state.watches.remove(&id) {
                refresh_channel_state(&mut state, &watch.channel_id);
                cancelled.push(watch);
            }
        }
        let replaced = cancelled.len() as u64;
        if replaced > 0 {
            *state
                .prepared_replacements
                .entry((device.to_string(), session.to_string()))
                .or_insert(0) += replaced;
        }
        drop(state);
        cancel_watches(cancelled);
        replaced as usize
    }

    /// Roll back a [`prepare_watch`](Self::prepare_watch) whose replacement
    /// never installed. The superseded watches are already cancelled, but
    /// their count must not be inherited by a later, unrelated watch.
    pub(crate) fn abort_prepared_watch(&self, device: &str, session: &str, prepared: usize) {
        if prepared == 0 {
            return;
        }
        let mut state = self.lock();
        let key = (device.to_string(), session.to_string());
        let remove = match state.prepared_replacements.get_mut(&key) {
            Some(count) => {
                *count = count.saturating_sub(prepared as u64);
                *count == 0
            }
            None => false,
        };
        if remove {
            state.prepared_replacements.remove(&key);
        }
    }

    /// Install a watch after its Hub stream started.
    ///
    /// The channel and Device are re-checked under the same lock as insertion,
    /// so a reconnect that replaced the channel during the Hub watch setup
    /// cannot revive an observation of a dead connection.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_watch(
        &self,
        watch_id: String,
        channel_id: &str,
        device: &str,
        session: &str,
        now: i64,
        run_phase: i32,
        cancel: oneshot::Sender<()>,
    ) -> Result<usize, RegistryError> {
        let mut state = self.lock();
        let Some(channel) = state.channels.get_mut(channel_id) else {
            return Err(RegistryError::UnknownChannel);
        };
        if channel.device != device {
            return Err(RegistryError::DeviceMismatch);
        }
        channel.last_used_unix_ms = now.max(channel.last_used_unix_ms);
        channel.last_activity_unix_ms = now.max(channel.last_activity_unix_ms);
        channel.state = ChannelState::Watching;
        let channel_session_agent = channel
            .session
            .as_ref()
            .filter(|(target, _)| target == session)
            .map(|(_, agent)| agent.clone());
        let prepared = state
            .prepared_replacements
            .remove(&(device.to_string(), session.to_string()))
            .unwrap_or(0);
        let replaced: Vec<String> = state
            .watches
            .iter()
            .filter(|(id, watch)| {
                id.as_str() == watch_id || (watch.device == device && watch.session == session)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut cancelled = Vec::with_capacity(replaced.len());
        let mut affected_channels = Vec::with_capacity(replaced.len());
        for id in replaced {
            if let Some(watch) = state.watches.remove(&id) {
                affected_channels.push(watch.channel_id.clone());
                cancelled.push(watch);
            }
        }
        let replacements = prepared + cancelled.len() as u64;
        state.watches.insert(
            watch_id,
            Watch {
                channel_id: channel_id.to_string(),
                device: device.to_string(),
                session: session.to_string(),
                agent: channel_session_agent,
                started_unix_ms: now,
                expires_at_unix_ms: now.saturating_add(CHANNEL_IDLE_TTL_MS),
                replacements,
                history_head: None,
                state_revision: 0,
                state_run_phase: run_phase,
                question_interest: false,
                cancel,
            },
        );
        // A superseded watch may have lived on another channel. Recompute that
        // channel under the same lock so it does not stay Watching with zero
        // watches until the idle TTL expires.
        for affected in affected_channels {
            refresh_channel_state(&mut state, &affected);
        }
        let replaced = cancelled.len();
        drop(state);
        cancel_watches(cancelled);
        Ok(replaced)
    }

    pub(crate) fn associate_session(&self, channel_id: &str, session: &str, agent: String) {
        if let Some(channel) = self.lock().channels.get_mut(channel_id) {
            channel.session = Some((session.to_string(), agent));
        }
    }

    pub(crate) fn note_watch_delivery(&self, watch_id: &str, now: i64) {
        let mut state = self.lock();
        if let Some(watch) = state.watches.get(watch_id) {
            let channel_id = watch.channel_id.clone();
            if let Some(channel) = state.channels.get_mut(&channel_id) {
                channel.last_activity_unix_ms = channel.last_activity_unix_ms.max(now);
            }
        }
    }

    pub(crate) fn note_watch_history(&self, watch_id: &str, head: String) {
        if let Some(watch) = self.lock().watches.get_mut(watch_id) {
            watch.history_head = Some(head);
        }
    }

    pub(crate) fn set_watch_question_interest(&self, watch_id: &str) {
        if let Some(watch) = self.lock().watches.get_mut(watch_id) {
            watch.question_interest = true;
        }
    }

    pub(crate) fn watch_question_interest(&self, watch_id: &str) -> bool {
        self.lock()
            .watches
            .get(watch_id)
            .is_some_and(|watch| watch.question_interest)
    }

    pub(crate) fn watch_history_head(&self, watch_id: &str) -> Option<String> {
        self.lock().watches.get(watch_id)?.history_head.clone()
    }

    /// Advance the watch state revision and record the run phase that the new
    /// revision describes, under one lock.
    ///
    /// The revision and its phase are one unit: a reader that sees revision `n`
    /// sees the phase emitted with `n`. Returns `None` once the watch is gone
    /// (replaced, unwatched or revoked), so the caller never emits into, or
    /// reports state for, a released watch.
    pub(crate) fn advance_watch_state(&self, watch_id: &str, run_phase: i32) -> Option<u64> {
        let mut state = self.lock();
        let watch = state.watches.get_mut(watch_id)?;
        watch.state_revision = watch.state_revision.saturating_add(1);
        watch.state_run_phase = run_phase;
        Some(watch.state_revision)
    }

    /// Advance the watch state revision while preserving the current run phase,
    /// used for state transitions like approval changes that do not alter run
    /// phase but require clients to refresh their bounded approval list.
    pub(crate) fn advance_watch_revision(&self, watch_id: &str) -> Option<(u64, i32)> {
        let mut state = self.lock();
        let watch = state.watches.get_mut(watch_id)?;
        watch.state_revision = watch.state_revision.saturating_add(1);
        Some((watch.state_revision, watch.state_run_phase))
    }

    /// Read the last emitted `(revision, run phase)` pair in one snapshot.
    ///
    /// Because [`Self::advance_watch_state`] writes both fields under one lock,
    /// the pair can never mix two transitions.
    pub(crate) fn watch_state_snapshot(&self, watch_id: &str) -> Option<(u64, i32)> {
        self.lock()
            .watches
            .get(watch_id)
            .map(|watch| (watch.state_revision, watch.state_run_phase))
    }

    pub(crate) fn connected_client_count(&self) -> usize {
        self.lock()
            .channels
            .values()
            .map(|channel| &channel.device)
            .collect::<HashSet<_>>()
            .len()
    }

    pub(crate) fn agent_client_counts(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for client in self.client_presence().into_values() {
            for agent in client.agents {
                *counts.entry(agent).or_insert(0) += 1;
            }
        }
        counts
    }

    /// Devices with an unexpired Session observation lease.
    pub(crate) fn observing_device_ids(&self, now: i64) -> Vec<String> {
        self.lock()
            .watches
            .values()
            .filter(|watch| watch.expires_at_unix_ms > now)
            .map(|watch| watch.device.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn client_presence(&self) -> BTreeMap<String, ClientPresence> {
        let state = self.lock();
        let mut clients = BTreeMap::<String, ClientPresence>::new();
        for channel in state.channels.values() {
            let client = clients
                .entry(channel.device.clone())
                .or_insert_with(|| ClientPresence {
                    connected_at: channel.opened_at_unix_ms,
                    last_activity: channel.last_activity_unix_ms,
                    ..Default::default()
                });
            client.connected_at = client.connected_at.min(channel.opened_at_unix_ms);
            client.last_activity = client.last_activity.max(channel.last_activity_unix_ms);
            if let Some((session, agent)) = &channel.session {
                client.sessions.insert(session.clone());
                client.agents.insert(agent.clone());
            }
        }
        for watch in state.watches.values() {
            if let Some(client) = clients.get_mut(&watch.device) {
                client.watches += 1;
                client.sessions.insert(watch.session.clone());
                client.agents.extend(watch.agent.iter().cloned());
            }
        }
        clients
    }

    /// Display-safe snapshot of the live channels and watches.
    ///
    /// Ids are Host-local opaque values. The Device id, grant id and channel
    /// keys never leave the registry.
    pub(crate) fn summaries(&self) -> (Vec<ChannelSummary>, Vec<WatchSummary>) {
        let state = self.lock();
        let mut per_channel: HashMap<&str, usize> = HashMap::new();
        for watch in state.watches.values() {
            *per_channel.entry(watch.channel_id.as_str()).or_insert(0) += 1;
        }
        let channels = state
            .channels
            .iter()
            .map(|(id, channel)| ChannelSummary {
                id: id.clone(),
                source: HOST_SOURCE.to_string(),
                state: SnapshotChannelState::Open,
                watches: per_channel.get(id.as_str()).copied().unwrap_or(0),
                opened_unix_ms: channel.opened_at_unix_ms,
                last_activity_unix_ms: Some(channel.last_activity_unix_ms),
            })
            .collect();
        let watches = state
            .watches
            .iter()
            .map(|(id, watch)| WatchSummary {
                id: id.clone(),
                channel: watch.channel_id.clone(),
                source: HOST_SOURCE.to_string(),
                state: SnapshotWatchState::Active,
                replacements: watch.replacements,
                started_unix_ms: watch.started_unix_ms,
            })
            .collect();
        (channels, watches)
    }

    /// Find the live watch for one Device/channel/session.
    pub(crate) fn watch_for(
        &self,
        device: &str,
        channel_id: &str,
        session: &str,
    ) -> Option<String> {
        self.lock()
            .watches
            .iter()
            .find(|(_, watch)| {
                watch.device == device && watch.channel_id == channel_id && watch.session == session
            })
            .map(|(id, _)| id.clone())
    }

    /// Remove one watch. `device` scopes an explicit unwatch; a forwarding
    /// task that ended on its own passes `None` and only removes itself.
    pub(crate) fn remove_watch(&self, watch_id: &str, device: Option<&str>) -> bool {
        let mut state = self.lock();
        if state
            .watches
            .get(watch_id)
            .is_some_and(|watch| device.is_some_and(|device| watch.device != device))
        {
            return false;
        }
        let Some(watch) = state.watches.remove(watch_id) else {
            return false;
        };
        refresh_channel_state(&mut state, &watch.channel_id);
        drop(state);
        cancel_watches(vec![watch]);
        true
    }

    /// Close one channel and every watch bound to it.
    ///
    /// Production removal runs through `prune`, `reset` or `revoke_devices`;
    /// tests use this seam to prove that closing one channel is scoped to that
    /// channel.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn close_channel(&self, channel_id: &str) {
        let mut state = self.lock();
        let device = state
            .channels
            .remove(channel_id)
            .map(|channel| channel.device);
        if let Some(device) = device {
            prune_prepared_for_device(&mut state, &device);
        }
        let cancelled = take_channel_watches(&mut state, channel_id);
        drop(state);
        cancel_watches(cancelled);
    }

    /// Drop all channels and watches, as required by a WebSocket reconnect.
    pub(crate) fn reset(&self) {
        let mut state = self.lock();
        let channels = std::mem::take(&mut state.channels);
        let watches = std::mem::take(&mut state.watches);
        state.prepared_replacements.clear();
        drop(state);
        drop(channels);
        cancel_watches(watches.into_values().collect());
    }

    /// Drop every channel and watch for revoked devices.
    pub(crate) fn revoke_devices(&self, devices: &[String]) {
        let mut state = self.lock();
        for device in devices {
            let epoch = state.offline_epochs.entry(device.clone()).or_insert(0);
            *epoch = epoch.wrapping_add(1);
        }
        let revoked_channels: Vec<String> = state
            .channels
            .iter()
            .filter(|(_, channel)| devices.contains(&channel.device))
            .map(|(id, _)| id.clone())
            .collect();
        for channel_id in revoked_channels {
            state.channels.remove(&channel_id);
        }
        state
            .prepared_replacements
            .retain(|(device, _), _| !devices.contains(device));
        let revoked: Vec<String> = state
            .watches
            .iter()
            .filter(|(_, watch)| {
                devices.contains(&watch.device) || !state.channels.contains_key(&watch.channel_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut cancelled = Vec::with_capacity(revoked.len());
        for id in revoked {
            if let Some(watch) = state.watches.remove(&id) {
                cancelled.push(watch);
            }
        }
        drop(state);
        cancel_watches(cancelled);
    }

    /// Reap expired watches and idle channels in one cleanup pass.
    pub(crate) fn prune(&self, now: i64) {
        let mut state = self.lock();
        let mut cancelled = Vec::new();
        let expired_watches: Vec<String> = state
            .watches
            .iter()
            .filter(|(_, watch)| watch.expires_at_unix_ms <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_watches {
            if let Some(watch) = state.watches.remove(&id) {
                refresh_channel_state(&mut state, &watch.channel_id);
                cancelled.push(watch);
            }
        }
        let expired_channels: Vec<String> = state
            .channels
            .iter()
            .filter(|(_, channel)| {
                now.saturating_sub(channel.last_used_unix_ms) >= CHANNEL_IDLE_TTL_MS
            })
            .map(|(id, _)| id.clone())
            .collect();
        for channel_id in expired_channels {
            state.channels.remove(&channel_id);
            cancelled.extend(take_channel_watches(&mut state, &channel_id));
        }
        // A prepared replacement whose channel is gone can never install. Drop
        // its count so it cannot be inherited by a later watch.
        let active_devices: std::collections::HashSet<String> =
            state.channels.values().map(|c| c.device.clone()).collect();
        state
            .prepared_replacements
            .retain(|(device, _), _| active_devices.contains(device));
        drop(state);
        cancel_watches(cancelled);
    }

    #[cfg(test)]
    pub(crate) fn channel_count(&self) -> usize {
        self.lock().channels.len()
    }

    #[cfg(test)]
    pub(crate) fn active_watch_ids(&self) -> Vec<String> {
        self.lock().watches.keys().cloned().collect()
    }

    #[cfg(test)]
    pub(crate) fn channel_state(&self, channel_id: &str) -> Option<ChannelState> {
        self.lock()
            .channels
            .get(channel_id)
            .map(|channel| channel.state)
    }

    #[cfg(test)]
    pub(crate) fn has_channel(&self, channel_id: &str) -> bool {
        self.lock().channels.contains_key(channel_id)
    }

    #[cfg(test)]
    pub(crate) fn expire_channel_for_test(&self, channel_id: &str, now: i64) {
        let mut state = self.lock();
        let Some(channel) = state.channels.get_mut(channel_id) else {
            return;
        };
        channel.last_used_unix_ms = now - CHANNEL_IDLE_TTL_MS - 1;
        for watch in state
            .watches
            .values_mut()
            .filter(|watch| watch.channel_id == channel_id)
        {
            watch.expires_at_unix_ms = now - 1;
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn prune_prepared_for_device(state: &mut State, device: &str) {
    if !state
        .channels
        .values()
        .any(|channel| channel.device == device)
    {
        state
            .prepared_replacements
            .retain(|(prepared_device, _), _| prepared_device != device);
    }
}

fn take_channel_watches(state: &mut State, channel_id: &str) -> Vec<Watch> {
    let ids: Vec<String> = state
        .watches
        .iter()
        .filter(|(_, watch)| watch.channel_id == channel_id)
        .map(|(id, _)| id.clone())
        .collect();
    ids.into_iter()
        .filter_map(|id| state.watches.remove(&id))
        .collect()
}

fn refresh_channel_state(state: &mut State, channel_id: &str) {
    let watching = state
        .watches
        .values()
        .any(|watch| watch.channel_id == channel_id);
    if let Some(channel) = state.channels.get_mut(channel_id) {
        channel.state = if watching {
            ChannelState::Watching
        } else {
            ChannelState::Idle
        };
    }
}

fn cancel_watches(watches: Vec<Watch>) {
    for watch in watches {
        let _ = watch.cancel.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::crypto::ChannelKeys;

    fn channel(id: &str) -> Arc<SecureChannel> {
        Arc::new(SecureChannel::new(
            id,
            ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
        ))
    }

    fn install(registry: &ChannelRegistry, id: &str, device: &str, now: i64) {
        registry
            .install(
                ChannelInstall {
                    channel_id: id.to_string(),
                    device: device.to_string(),
                    grant_id: format!("grant-{id}"),
                    secure: channel(id),
                    catalog_changed_events: true,
                },
                now,
            )
            .unwrap();
    }

    fn watch(
        registry: &ChannelRegistry,
        watch_id: &str,
        channel_id: &str,
        device: &str,
        session: &str,
        now: i64,
    ) -> oneshot::Receiver<()> {
        let (cancel, receiver) = oneshot::channel();
        registry
            .install_watch(
                watch_id.to_string(),
                channel_id,
                device,
                session,
                now,
                whalerein_proto::RunPhase::Idle as i32,
                cancel,
            )
            .unwrap();
        receiver
    }

    #[test]
    fn same_channel_id_replaces_only_itself() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        install(&registry, "b", "tablet", 1);

        install(&registry, "a", "phone", 2);

        assert!(registry.has_channel("a"));
        assert!(registry.has_channel("b"));
        assert_eq!(registry.channel_count(), 2);
    }

    #[test]
    fn connected_device_channel_predicate_tracks_any_channel() {
        let registry = ChannelRegistry::new();
        assert!(!registry.has_connected_device_channel());
        install(&registry, "a", "phone", 1);
        assert!(registry.has_connected_device_channel());
        install(&registry, "b", "tablet", 1);
        assert!(registry.has_connected_device_channel());
    }

    #[test]
    fn reconnecting_same_id_releases_its_own_watch() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        let mut cancelled = watch(&registry, "w", "a", "phone", "s1", 1);

        install(&registry, "a", "phone", 2);

        assert!(cancelled.try_recv().is_ok(), "the old watch is cancelled");
        assert!(registry.active_watch_ids().is_empty());
        assert_eq!(registry.channel_state("a"), Some(ChannelState::Idle));
    }

    #[test]
    fn reconnect_reclaims_idle_siblings_but_not_a_watched_sibling() {
        let registry = ChannelRegistry::new();
        install(&registry, "watched", "phone", 1);
        let mut cancelled = watch(&registry, "w", "watched", "phone", "s1", 1);
        install(&registry, "idle", "phone", 1);

        install(&registry, "new", "phone", 2);

        assert!(
            !registry.has_channel("idle"),
            "an idle sibling is reclaimed"
        );
        assert!(
            registry.has_channel("watched"),
            "a sibling with a live watch survives"
        );
        assert_eq!(registry.active_watch_ids(), vec!["w".to_string()]);
        assert!(cancelled.try_recv().is_err(), "the watch is still live");
        assert_eq!(
            registry.channel_state("watched"),
            Some(ChannelState::Watching)
        );
    }

    #[test]
    fn close_channel_removes_every_watch_and_channel() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        install(&registry, "b", "tablet", 1);
        let mut first = watch(&registry, "w1", "a", "phone", "s1", 1);
        let mut second = watch(&registry, "w2", "a", "phone", "s2", 1);
        let mut sibling = watch(&registry, "w3", "b", "tablet", "s1", 1);

        registry.close_channel("a");

        assert!(!registry.has_channel("a"));
        assert!(first.try_recv().is_ok());
        assert!(second.try_recv().is_ok());
        assert_eq!(registry.active_watch_ids(), vec!["w3".to_string()]);
        assert!(registry.watch_for("tablet", "b", "s1").is_some());
        assert!(
            sibling.try_recv().is_err(),
            "another channel keeps its watch"
        );
    }

    #[test]
    fn a_replacement_watch_supersedes_the_same_device_session() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        let mut first = watch(&registry, "w1", "a", "phone", "s1", 1);

        let mut second = watch(&registry, "w2", "a", "phone", "s1", 2);

        assert!(first.try_recv().is_ok(), "the old watch is cancelled");
        assert_eq!(registry.active_watch_ids(), vec!["w2".to_string()]);
        assert!(second.try_recv().is_err());
    }

    #[test]
    fn a_superseded_sibling_watch_returns_its_channel_to_idle() {
        let registry = ChannelRegistry::new();
        install(&registry, "first", "phone", 1);
        let mut superseded = watch(&registry, "w1", "first", "phone", "s1", 1);
        install(&registry, "second", "phone", 2);
        assert_eq!(
            registry.channel_state("first"),
            Some(ChannelState::Watching)
        );
        assert_eq!(registry.channel_state("second"), Some(ChannelState::Idle));

        // The replacement lands on a sibling channel. The old channel must
        // stop advertising a watch the moment its last watch is superseded.
        let _replacement = watch(&registry, "w2", "second", "phone", "s1", 3);

        assert!(superseded.try_recv().is_ok(), "the old watch is cancelled");
        assert_eq!(registry.channel_state("first"), Some(ChannelState::Idle));
        assert_eq!(
            registry.channel_state("second"),
            Some(ChannelState::Watching)
        );
        assert!(registry.watch_for("phone", "first", "s1").is_none());
        assert_eq!(
            registry.watch_for("phone", "second", "s1"),
            Some("w2".to_string())
        );
    }

    #[test]
    fn summaries_report_the_replacement_count() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        let _first = watch(&registry, "w1", "a", "phone", "s1", 1);
        let _second = watch(&registry, "w2", "a", "phone", "s1", 2);

        let (_channels, watches) = registry.summaries();

        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].id, "w2");
        assert_eq!(watches[0].replacements, 1);
    }

    #[test]
    fn an_aborted_replacement_does_not_report_a_replacement_later() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        let _first = watch(&registry, "w1", "a", "phone", "s1", 1);

        // The replacement never installs (for example the Hub permit or the
        // channel check fails). Its prepared count must be rolled back instead
        // of being inherited by the next successful watch.
        let prepared = registry.prepare_watch("phone", "s1");
        assert_eq!(prepared, 1);
        registry.abort_prepared_watch("phone", "s1", prepared);

        let _second = watch(&registry, "w2", "a", "phone", "s1", 2);
        let (_channels, watches) = registry.summaries();
        assert_eq!(watches.len(), 1);
        assert_eq!(
            watches[0].replacements, 0,
            "an aborted replacement must not be reported by a later watch"
        );

        // Closing the owning channel also prunes a prepared replacement, so a
        // fresh channel cannot count a replacement that never happened.
        let prepared = registry.prepare_watch("phone", "s1");
        assert_eq!(prepared, 1);
        registry.close_channel("a");
        install(&registry, "b", "phone", 3);
        let _third = watch(&registry, "w3", "b", "phone", "s1", 3);
        let (_channels, watches) = registry.summaries();
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].replacements, 0);
    }

    #[test]
    fn prune_releases_expired_watches_and_channels() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 100);
        let mut cancelled = watch(&registry, "w", "a", "phone", "s1", 100);
        let expiry = 100 + CHANNEL_IDLE_TTL_MS;
        assert_eq!(registry.observing_device_ids(expiry - 1), ["phone"]);
        assert!(registry.observing_device_ids(expiry).is_empty());
        registry.expire_channel_for_test("a", 100 + CHANNEL_IDLE_TTL_MS);

        registry.prune(100 + CHANNEL_IDLE_TTL_MS);

        assert!(cancelled.try_recv().is_ok());
        assert_eq!(registry.channel_count(), 0);
        assert!(registry.active_watch_ids().is_empty());
    }

    #[test]
    fn revocation_releases_channels_and_watches() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        install(&registry, "b", "tablet", 1);
        let mut revoked = watch(&registry, "w1", "a", "phone", "s1", 1);
        let mut kept = watch(&registry, "w2", "b", "tablet", "s1", 1);

        registry.revoke_devices(&["phone".to_string()]);

        assert!(revoked.try_recv().is_ok());
        assert!(!registry.has_channel("a"));
        assert!(registry.has_channel("b"));
        assert!(kept.try_recv().is_err());
    }

    #[test]
    fn reset_releases_all_watches() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        install(&registry, "b", "tablet", 1);
        let mut first = watch(&registry, "w1", "a", "phone", "s1", 1);
        let mut second = watch(&registry, "w2", "b", "tablet", "s1", 1);

        registry.reset();

        assert!(first.try_recv().is_ok());
        assert!(second.try_recv().is_ok());
        assert_eq!(registry.channel_count(), 0);
        assert!(registry.active_watch_ids().is_empty());
    }

    #[test]
    fn watch_state_snapshot_pairs_each_revision_with_its_run_phase() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 1);
        let _w = watch(&registry, "w1", "a", "phone", "s1", 1);

        // The baseline install starts at revision 0 with its run phase.
        assert_eq!(
            registry.watch_state_snapshot("w1"),
            Some((0, whalerein_proto::RunPhase::Idle as i32))
        );
        // Each advance bumps the revision and records that revision's phase.
        assert_eq!(
            registry.advance_watch_state("w1", whalerein_proto::RunPhase::Running as i32),
            Some(1)
        );
        assert_eq!(
            registry.watch_state_snapshot("w1"),
            Some((1, whalerein_proto::RunPhase::Running as i32)),
            "the revision and its phase are stored as one coherent pair"
        );
        assert_eq!(
            registry.advance_watch_state("w1", whalerein_proto::RunPhase::Idle as i32),
            Some(2)
        );
        assert_eq!(
            registry.watch_state_snapshot("w1"),
            Some((2, whalerein_proto::RunPhase::Idle as i32))
        );
        assert_eq!(registry.watch_state_snapshot("missing"), None);
        assert_eq!(registry.advance_watch_state("missing", 0), None);
    }

    #[test]
    fn summaries_hide_identity_and_count_live_watches() {
        let registry = ChannelRegistry::new();
        install(&registry, "a", "phone", 100);
        install(&registry, "b", "tablet", 200);
        let _first = watch(&registry, "w1", "a", "phone", "s1", 110);
        let _second = watch(&registry, "w2", "a", "phone", "s2", 120);

        let (channels, watches) = registry.summaries();

        assert_eq!(channels.len(), 2);
        let channel_a = channels
            .iter()
            .find(|channel| channel.id == "a")
            .expect("channel a is summarized");
        assert_eq!(channel_a.watches, 2);
        assert_eq!(channel_a.state, SnapshotChannelState::Open);
        assert_eq!(channel_a.opened_unix_ms, 100);
        assert_eq!(watches.len(), 2);
        assert!(watches
            .iter()
            .all(|watch| watch.state == SnapshotWatchState::Active));
        let serialized = serde_json::to_string(&(channels, watches)).unwrap();
        assert!(!serialized.contains("phone"));
        assert!(!serialized.contains("tablet"));
        assert!(!serialized.contains("grant-a"));
        assert!(!serialized.contains("s1"));
    }
}
