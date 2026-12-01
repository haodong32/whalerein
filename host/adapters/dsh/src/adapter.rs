//! Product adapter: discovery, verified attachment and the plugin installer.
//!
//! Discovery is read-only. It lists DSH profiles, whether the bundled plugin is
//! recorded, and each live bridge announcement. Attachment proves the bridge
//! identity, exchanges a fresh Web peer and probes the operations the live
//! process really exposes before advertising anything.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use whalerein_hub::{
    AdapterError, AgentAdapter, AttachedInstance, CapabilitySet, DiscoveryCandidate, EndpointRef,
    InstallState, InstanceIdentity, StoreKind,
};

use crate::announce::{list_announcements, read_announcement, Announcement};
use crate::channel::LocalChannel;
use crate::connection::DshConnection;
use crate::installer::{
    InstallOutcome, PluginInstallation, PluginInstaller, UninstallOutcome, UninstallPreview,
};
use crate::paths::{normalize_path, profile_dir, resolve_dsh_home, valid_profile_name};
use crate::protocol::{capability_set, BridgeFeature, BRIDGE_PROTOCOL, BRIDGE_VERSION};

/// Adapter configuration. `hub_id` is the durable Hub authority identity; the
/// plugin pins the first one that enrolls a profile.
#[derive(Clone, Debug)]
pub struct DshConfig {
    pub dsh_home: Option<PathBuf>,
    pub hub_id: String,
    pub bundle_dir: PathBuf,
    pub dsh_bin: String,
}

impl DshConfig {
    pub fn new(hub_id: impl Into<String>, bundle_dir: impl Into<PathBuf>) -> Self {
        Self {
            dsh_home: None,
            hub_id: hub_id.into(),
            bundle_dir: bundle_dir.into(),
            dsh_bin: "dsh".into(),
        }
    }

    pub fn with_dsh_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.dsh_home = Some(home.into());
        self
    }

    pub fn with_dsh_bin(mut self, bin: impl Into<String>) -> Self {
        self.dsh_bin = bin.into();
        self
    }
}

pub struct DshAdapter {
    config: DshConfig,
    installer: PluginInstaller,
    runner: Arc<dyn crate::installer::CommandRunner>,
}

impl std::fmt::Debug for DshAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DshAdapter")
            .field("hub_id", &self.config.hub_id)
            .field("dsh_home", &self.config.dsh_home)
            .finish_non_exhaustive()
    }
}

impl DshAdapter {
    pub fn new(config: DshConfig) -> Result<Self, AdapterError> {
        if config.hub_id.is_empty() {
            return Err(AdapterError::Internal("Hub id is required".into()));
        }
        let home = resolve_dsh_home(config.dsh_home.as_deref())
            .ok_or_else(|| AdapterError::Internal("DSH home could not be resolved".into()))?;
        let runner: Arc<dyn crate::installer::CommandRunner> =
            Arc::new(crate::installer::ProcessRunner);
        let installer = PluginInstaller::new(
            home,
            config.bundle_dir.clone(),
            config.dsh_bin.clone(),
            runner.clone(),
        );
        Ok(Self {
            config,
            installer,
            runner,
        })
    }

    pub fn installer(&self) -> &PluginInstaller {
        &self.installer
    }

    pub async fn install_plugin(&self, profile: &str) -> InstallOutcome {
        self.installer.install(profile).await
    }

    pub async fn upgrade_plugin(&self, profile: &str) -> InstallOutcome {
        self.installer.install(profile).await
    }

    pub fn inspect_plugin(&self, profile: &str) -> PluginInstallation {
        self.installer.inspect(profile)
    }

    pub fn preview_uninstall(&self, profile: &str) -> UninstallPreview {
        self.installer.preview_uninstall(profile)
    }

    pub async fn uninstall_plugin(&self, profile: &str) -> UninstallOutcome {
        self.installer.uninstall(profile).await
    }

