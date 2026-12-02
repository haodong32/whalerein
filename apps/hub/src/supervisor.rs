//! Background reconciliation for registered agent instances.
//!
//! Discovery is passive and read-only. A registered instance, however, has an
//! owner-selected desired state (it should be usable whenever its native agent
//! is running). The registry's `connected` flag is transient and is cleared on
//! Hub restart, so a supervisor owns the actual connection lifecycle instead
//! of making the UI's read path mutate state.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, Notify};
use whalerein_hub::{Hub, InstallState};

use crate::state::AppState;

const TICK: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Start the reconciliation loop and attach its shutdown control to `state`.
pub fn start(hub: Arc<Hub>, state: &AppState) {
    let (stop, receiver) = watch::channel(false);
    let wake = Arc::new(Notify::new());
    state.set_supervisor(stop, Arc::clone(&wake));
    tauri::async_runtime::spawn(run(hub, receiver, wake));
}

async fn run(hub: Arc<Hub>, mut stop: watch::Receiver<bool>, wake: Arc<Notify>) {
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
        reconcile(&hub, &mut backoff, &mut misses).await;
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
            Err(_) => retry.failed(),
        }
    }
}
