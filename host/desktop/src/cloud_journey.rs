//! Local-only cross-repository browser/Keychain/Access acceptance probe.

use super::*;
use std::path::{Path, PathBuf};
use whalerein_hub::runtime::CloudState;

struct KeychainCleanup<'a>(&'a AccountClient);

impl Drop for KeychainCleanup<'_> {
    fn drop(&mut self) {
        let _ = self.0.clear();
    }
}

async fn wait_for_browser(state: &AppState, root: &Path, name: &str) {
    let accepted = tokio::time::timeout(Duration::from_secs(100), async {
        loop {
            if root.join("abort").is_file() {
                return false;
            }
            if root.join(name).is_file() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_default();
    if !accepted {
        let _ = state.sign_out_cloud_with(&|| {}).await;
        state.shutdown();
        panic!("browser did not signal {name}");
    }
}

async fn wait_ready(runtime: &Runtime) {
    tokio::time::timeout(Duration::from_secs(45), async {
        while runtime.snapshot().cloud.state != CloudState::Ready {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the real WebSocket transport did not become ready");
}

#[tokio::test]
#[ignore = "requires the local Cloud stack and the Cloud Playwright device-flow fixture"]
async fn hub_local_cloud_device_journey() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let bridge = PathBuf::from(
        std::env::var_os("WHALEREIN_HUB_E2E_BRIDGE").expect("set the private browser bridge path"),
    );
    let data_dir = bridge.join("state");
    create_private_directory(&data_dir).unwrap();
    let installation = installation_id(&data_dir).unwrap();
    let selection = Selection {
        data_dir: data_dir.clone(),
        installation_id: installation.clone(),
        config: ServiceConfig {
            environment: CloudEnvironment::Local,
            ..ServiceConfig::default()
        },
    };
    let client = selection.client();
    assert!(client.load().unwrap().is_none());
    let _cleanup = KeychainCleanup(&client);
    let hub = Hub::open(HubConfig::new(data_dir.join("host"))).unwrap();
    let identity = Arc::new(load_host_identity(&data_dir).unwrap());
    let runtime = Runtime::start_async(
        hub,
        identity,
        None,
        &installation,
        None,
        crate::runtime::ServiceSelection::default(),
    )
    .await;
    let state = AppState::new();
    state.set_runtime(Arc::clone(&runtime));

    let account = client
        .login(|url| {
            let prompt = serde_json::to_vec(&serde_json::json!({
                "url": url,
                "hostId": installation,
            }))
            .map_err(|_| auth::Error::Protocol)?;
            let staged = bridge.join("prompt.pending");
            write_private_file(&staged, &prompt).map_err(|_| auth::Error::Protocol)?;
            std::fs::rename(staged, bridge.join("prompt.json")).map_err(|_| auth::Error::Protocol)
        })
        .await
        .expect("local Logto device sign-in");
    client.save(&account).unwrap();
    let account = client
        .load()
        .unwrap()
        .expect("restore account from OS Keychain");
    let expected_email =
        std::env::var("WHALEREIN_HUB_E2E_EXPECTED_EMAIL").expect("set the owned browser identity");
    assert!(
        account.email() == expected_email,
        "Hub restored a different browser identity"
    );
    write_private_file(&bridge.join("signed-in"), b"").unwrap();
    let workspace = account.workspace().to_string();
    *state.service() = ServiceRuntime {
        data_dir: data_dir.clone(),
        installation_id: installation.clone(),
        configured: selection.config,
        account: Some(account),
        ..ServiceRuntime::default()
    };
    state.sync_cloud(&|| {}, false, false).await.unwrap();
    wait_ready(&runtime).await;
    write_private_file(&bridge.join("ready"), b"").unwrap();
    wait_for_browser(&state, &bridge, "recover").await;

    let environment = CloudEnvironment::Local;
    assert!(service::read_credential(&data_dir, environment, &workspace).is_some());
    service::remove_credential(&data_dir, environment).unwrap();
    runtime
        .reconfigure(&installation, None, None)
        .await
        .unwrap();
    state.service().enrolled = false;
    state.sync_cloud(&|| {}, false, false).await.unwrap();
    wait_ready(&runtime).await;
    let mut refused = service::read_credential(&data_dir, environment, &workspace)
        .expect("missing credential regenerated");
    write_private_file(&bridge.join("recovered"), b"").unwrap();
    wait_for_browser(&state, &bridge, "reject").await;

    refused.password = "intentionally-incorrect-test-password".to_string();
    service::save_credential(&data_dir, environment, &refused).unwrap();
    runtime
        .reconfigure(&installation, Some(&refused), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !runtime.credential_rejected() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the real Access WebSocket server did not reject the invalid fixture credential");
    state.sync_cloud(&|| {}, false, false).await.unwrap();
    wait_ready(&runtime).await;
    let restored = service::read_credential(&data_dir, environment, &workspace)
        .expect("refused credential regenerated");
    assert!(restored.password != refused.password);
    write_private_file(&bridge.join("rejected-recovered"), b"").unwrap();
    wait_for_browser(&state, &bridge, "sign-out").await;

    let mut former_session = state.service().account.clone().expect("signed-in account");
    assert!(!former_session.expired());
    state
        .sign_out_cloud_with(&|| {})
        .await
        .expect("clean local sign-out");
    assert!(client.load().unwrap().is_none());
    assert!(service::read_credential(&data_dir, environment, &workspace).is_none());
    assert_eq!(
        client.revalidate(&mut former_session).await,
        Err(auth::Error::Expired),
        "the former native session must be revoked"
    );
    assert_ne!(runtime.snapshot().cloud.state, CloudState::Ready);
    state.shutdown();
}
