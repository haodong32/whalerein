use super::{Core, CoreOptions};
use crate::api::{MemorySecretStore, SessionKey};
use std::sync::Arc;

/// Build an explicit Host-qualified session key for a fake Access Host.
pub(super) fn key(host: &str, session: &str) -> SessionKey {
    SessionKey::new(host, session).unwrap()
}

pub(super) fn core(dir: &std::path::Path) -> (Core, Arc<MemorySecretStore>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let core = Core::new(CoreOptions {
        data_dir: dir.to_path_buf(),
        secrets: secrets.clone(),
    })
    .unwrap();
    (core, secrets)
}

/// The FakeAccess alias shares the original Host's key and grant fixture.
pub(super) fn authorize_extra_host(core: &Core) {
    let mut config = core.current_config().unwrap();
    let pin = config.host_fingerprint.clone().unwrap();
    let grant = config
        .host_grant_id_for(&config.host_id)
        .unwrap()
        .to_owned();
    config.host_fingerprints.insert("host-2".into(), pin);
    config.set_host_grant_id("host-2", &grant);
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);
}
