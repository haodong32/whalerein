//! Runtime-owned reconciliation for registered agent instances.
//!
//! Discovery is passive and read-only. A registered instance, however, has an
//! owner-selected desired state (it should be usable whenever its native agent
//! is running). The registry's `connected` flag is transient and is cleared on
//! Hub restart, so the runtime supervisor owns the actual connection lifecycle
//! instead of making a UI read path mutate state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, Notify};
use tokio::task::{AbortHandle, JoinSet};
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::{Diagnostics, ErrorLayer};
use whalerein_hub::{CatalogInstance, DiscoveredSource, Hub, InstallState, OperationKind};

const TICK: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Minimum time a freshly attached child must stay alive before its restart
/// backoff resets. If it exits or is killed sooner, the supervisor backs off
/// exponentially instead of respawning every 2 seconds in a tight crash loop.
const STABILITY_WINDOW: Duration = Duration::from_secs(30);
const INVENTORY_INTERVAL: Duration = Duration::from_secs(15);
/// Interval between full multi-page inventory sweeps in steady state.
/// Intermediate ticks refresh only the first page (most recent sessions) so
/// adapters with large histories are not crawled end-to-end every 15 seconds.
const FULL_INVENTORY_INTERVAL: Duration = Duration::from_secs(300);
const MAX_INVENTORY_JOBS: usize = 4;

/// Handle that keeps one reconciliation loop alive.
pub(crate) struct SourceSupervisor {
    stop: watch::Sender<bool>,
    wake: Arc<Notify>,
}

impl SourceSupervisor {
    /// Start the reconciliation loop. The caller must already be inside a
    /// Tokio runtime, which is true for the app runtime composition and its
    /// tests.
    pub(crate) fn start(
        hub: Arc<Hub>,
        diagnostics: Arc<Diagnostics>,
        metrics: Arc<HubMetrics>,
    ) -> Self {
        let (stop, receiver) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        tokio::spawn(run(hub, diagnostics, metrics, receiver, Arc::clone(&wake)));
        Self { stop, wake }
    }

    /// Ask the loop to reconcile immediately (for example after a toggle).
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Stop the loop after its current reconciliation pass.
    pub(crate) fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

async fn run(
    hub: Arc<Hub>,
    diagnostics: Arc<Diagnostics>,
    metrics: Arc<HubMetrics>,
    mut stop: watch::Receiver<bool>,
    wake: Arc<Notify>,
) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut backoff: HashMap<(String, String), Retry> = HashMap::new();
    let mut misses: HashMap<String, u8> = HashMap::new();
    let mut inventories = InventoryPolls::default();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = wake.notified() => {}
            _ = ticker.tick() => {}
        }
        if *stop.borrow() {
            break;
        }
        if let Some(catalog) =
            reconcile(&hub, &diagnostics, &metrics, &mut backoff, &mut misses).await
        {
            inventories.schedule(&hub, &catalog, Instant::now());
        }
    }
}

#[derive(Default)]
struct InventoryPolls {
    jobs: JoinSet<()>,
    scheduled: HashMap<String, InventoryPoll>,
}

struct InventoryPoll {
    generation: u64,
    incarnation: String,
    next: Instant,
    next_full: Instant,
    job: AbortHandle,
}