    /// Remove one instance registration without uninstalling the plugin. Other
    /// instances of the same profile keep their own registrations and channels.
    pub fn remove_instance(&self, announcement_path: &Path) -> Result<(), AdapterError> {
        let home = self
            .config
            .dsh_home
            .clone()
            .or_else(|| resolve_dsh_home(None))
            .ok_or_else(|| AdapterError::Internal("DSH home unavailable".into()))?;
        let Some(announcement) = read_announcement(&home, announcement_path) else {
            return Err(AdapterError::AttachmentRejected(
                "instance announcement is not valid".into(),
            ));
        };
        // Remove only this incarnation's announcement and secret. The plugin
        // package and every sibling registration stay in place.
        if let Some(path) = announcement.announce_path(&home) {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = announcement.secret_path(&home) {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }

    fn home(&self) -> Result<PathBuf, AdapterError> {
        resolve_dsh_home(self.config.dsh_home.as_deref())
            .ok_or_else(|| AdapterError::Internal("DSH home could not be resolved".into()))
    }

    fn installer_for(&self, home: &Path) -> PluginInstaller {
        PluginInstaller::new(
            home.to_path_buf(),
            self.config.bundle_dir.clone(),
            self.config.dsh_bin.clone(),
            self.runner.clone(),
        )
    }
}

#[async_trait]
impl AgentAdapter for DshAdapter {
    fn product_key(&self) -> &'static str {
        "dsh"
    }

    async fn discover(&self) -> Result<Vec<DiscoveryCandidate>, AdapterError> {
        let home = self.home()?;
        let installer = self.installer_for(&home);
        let announcements = list_announcements(&home);
        let mut candidates = Vec::new();
        for profile in installer.profiles() {
            let installation = installer.inspect(&profile);
            let profile_path = profile_dir(&home, &profile);
            let install = if installation.installed() {
                InstallState::Installed
            } else {
                InstallState::InstalledWithoutPlugin
            };
            let live: Vec<&Announcement> = announcements
                .iter()
                .filter(|(_, announcement)| announcement.profile == profile)
                .map(|(_, announcement)| announcement)
                .collect();
            if live.is_empty() {
                let fingerprint = profile_fingerprint(&profile_path, "");
                candidates.push(DiscoveryCandidate {
                    registration_key: crate::paths::registration_key(&profile_path),
                    label: format!("DSH · {profile}"),
                    endpoint: EndpointRef {
                        fingerprint,
                        descriptor: String::new(),
                    },
                    store: StoreKind::Isolated,
                    install,
                    live: false,
                });
                continue;
            }
            for announcement in live {
                if !valid_profile_name(&announcement.profile) {
                    continue;
                }
                let fingerprint = profile_fingerprint(&profile_path, &announcement.instance_id);
                candidates.push(DiscoveryCandidate {
                    registration_key: announcement.registration_id.clone(),
                    label: format!("DSH · {profile}"),
                    endpoint: EndpointRef {
                        fingerprint,
                        descriptor: descriptor_for(announcement),
                    },
                    store: StoreKind::Isolated,
                    install: install.clone(),
                    live: true,
                });
            }
        }
        candidates.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then(left.endpoint.fingerprint.cmp(&right.endpoint.fingerprint))
        });
        Ok(candidates)
    }

    async fn attach(
        &self,
        candidate: &DiscoveryCandidate,
    ) -> Result<AttachedInstance, AdapterError> {
        Ok(self.attach_inner(candidate).await?.0)
    }
}

