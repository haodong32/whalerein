//! Runtime-owned reconciliation for registered agent instances.
//!
//! Discovery is passive and read-only. A registered instance, however, has an
//! owner-selected desired state (it should be usable whenever its native agent
//! is running). The registry's `connected` flag is transient and is cleared on
//! Hub restart, so the runtime supervisor owns the actual connection lifecycle
//! instead of making a UI read path mutate state.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, Notify};
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::{Diagnostics, ErrorLayer};
use whalerein_hub::{Hub, InstallState};

const TICK: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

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
    let mut backoff: HashMap<String, Retry> = HashMap::new();
    let mut misses: HashMap<String, u8> = HashMap::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = wake.notified() => {}
            _ = ticker.tick() => {}
        }
        if *stop.borrow() {
            break;
        }
        reconcile(&hub, &diagnostics, &metrics, &mut backoff, &mut misses).await;
    }
}

struct Retry {
    next: Instant,
    delay: Duration,
}

impl Retry {
    fn ready(&self) -> bool {
        Instant::now() >= self.next
    }

    fn failed(&mut self) {
        self.delay = (self.delay * 2).min(MAX_BACKOFF);
        self.next = Instant::now() + self.delay;
    }
}

async fn reconcile(
    hub: &Hub,
    diagnostics: &Diagnostics,
    metrics: &HubMetrics,
    backoff: &mut HashMap<String, Retry>,
    misses: &mut HashMap<String, u8>,
) {
    let Ok(discovered) = hub.discover().await else {
        return;
    };
    let Ok(catalog) = hub.owner_catalog() else {
        return;
    };

    for instance in catalog {
        let candidate = discovered.iter().find(|source| {
            source.product_key == instance.product_key
                && source.candidate.label == instance.label
                && source.candidate.live
                && source.candidate.install == InstallState::Installed
        });

        let Some(source) = candidate else {
            // Do not trust one empty discovery pass: a bridge may be
            // restarting. Three consecutive misses (~6s) are a stable signal
            // that the native agent is gone.
            let count = misses.entry(instance.public_id.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= 3 && instance.availability != whalerein_hub::Availability::Offline {
                let _ = hub.mark_offline(&instance.public_id);
            }
            continue;
        };
        misses.remove(&instance.public_id);

        if instance.connected {
            continue;
        }
        let retry = backoff.entry(instance.public_id.clone()).or_insert(Retry {
            next: Instant::now(),
            delay: Duration::from_secs(1),
        });
        if !retry.ready() {
            continue;
        }
        match hub.attach(source).await {
            Ok(_) => {
                backoff.remove(&instance.public_id);
            }
            Err(_) => {
                // One failed attach produces one diagnostic and one counter
                // increment; the retry backoff still governs the next attempt.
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
                retry.failed();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_doubles_and_is_bounded() {
        let mut retry = Retry {
            next: Instant::now(),
            delay: Duration::from_secs(1),
        };
        assert!(retry.ready());
        for expected in [2u64, 4, 8, 16, 30, 30] {
            retry.failed();
            assert_eq!(retry.delay, Duration::from_secs(expected));
        }
        assert!(!retry.ready());
    }
}

#[cfg(test)]
mod reporter_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use whalerein_hub::observe::metrics::HubMetrics;
    use whalerein_hub::observe::Diagnostics;
    use whalerein_hub::{
        AdapterError, AgentAdapter, AttachedInstance, AuthorityId, DiscoveryCandidate, Hub,
        HubConfig, InstallState, ServiceMode, StoreKind, SyntheticAdapter, SyntheticInstanceSpec,
    };

    struct FailingAttachAdapter {
        candidate: DiscoveryCandidate,
    }

    #[async_trait]
    impl AgentAdapter for FailingAttachAdapter {
        fn product_key(&self) -> &'static str {
            "synthetic"
        }

        async fn discover(&self) -> Result<Vec<DiscoveryCandidate>, AdapterError> {
            Ok(vec![self.candidate.clone()])
        }

        async fn attach(
            &self,
            _candidate: &DiscoveryCandidate,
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
            candidate: DiscoveryCandidate {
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

        super::reconcile(&hub, &diagnostics, &metrics, &mut backoff, &mut misses).await;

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
}