impl InventoryPolls {
    fn schedule(&mut self, hub: &Arc<Hub>, catalog: &[CatalogInstance], now: Instant) {
        while self.jobs.try_join_next().is_some() {}
        let eligible: Vec<_> = catalog
            .iter()
            .filter_map(|agent| {
                if !agent.checked
                    || agent.conflict
                    || !agent
                        .capabilities
                        .iter()
                        .any(|capability| capability == OperationKind::ListSessions.wire_code())
                {
                    return None;
                }
                agent
                    .current_instance_id
                    .as_ref()
                    .map(|incarnation| (agent, incarnation))
            })
            .collect();
        let eligible_ids: HashSet<_> = eligible
            .iter()
            .map(|(agent, _)| agent.public_id.as_str())
            .collect();
        self.scheduled.retain(|id, poll| {
            if eligible_ids.contains(id.as_str()) {
                true
            } else {
                poll.job.abort();
                false
            }
        });
        for (agent, incarnation) in eligible {
            if self.jobs.len() >= MAX_INVENTORY_JOBS {
                break;
            }
            let existing = self.scheduled.get(&agent.public_id);
            if existing.is_some_and(|poll| {
                !poll.job.is_finished()
                    || (poll.generation == agent.visibility_generation
                        && poll.incarnation == *incarnation
                        && now < poll.next)
            }) {
                continue;
            }
            let full_sweep = existing.is_none_or(|poll| {
                poll.generation != agent.visibility_generation
                    || poll.incarnation != *incarnation
                    || now >= poll.next_full
            }) || !hub.inventory_present(&agent.public_id).unwrap_or(false);
            let next_full = if full_sweep {
                now + FULL_INVENTORY_INTERVAL
            } else {
                existing.map_or(now + FULL_INVENTORY_INTERVAL, |poll| poll.next_full)
            };
            let hub = Arc::clone(hub);
            let id = agent.public_id.clone();
            let job = self.jobs.spawn(async move {
                if full_sweep {
                    let _ = hub.refresh_inventory(&id).await;
                } else {
                    let _ = hub.refresh_inventory_first_page(&id).await;
                }
            });
            self.scheduled.insert(
                agent.public_id.clone(),
                InventoryPoll {
                    generation: agent.visibility_generation,
                    incarnation: incarnation.clone(),
                    next: now + INVENTORY_INTERVAL,
                    next_full,
                    job,
                },
            );
        }
    }
}

struct Retry {
    next: Instant,
    delay: Duration,
    attached_at: Option<Instant>,
}

impl Retry {
    fn new(now: Instant) -> Self {
        Self {
            next: now,
            delay: Duration::from_secs(1),
            attached_at: None,
        }
    }