impl DshAdapter {
    pub(crate) async fn attach_inner(
        &self,
        candidate: &DiscoveryCandidate,
    ) -> Result<(AttachedInstance, Arc<DshConnection>), AdapterError> {
        let home = self.home()?;
        let Some((registration, instance, profile)) =
            descriptor_parts(&candidate.endpoint.descriptor)
        else {
            return Err(AdapterError::AttachmentRejected(
                "DSH instance is not running".into(),
            ));
        };
        if !valid_profile_name(profile) {
            return Err(AdapterError::AttachmentRejected(
                "invalid DSH profile".into(),
            ));
        }
        let profile_path = profile_dir(&home, profile);
        if profile_fingerprint(&profile_path, instance) != candidate.endpoint.fingerprint {
            return Err(AdapterError::AttachmentRejected(
                "discovery fingerprint does not match the running instance".into(),
            ));
        }
        let announcement = list_announcements(&home)
            .into_iter()
            .map(|(_, announcement)| announcement)
            .find(|announcement| {
                announcement.registration_id == registration
                    && announcement.instance_id == instance
                    && announcement.profile == profile
            })
            .ok_or_else(|| {
                AdapterError::AttachmentRejected("DSH instance is no longer announcing".into())
            })?;
        if announcement.protocol != BRIDGE_PROTOCOL {
            return Err(AdapterError::Protocol(format!(
                "live bridge protocol {} cannot be negotiated (expected {BRIDGE_PROTOCOL})",
                announcement.protocol
            )));
        }
        if announcement.bridge_version != BRIDGE_VERSION {
            return Err(AdapterError::Protocol(format!(
                "live bridge version {} does not match the installed {BRIDGE_VERSION}; restart the DSH profile",
                announcement.bridge_version
            )));
        }
        let mut channel = LocalChannel::connect(&home, &announcement, &self.config.hub_id)
            .await
            .map_err(|error| match error {
                crate::channel::ChannelError::ProtocolMismatch => {
                    AdapterError::Protocol("bridge protocol mismatch during handshake".into())
                }
                crate::channel::ChannelError::Rejected(detail) => {
                    AdapterError::AttachmentRejected(detail)
                }
                crate::channel::ChannelError::Unauthorized => {
                    AdapterError::AttachmentRejected("bridge denied the enrolling Hub".into())
                }
                crate::channel::ChannelError::Unavailable
                | crate::channel::ChannelError::Transport => {
                    AdapterError::Transport("bridge channel is unavailable".into())
                }
                crate::channel::ChannelError::InvalidFrame => {
                    AdapterError::Protocol("bridge sent an invalid handshake".into())
                }
            })?;
        let hello = channel.hello().clone();
        if hello.registration_id != registration
            || hello.instance_id != instance
            || hello.profile != profile
        {
            return Err(AdapterError::AttachmentRejected(
                "live bridge identity does not match its announcement".into(),
            ));
        }
        for required in [
            BridgeFeature::SessionList,
            BridgeFeature::SessionEvents,
            BridgeFeature::SessionState,
        ] {
            if !hello.has(required) {
                return Err(AdapterError::AttachmentRejected(format!(
                    "live bridge did not prove required operation {required:?}"
                )));
            }
        }

        let peer = channel
            .web_peer()
            .await
            .map_err(|_| AdapterError::Transport("Web peer handoff failed".into()))?;
        let web = Arc::new(
            crate::web::WebPeerSession::connect(&peer, &hello.instance_id)
                .await
                .map_err(|error| AdapterError::AttachmentRejected(error.to_string()))?,
        );
        // Probe inventory and catalog before advertising. A missing catalog only
        // removes model operations; a missing inventory rejects the attachment.
        let probe = web
            .call("session/list", serde_json::json!({"_request": {}}))
            .await;
        if probe.is_err() {
            return Err(AdapterError::AttachmentRejected(
                "live DSH Web peer did not answer session/list".into(),
            ));
        }
        let catalog_ok = web
            .call("session/modelCatalog", serde_json::json!({}))
            .await
            .is_ok();

        let mut features: std::collections::BTreeSet<BridgeFeature> =
            hello.features.iter().copied().collect();
        if !catalog_ok {
            features.remove(&BridgeFeature::SessionModelCatalog);
            features.remove(&BridgeFeature::SessionSelectModel);
        }
        let capabilities: CapabilitySet = capability_set(&features);
        let identity = InstanceIdentity {
            product_key: "dsh".into(),
            registration: hello.registration_id.clone(),
            incarnation: hello.instance_id.clone(),
            label: format!("DSH · {profile}"),
            store: StoreKind::Isolated,
        };
        let connection = DshConnection::new(
            identity.clone(),
            capabilities.clone(),
            home,
            self.config.hub_id.clone(),
            profile.to_string(),
            hello.registration_id.clone(),
            hello,
            web.clone(),
        );
        let attachments = capabilities.contains(&whalerein_hub::OperationKind::AttachmentOpen);
        let connection = Arc::new(connection);
        Ok((
            AttachedInstance {
                identity,
                capabilities,
                features: whalerein_hub::SourceFeatures {
                    live_text: true,
                    live_reasoning: true,
                    tool_activity: true,
                    conversation_notices: true,
                    attachments,
                },
                connection: connection.clone(),
            },
            connection,
        ))
    }
}