    fn ready_at(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn failed_at(&mut self, now: Instant) {
        self.attached_at = None;
        self.delay = (self.delay * 2).min(MAX_BACKOFF);
        self.next = now + self.delay;
    }

    fn note_attached(&mut self, now: Instant) {
        self.attached_at = Some(now);
    }

    /// Observe that a previously attached incarnation is no longer live.
    /// Exiting within [`STABILITY_WINDOW`] triggers exponential backoff;
    /// exiting after a stable run allows an immediate single restart.
    fn note_lost_at(&mut self, now: Instant) {
        if let Some(attached_at) = self.attached_at.take() {
            if now.saturating_duration_since(attached_at) < STABILITY_WINDOW {
                self.failed_at(now);
            } else {
                self.delay = Duration::from_secs(1);
                self.next = now;
            }
        }
    }

    fn is_stable_at(&self, now: Instant) -> bool {
        self.attached_at.is_some_and(|attached_at| {
            now.saturating_duration_since(attached_at) >= STABILITY_WINDOW
        })
    }
}

async fn reconcile(
    hub: &Hub,
    diagnostics: &Diagnostics,
    metrics: &HubMetrics,
    backoff: &mut HashMap<(String, String), Retry>,
    misses: &mut HashMap<String, u8>,
) -> Option<Vec<CatalogInstance>> {
    reconcile_at(hub, diagnostics, metrics, backoff, misses, Instant::now()).await
}

async fn reconcile_at(
    hub: &Hub,
    diagnostics: &Diagnostics,
    metrics: &HubMetrics,
    backoff: &mut HashMap<(String, String), Retry>,
    misses: &mut HashMap<String, u8>,
    now: Instant,
) -> Option<Vec<CatalogInstance>> {
    let discovered = hub.discover().await.ok()?;
    let catalog = hub.owner_catalog().ok()?;
    let checked: HashSet<&str> = catalog
        .iter()
        .filter(|instance| instance.checked)
        .map(|instance| instance.public_id.as_str())
        .collect();
    // Clearing an Agent's switch resets its restart backoff so manually
    // re-enabling it always attaches immediately.
    backoff.retain(|(agent_id, _), _| checked.contains(agent_id.as_str()));

    let mut candidates: HashMap<String, Vec<_>> = HashMap::new();
    for source in &discovered {
        let agent_id = hub.agent_for_source(source);
        if reconcile_candidate(source, agent_id.as_deref(), &checked) {
            // `reconcile_candidate` only passes when the Agent id is present.
            if let Some(agent_id) = agent_id {
                candidates.entry(agent_id).or_default().push(source);
            }
        }
    }

    for instance in &catalog {
        let agent_id = &instance.public_id;
        if instance.conflict {
            let _ = hub.resolve_agent_conflict(agent_id).await;
        }
        let Some(sources) = candidates.get(agent_id) else {
            // Allow three consecutive discovery misses before marking a
            // previously active Agent offline.
            let count = misses.entry(agent_id.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= 3 && instance.availability != whalerein_hub::Availability::Offline {
                let _ = hub.mark_offline(agent_id);
            }
            continue;
        };
        misses.remove(agent_id);
        for source in sources {
            let key = (
                agent_id.clone(),
                source.candidate.endpoint.fingerprint.clone(),
            );
            if hub.has_source_incarnation(agent_id, source) {
                if backoff
                    .get(&key)
                    .is_some_and(|retry| retry.is_stable_at(now))
                {
                    backoff.remove(&key);
                }
                continue;
            }
            let retry = backoff.entry(key).or_insert_with(|| Retry::new(now));
            retry.note_lost_at(now);
            if !retry.ready_at(now) {
                continue;
            }
            match hub.attach(source).await {
                Ok(_) => {
                    retry.note_attached(now);
                }
                Err(_) => {
                    diagnostics.record_error(
                        "adapter_attach_failed",
                        ErrorLayer::Adapter,
                        None::<String>,
                        format!(
                            "the {} source could not attach; retrying",
                            source.product_key
                        ),
                    );
                    metrics.record_adapter_attach_failure();
                    metrics.record_error();
                    metrics.set_recent_errors(diagnostics.len() as u64);
                    retry.failed_at(now);
                }
            }
        }
    }
    Some(catalog)
}

/// Whether discovery offers a source the supervisor may attach.
///
/// A source that is already live is always reconciled so a newly discovered
/// running Agent registers itself. A source whose adapter owns a managed
/// runtime (`can_start`) is reconciled only while the owner has enabled it:
/// the supervisor must never lazily start a child process for an Agent the
/// owner did not turn on, but it must re-attach a checked Agent after a Hub
/// restart or after its child exited.
fn reconcile_candidate(
    source: &DiscoveredSource,
    agent_id: Option<&str>,
    checked: &HashSet<&str>,
) -> bool {
    if source.candidate.install != InstallState::Installed {
        return false;
    }
    source.candidate.live || (source.can_start && agent_id.is_some_and(|id| checked.contains(id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(live: bool, can_start: bool, install: InstallState) -> DiscoveredSource {
        DiscoveredSource {
            product_key: "synthetic".to_string(),
            can_start,
            candidate: whalerein_hub::AgentCandidate {
                product: "synthetic".to_string(),
                agent_key: "agent-a".to_string(),
                profile: "web".to_string(),
                locator: None,
                display_hint: "Synthetic".to_string(),
                instance_id: None,
                registration_key: "registration-a".to_string(),
                label: "Synthetic · web".to_string(),
                endpoint: whalerein_hub::EndpointRef {
                    fingerprint: "fingerprint-a".to_string(),
                    descriptor: String::new(),
                },
                store: whalerein_hub::StoreKind::Isolated,
                install,
                live,
            },
        }
    }

    #[test]
    fn reconcile_candidates_require_liveness_or_a_checked_startable_agent() {
        let checked: HashSet<&str> = ["public-a"].into_iter().collect();
        let unchecked: HashSet<&str> = HashSet::new();

        // A live source registers itself even before the owner enables it.
        assert!(reconcile_candidate(
            &discovered(true, false, InstallState::Installed),
            Some("public-a"),
            &unchecked
        ));

        // A managed runtime is never lazily started for an unchecked Agent.
        assert!(!reconcile_candidate(
            &discovered(false, true, InstallState::Installed),
            Some("public-a"),
            &unchecked
        ));
        assert!(!reconcile_candidate(
            &discovered(false, true, InstallState::Installed),
            None,
            &checked
        ));
        // A checked Agent is re-attached after a Hub restart or child exit.
        assert!(reconcile_candidate(
            &discovered(false, true, InstallState::Installed),
            Some("public-a"),
            &checked
        ));

        // Passive sources and non-installed candidates never qualify.
        assert!(!reconcile_candidate(
            &discovered(false, false, InstallState::Installed),
            Some("public-a"),
            &checked
        ));
        assert!(!reconcile_candidate(
            &discovered(true, true, InstallState::NotInstalled),
            Some("public-a"),
            &checked
        ));
    }

    #[tokio::test]
    async fn shared_agent_inventory_populates_and_refreshes_without_a_client_query() {
        use whalerein_hub::{
            synthetic_session, AuthorityId, HubConfig, ServiceMode, StoreKind, SyntheticAdapter,
            SyntheticInstanceSpec,
        };

        let directory = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(directory.path())).unwrap();
        hub.set_authority(
            AuthorityId::standalone("inventory-test").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "reg-a",
            "Desktop source",
            "fp-a",
            StoreKind::Isolated,
        )
        .with_session(synthetic_session("first", "First", true, true, None))]));
        hub.register_adapter(adapter.clone()).unwrap();
        let source = adapter.candidate("reg-a").unwrap();
        let instance = hub.attach_candidate("synthetic", &source).await.unwrap();
        let mut inventories = InventoryPolls::default();
        let now = Instant::now();

        inventories.schedule(&hub, &hub.owner_catalog().unwrap(), now);
        assert!(inventories.jobs.is_empty());
        hub.set_checked(&instance.public_id, true).unwrap();
        assert_eq!(hub.owner_catalog().unwrap()[0].sessions, 0);

        inventories.schedule(&hub, &hub.owner_catalog().unwrap(), now);
        inventories.jobs.join_next().await.unwrap().unwrap();
        assert_eq!(hub.owner_catalog().unwrap()[0].sessions, 1);

        adapter.set_inventory(
            "reg-a",
            vec![
                synthetic_session("first", "First", true, true, None),
                synthetic_session("second", "Second", true, true, None),
            ],
        );
        inventories.schedule(&hub, &hub.owner_catalog().unwrap(), now + TICK);
        assert!(inventories.jobs.is_empty());

        inventories.schedule(
            &hub,
            &hub.owner_catalog().unwrap(),
            now + INVENTORY_INTERVAL,
        );
        inventories.jobs.join_next().await.unwrap().unwrap();
        assert_eq!(hub.owner_catalog().unwrap()[0].sessions, 2);

        hub.set_checked(&instance.public_id, false).unwrap();
        inventories.schedule(
            &hub,
            &hub.owner_catalog().unwrap(),
            now + INVENTORY_INTERVAL,
        );
        assert!(inventories.scheduled.is_empty());
        assert!(inventories.jobs.is_empty());
    }

    #[test]
    fn retry_backoff_doubles_and_is_bounded() {
        let now = Instant::now();
        let mut retry = Retry::new(now);
        assert!(retry.ready_at(now));
        for expected in [2u64, 4, 8, 16, 30, 30] {
            retry.failed_at(now);
            assert_eq!(retry.delay, Duration::from_secs(expected));
        }
        assert!(!retry.ready_at(now));
    }

    #[test]
    fn retry_crash_loop_backs_off_until_stable_window_passes() {
        let t0 = Instant::now();
        let mut retry = Retry::new(t0);
        retry.note_attached(t0);
        assert!(!retry.is_stable_at(t0 + Duration::from_secs(10)));
        assert!(retry.is_stable_at(t0 + STABILITY_WINDOW));

        // Exiting prematurely backs off exponentially instead of respawning immediately.
        retry.note_lost_at(t0 + Duration::from_secs(5));
        assert_eq!(retry.delay, Duration::from_secs(2));
        assert!(!retry.ready_at(t0 + Duration::from_secs(6)));
        assert!(retry.ready_at(t0 + Duration::from_secs(7)));

        // A second premature exit keeps growing the delay.
        let t1 = t0 + Duration::from_secs(7);
        retry.note_attached(t1);
        retry.note_lost_at(t1 + Duration::from_secs(1));
        assert_eq!(retry.delay, Duration::from_secs(4));

        // Exiting after surviving the stability window resets backoff for an immediate restart.
        let t2 = t1 + Duration::from_secs(10);
        retry.note_attached(t2);
        retry.note_lost_at(t2 + STABILITY_WINDOW);
        assert_eq!(retry.delay, Duration::from_secs(1));
        assert!(retry.ready_at(t2 + STABILITY_WINDOW));
    }
}

#[cfg(test)]
mod reporter_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use whalerein_hub::observe::metrics::HubMetrics;
    use whalerein_hub::observe::Diagnostics;
    use whalerein_hub::{
        AdapterError, AgentAdapter, AgentCandidate, AttachedInstance, AuthorityId, Hub, HubConfig,
        InstallState, ServiceMode, StoreKind, SyntheticAdapter, SyntheticInstanceSpec,
    };

    struct FailingAttachAdapter {
        candidate: AgentCandidate,
    }

    #[async_trait]
    impl AgentAdapter for FailingAttachAdapter {
        fn product_key(&self) -> &'static str {
            "synthetic"
        }

        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            Ok(vec![self.candidate.clone()])
        }

        async fn attach(
            &self,
            _candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            Err(AdapterError::AttachmentRejected(
                "native runtime is not available".into(),
            ))
        }
    }

    #[tokio::test]
    async fn attach_failures_reach_diagnostics_and_metrics() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let state_dir = directory.path().join("hub");
        let authority = AuthorityId::standalone("supervisor-test").expect("authority");

        // Create one durable catalog row through a successful attach, then
        // reopen the Hub so the live handle is gone and the supervisor retries.
        let candidate = {
            let hub = Hub::open(HubConfig::new(&state_dir)).expect("open hub");
            hub.set_authority(authority.clone(), ServiceMode::Standalone)
                .expect("authority");
            let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
                "reg-a",
                "Instance A",
                "fp-a",
                StoreKind::Isolated,
            )
            .with_session(whalerein_hub::synthetic_session(
                "native-a",
                "Session A",
                true,
                true,
                None,
            ))]));
            hub.register_adapter(adapter.clone()).expect("adapter");
            let source = adapter.candidate("reg-a").expect("candidate");
            let instance = hub
                .attach_candidate("synthetic", &source)
                .await
                .expect("first attach succeeds");
            hub.set_checked(&instance.public_id, true).expect("checked");
            hub.close();
            source
        };

        let hub = Arc::new(Hub::open(HubConfig::new(&state_dir)).expect("reopen hub"));
        hub.set_authority(authority, ServiceMode::Standalone)
            .expect("authority");
        hub.register_adapter(Arc::new(FailingAttachAdapter {
            candidate: AgentCandidate {
                install: InstallState::Installed,
                live: true,
                ..candidate
            },
        }))
        .expect("failing adapter");

        let diagnostics = Arc::new(Diagnostics::new());
        let metrics = Arc::new(HubMetrics::new());
        let mut backoff = std::collections::HashMap::new();
        let mut misses = std::collections::HashMap::new();

        let _ = super::reconcile(&hub, &diagnostics, &metrics, &mut backoff, &mut misses).await;

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics.recent()[0].code, "adapter_attach_failed");
        assert_eq!(
            diagnostics.recent()[0].layer,
            whalerein_hub::runtime::ErrorLayer::Adapter
        );
        assert_eq!(metrics.errors_total(), 1);
        assert!(
            metrics
                .render_prometheus()
                .contains("whalerein_hub_adapter_attach_failures_total 1"),
            "{}",
            metrics.render_prometheus()
        );
    }

    /// Synthetic adapter reporting a non-live candidate whose runtime the
    /// adapter itself starts on attach, counting those attaches.
    struct CountingStartAdapter {
        inner: Arc<SyntheticAdapter>,
        attach_calls: std::sync::atomic::AtomicUsize,
    }

    impl CountingStartAdapter {
        fn attach_calls(&self) -> usize {
            self.attach_calls.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[async_trait]
    impl AgentAdapter for CountingStartAdapter {
        fn product_key(&self) -> &'static str {
            "synthetic"
        }

        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            let mut candidates = self.inner.discover().await?;
            for candidate in &mut candidates {
                // The runtime starts on attach, never during discovery.
                candidate.live = false;
            }
            Ok(candidates)
        }

        fn can_start(&self, _candidate: &AgentCandidate) -> bool {
            true
        }

        async fn attach(
            &self,
            candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            self.attach_calls
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.inner.attach(candidate).await
        }
    }

    #[tokio::test]
    async fn supervisor_starts_a_restartable_agent_only_while_it_is_checked() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let hub = Hub::open(HubConfig::new(directory.path())).expect("open hub");
        hub.set_authority(
            AuthorityId::standalone("supervisor-start-test").expect("authority"),
            ServiceMode::Standalone,
        )
        .expect("authority");
        let adapter = Arc::new(CountingStartAdapter {
            inner: Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
                "reg-a",
                "Instance A",
                "fp-a",
                StoreKind::Isolated,
            )])),
            attach_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        hub.register_adapter(adapter.clone()).expect("adapter");
        let source = hub.discover().await.expect("discovery").remove(0);
        assert!(!source.candidate.live);
        assert!(source.can_start);

        // Register the Agent once, then release the live incarnation so the
        // supervisor has to decide whether to start it again.
        let registered = hub.attach(&source).await.expect("first attach");
        hub.set_checked(&registered.public_id, false)
            .expect("unchecked");
        hub.mark_offline(&registered.public_id).expect("offline");
        assert!(!hub.has_source_incarnation(&registered.public_id, &source));

        let diagnostics = Arc::new(Diagnostics::new());
        let metrics = Arc::new(HubMetrics::new());
        let mut backoff = std::collections::HashMap::new();
        let mut misses = std::collections::HashMap::new();
        let calls_before = adapter.attach_calls();

        // Unchecked: reconcile must not spawn a child process.
        let _ = super::reconcile(&hub, &diagnostics, &metrics, &mut backoff, &mut misses).await;
        assert_eq!(
            adapter.attach_calls(),
            calls_before,
            "an unchecked restartable Agent must not be started"
        );

        // Checked: a Hub restart (or a child exit) re-attaches it.
        hub.set_checked(&registered.public_id, true)
            .expect("checked");
        let t0 = std::time::Instant::now();
        let _ =
            super::reconcile_at(&hub, &diagnostics, &metrics, &mut backoff, &mut misses, t0).await;
        assert_eq!(
            adapter.attach_calls(),
            calls_before + 1,
            "a checked restartable Agent must be re-attached"
        );
        assert!(hub.has_source_incarnation(&registered.public_id, &source));

        // If the child is killed immediately (within STABILITY_WINDOW), the
        // supervisor backs off instead of respawning on the next tick.
        hub.mark_offline(&registered.public_id).expect("offline");
        let t1 = t0 + std::time::Duration::from_secs(1);
        let _ =
            super::reconcile_at(&hub, &diagnostics, &metrics, &mut backoff, &mut misses, t1).await;
        assert_eq!(
            adapter.attach_calls(),
            calls_before + 1,
            "a premature child exit must trigger crash-loop backoff"
        );

        // Once the backoff elapses, it re-attaches.
        let t2 = t1 + std::time::Duration::from_secs(2);
        let _ =
            super::reconcile_at(&hub, &diagnostics, &metrics, &mut backoff, &mut misses, t2).await;
        assert_eq!(
            adapter.attach_calls(),
            calls_before + 2,
            "the child re-attaches once the backoff window elapses"
        );

        // Unchecking clears the backoff so a manual re-enable attaches immediately.
        hub.mark_offline(&registered.public_id).expect("offline");
        hub.set_checked(&registered.public_id, false)
            .expect("unchecked");
        let _ = super::reconcile_at(
            &hub,
            &diagnostics,
            &metrics,
            &mut backoff,
            &mut misses,
            t2 + std::time::Duration::from_secs(1),
        )
        .await;
        assert!(backoff.is_empty());
    }
}