fn descriptor_for(announcement: &Announcement) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        announcement.registration_id, announcement.instance_id, announcement.profile
    )
}

fn descriptor_parts(descriptor: &str) -> Option<(&str, &str, &str)> {
    let mut parts = descriptor.split('\u{1f}');
    let registration = parts.next().filter(|value| !value.is_empty())?;
    let instance = parts.next().filter(|value| !value.is_empty())?;
    let profile = parts.next().filter(|value| !value.is_empty())?;
    if parts.next().is_some() {
        return None;
    }
    Some((registration, instance, profile))
}

/// Fingerprint binds a candidate to one profile directory and incarnation. It
/// never appears in a public identifier.
fn profile_fingerprint(profile_dir: &Path, instance: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(normalize_path(profile_dir).as_bytes());
    hasher.update(b"\x1f");
    hasher.update(instance.as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::redact_path;

    #[test]
    fn descriptors_round_trip_and_reject_extra_parts() {
        let descriptor = "reg\u{1f}inst\u{1f}web";
        assert_eq!(descriptor_parts(descriptor), Some(("reg", "inst", "web")));
        assert!(descriptor_parts("reg\u{1f}inst").is_none());
        assert!(descriptor_parts("reg\u{1f}inst\u{1f}web\u{1f}x").is_none());
    }

    #[test]
    fn fingerprint_changes_with_incarnation_and_path() {
        let one = profile_fingerprint(Path::new("/a/web"), "i1");
        assert_ne!(one, profile_fingerprint(Path::new("/a/web"), "i2"));
        assert_ne!(one, profile_fingerprint(Path::new("/b/web"), "i1"));
    }

    #[tokio::test]
    async fn discovery_lists_a_profile_before_the_plugin_exists() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let dir = profile_dir(home, "web");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), b"{\"dependencies\":{}}").unwrap();
        let config = DshConfig::new("hub", "/bundle").with_dsh_home(home);
        let adapter = DshAdapter::new(config).unwrap();
        let candidates = adapter.discover().await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].install, InstallState::InstalledWithoutPlugin);
        assert!(!candidates[0].live);
        assert!(!redact_path(home, &dir).contains(home.to_str().unwrap()));
    }

    async fn fixture(
        options: crate::fake::FakePluginOptions,
    ) -> (
        tempfile::TempDir,
        crate::fake::FakeDsh,
        crate::fake::FakePlugin,
        DshAdapter,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(profile_dir(home, "web")).unwrap();
        std::fs::write(
            profile_dir(home, "web").join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": crate::paths::BUNDLE_VERSION},
            }))
            .unwrap(),
        )
        .unwrap();
        let dsh = crate::fake::FakeDsh::start().await;
        let plugin =
            crate::fake::FakePlugin::start(home, "web", "reg-1", "inst-1", &dsh, options).await;
        let adapter =
            DshAdapter::new(DshConfig::new("hub", "/bundle").with_dsh_home(home)).unwrap();
        (temp, dsh, plugin, adapter)
    }

    async fn live_candidate(adapter: &DshAdapter) -> DiscoveryCandidate {
        let candidates = adapter.discover().await.unwrap();
        candidates
            .into_iter()
            .find(|candidate| candidate.live)
            .unwrap()
    }

    #[tokio::test]
    async fn new_requires_a_hub_identity() {
        let temp = tempfile::tempdir().unwrap();
        let error =
            DshAdapter::new(DshConfig::new("", "/bundle").with_dsh_home(temp.path())).unwrap_err();
        assert!(matches!(error, AdapterError::Internal(_)));
    }

    #[tokio::test]
    async fn discovery_marks_installs_and_sorts_live_and_offline_candidates() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(profile_dir(home, "zzz")).unwrap();
        std::fs::write(
            profile_dir(home, "zzz").join("package.json"),
            b"{\"dependencies\":{}}",
        )
        .unwrap();
        let dsh = crate::fake::FakeDsh::start().await;
        let _plugin = crate::fake::FakePlugin::start(
            home,
            "web",
            "reg-1",
            "inst-1",
            &dsh,
            crate::fake::FakePluginOptions::default(),
        )
        .await;
        std::fs::create_dir_all(profile_dir(home, "web")).unwrap();
        std::fs::write(
            profile_dir(home, "web").join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "dependencies": {"@whalerein/hub-dsh-bridge": crate::paths::BUNDLE_VERSION},
            }))
            .unwrap(),
        )
        .unwrap();
        let adapter =
            DshAdapter::new(DshConfig::new("hub", "/bundle").with_dsh_home(home)).unwrap();
        let candidates = adapter.discover().await.unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].label, "DSH · web");
        assert!(candidates[0].live);
        assert_eq!(candidates[0].install, InstallState::Installed);
        assert_eq!(candidates[1].label, "DSH · zzz");
        assert!(!candidates[1].live);
        assert_eq!(candidates[1].install, InstallState::InstalledWithoutPlugin);
        assert_eq!(
            candidates[1].registration_key,
            crate::paths::registration_key(&profile_dir(home, "zzz"))
        );
    }

    #[tokio::test]
    async fn attach_rejects_malformed_descriptors_and_stale_fingerprints() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(profile_dir(home, "web")).unwrap();
        let adapter =
            DshAdapter::new(DshConfig::new("hub", "/bundle").with_dsh_home(home)).unwrap();
        let candidates = adapter.discover().await.unwrap();
        let offline = candidates[0].clone();

        let error = adapter.attach(&offline).await.err().unwrap();
        assert!(error.to_string().contains("not running"));

        for descriptor in ["reg\u{1f}inst", "reg\u{1f}inst\u{1f}web\u{1f}extra"] {
            let mut candidate = offline.clone();
            candidate.endpoint.descriptor = descriptor.into();
            let error = adapter.attach(&candidate).await.err().unwrap();
            assert!(error.to_string().contains("not running"));
        }

        let mut candidate = offline.clone();
        candidate.endpoint.descriptor = "reg\u{1f}inst\u{1f}../escape".into();
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("invalid DSH profile"));

        let mut candidate = offline;
        candidate.endpoint.descriptor = "reg\u{1f}inst\u{1f}web".into();
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("fingerprint"));
    }

    #[tokio::test]
    async fn attach_rejects_missing_and_incompatible_announcements() {
        let (_temp, _dsh, plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        let candidate = live_candidate(&adapter).await;
        plugin.remove_announcement();
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("no longer announcing"));

        let (_temp, _dsh, _plugin, adapter) = fixture(crate::fake::FakePluginOptions {
            protocol: 0,
            ..crate::fake::FakePluginOptions::default()
        })
        .await;
        let candidate = live_candidate(&adapter).await;
        assert!(matches!(
            adapter.attach(&candidate).await.err().unwrap(),
            AdapterError::Protocol(_)
        ));

        let (_temp, _dsh, _plugin, adapter) = fixture(crate::fake::FakePluginOptions {
            bridge_version: "0.9.0".into(),
            ..crate::fake::FakePluginOptions::default()
        })
        .await;
        let candidate = live_candidate(&adapter).await;
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(matches!(error, AdapterError::Protocol(_)));
        assert!(error.to_string().contains("does not match"));

        let (_temp, _dsh, _plugin, adapter) = fixture(crate::fake::FakePluginOptions {
            features: vec![crate::protocol::BridgeFeature::SessionFollow],
            ..crate::fake::FakePluginOptions::default()
        })
        .await;
        let candidate = live_candidate(&adapter).await;
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("did not prove"));
    }

    #[tokio::test]
    async fn attach_rejects_a_bridge_that_cannot_hand_over_its_web_peer() {
        let (_temp, dsh, plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        plugin.set_web_peer(crate::protocol::WebPeer {
            url: dsh.url_with_token(),
            origin: dsh.origin(),
            profile: "web".into(),
            instance_id: "other".into(),
            registration_id: "reg-1".into(),
            bridge_version: crate::protocol::BRIDGE_VERSION.into(),
            dsh_version: "0.2.2-rc.1".into(),
        });
        let candidate = live_candidate(&adapter).await;
        assert!(matches!(
            adapter.attach(&candidate).await.err().unwrap(),
            AdapterError::Transport(_)
        ));

        plugin.set_web_peer(crate::protocol::WebPeer {
            url: "http://127.0.0.1:1/?token=x".into(),
            origin: "http://127.0.0.1:1".into(),
            profile: "web".into(),
            instance_id: "inst-1".into(),
            registration_id: "reg-1".into(),
            bridge_version: crate::protocol::BRIDGE_VERSION.into(),
            dsh_version: "0.2.2-rc.1".into(),
        });
        assert!(matches!(
            adapter.attach(&candidate).await.err().unwrap(),
            AdapterError::AttachmentRejected(_)
        ));

        plugin.set_web_peer(crate::protocol::WebPeer {
            url: String::new(),
            origin: String::new(),
            profile: "web".into(),
            instance_id: "inst-1".into(),
            registration_id: "reg-1".into(),
            bridge_version: crate::protocol::BRIDGE_VERSION.into(),
            dsh_version: "0.2.2-rc.1".into(),
        });
        assert!(matches!(
            adapter.attach(&candidate).await.err().unwrap(),
            AdapterError::Transport(_)
        ));
    }

    #[tokio::test]
    async fn attach_requires_a_working_session_inventory() {
        let (_temp, dsh, _plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        dsh.fail_rpc("session/list", "gateway/peer-disposed", "gone");
        let candidate = live_candidate(&adapter).await;
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("did not answer session/list"));
    }

    #[tokio::test]
    async fn a_missing_catalog_only_removes_model_operations() {
        let (_temp, dsh, _plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        dsh.fail_rpc("session/modelCatalog", "gateway/method-unavailable", "no");
        let candidate = live_candidate(&adapter).await;
        let attached = adapter.attach(&candidate).await.unwrap();
        assert!(attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::Send));
        assert!(attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::ListSessions));
        assert!(!attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::ListModels));
        assert!(!attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::SetModel));
    }

    #[tokio::test]
    async fn bridge_identity_must_match_its_announcement() {
        let (temp, _dsh, _plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        let path = crate::paths::instances_dir(temp.path()).join("web-inst-1.json");
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["registration_id"] = serde_json::json!("reg-other");
        crate::paths::write_private_file(&path, &serde_json::to_vec(&value).unwrap()).unwrap();
        let candidate = live_candidate(&adapter).await;
        assert_eq!(candidate.registration_key, "reg-other");
        let error = adapter.attach(&candidate).await.err().unwrap();
        assert!(error.to_string().contains("disagree"));
    }

    #[tokio::test]
    async fn remove_instance_rejects_unknown_material_and_removes_one_incarnation() {
        let (temp, _dsh, plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        let outside = temp.path().join("outside.json");
        std::fs::write(&outside, b"{}").unwrap();
        assert!(matches!(
            adapter.remove_instance(&outside).unwrap_err(),
            AdapterError::AttachmentRejected(_)
        ));

        adapter
            .remove_instance(&plugin.announcement_path())
            .unwrap();
        assert!(!plugin.announcement_path().exists());
        assert!(!crate::paths::instances_dir(temp.path())
            .join("web-inst-1.secret")
            .exists());
        assert!(profile_dir(temp.path(), "web").exists());
    }

    #[tokio::test]
    async fn adapter_surfaces_installer_state_without_running_commands() {
        let (temp, _dsh, _plugin, adapter) =
            fixture(crate::fake::FakePluginOptions::default()).await;
        assert!(adapter.inspect_plugin("web").installed());
        assert_eq!(adapter.installer().profiles(), vec!["web"]);
        assert_eq!(
            adapter
                .preview_uninstall("web")
                .installed_version
                .as_deref(),
            Some(crate::paths::BUNDLE_VERSION)
        );
        assert!(matches!(
            adapter.install_plugin("missing").await,
            crate::installer::InstallOutcome::Unsupported { .. }
        ));
        assert!(matches!(
            adapter.upgrade_plugin("missing").await,
            crate::installer::InstallOutcome::Unsupported { .. }
        ));
        assert!(matches!(
            adapter.uninstall_plugin("../bad").await,
            crate::installer::UninstallOutcome::CleanupPending { .. }
        ));
        assert!(temp.path().join("profiles/web").exists());
    }
}
