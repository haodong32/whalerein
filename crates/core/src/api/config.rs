//! Non-secret local configuration.
//!
//! The access URL, host id and device id are opaque routing values. Private
//! keys and device tokens live only in `SecretStore`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use whalerein_endpoint::TransportSecurityPolicy;

use super::{CoreError, CoreResult};

/// The transport-security policy one instance service requires.
///
/// Cloud is always strict HTTPS; Standalone accepts plaintext on any host
/// because a self-hosted Access node commonly runs on a LAN. The selected
/// policy is a compile-time-ish fact of the instance authority, never derived
/// from user input at the point of validation.
pub(crate) fn transport_policy_for(service: super::ClientService) -> TransportSecurityPolicy {
    match service {
        super::ClientService::Standalone => TransportSecurityPolicy::StandaloneFlexible,
        super::ClientService::WhaleReinCloud => TransportSecurityPolicy::StrictHttps,
    }
}

const REGIONAL_SCHEMA: &str = "whalerein/v1/regional-state";
#[cfg(test)]
pub const CONFIG_SCHEMA: &str = "whalerein/v1/config";
#[cfg(test)]
pub const CONFIG_FILE: &str = "config.json";
const REGIONAL_STATE_FILE: &str = "regional.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersistedConfig {
    pub schema: String,
    pub access_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_fingerprint: Option<String>,
    /// Additional Host pins explicitly confirmed during pairing.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub host_fingerprints: std::collections::BTreeMap<String, String>,
    /// Host-assigned opaque grant identity for the current Host. Absent for a
    /// legacy Host that predates Host-owned grants; never derived locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_grant_id: Option<String>,
    /// Additional Host grant identities confirmed during pairing, keyed by
    /// host id. Mirrors `host_fingerprints` for multi-Host profiles.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub host_grant_ids: std::collections::BTreeMap<String, String>,
    /// Explicit WebSocket endpoint override. Pre-cutover profiles persisted the
    /// retired MQTT broker endpoint as `mqtt_url`; accept the old key so an
    /// existing profile opens instead of failing as unreadable JSON. The value
    /// is dropped when it is an MQTT scheme because the WebSocket endpoint is
    /// derived from `access_url` and the next save writes only `ws_url`.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "mqtt_url")]
    pub ws_url: Option<String>,
    pub host_id: String,
    pub device_id: String,
    pub protocol_version: u32,
    /// Last Central route generation applied to this profile. A refresh may
    /// only advance it, so an older in-flight answer can never roll the
    /// persisted Access route back.
    #[serde(default)]
    pub route_generation: u64,
}

/// Parse and validate one persisted Access URL.
///
/// Malformed raw authorities (hostless, backslash, control/whitespace,
/// userinfo) are rejected before `Url` normalization can turn them into a
/// different host by the shared endpoint grammar. A loopback HTTP deployment
/// is accepted; other HTTP origins must use HTTPS. A path-bearing HTTP base is
/// only meaningful when an explicit WebSocket endpoint is also configured
/// because the derived endpoint always uses `/v1/ws`.
pub(crate) fn persisted_access_url(value: &str) -> CoreResult<url::Url> {
    persisted_access_url_with_policy(value, TransportSecurityPolicy::StrictHttps)
}

/// Parse and validate one persisted Access URL under an explicit policy.
///
/// The Cloud policy keeps the HTTPS-or-loopback rule. A Standalone instance
/// accepts plaintext anywhere because a self-hosted Access node commonly runs
/// on a LAN; replacing a bound HTTPS origin with plaintext HTTP is refused
/// separately at the commit sites that know the previous value.
pub(crate) fn persisted_access_url_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> CoreResult<url::Url> {
    if value.is_empty() || value.len() > 2048 {
        return Err(CoreError::Config("invalid Access URL".into()));
    }
    let parsed = whalerein_endpoint::parse_raw(value)
        .map_err(|_| CoreError::Config("invalid Access URL".into()))?;
    whalerein_endpoint::validate_origin_url_with_policy(&parsed, policy)
        .map_err(|_| CoreError::Config("invalid Access URL".into()))?;
    Ok(parsed)
}

/// Parse one Access origin used by Central route/pairing authority checks.
pub(crate) fn access_origin(value: &str) -> CoreResult<url::Url> {
    access_origin_with_policy(value, TransportSecurityPolicy::StrictHttps)
}

/// Parse one Access origin under an explicit transport policy.
pub(crate) fn access_origin_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> CoreResult<url::Url> {
    let parsed = persisted_access_url_with_policy(value, policy)?;
    whalerein_endpoint::require_root_path(&parsed)
        .map_err(|_| CoreError::Config("invalid Access URL".into()))?;
    Ok(whalerein_endpoint::canonical_origin(parsed))
}

/// Whether two persisted/route Access URLs name the same origin.
///
/// Scheme, host and port are compared through the shared endpoint grammar, so
/// a missing trailing slash, default port, host case or self-hosted base path
/// does not look like another region.
pub(crate) fn same_access_origin(left: &str, right: &str) -> bool {
    whalerein_endpoint::same_origin(left, right)
}

/// Canonical WebSocket endpoint form persisted from a route or pairing.
pub(crate) fn canonical_ws_url(value: &str) -> CoreResult<String> {
    canonical_ws_url_with_policy(value, TransportSecurityPolicy::StrictHttps)
}

/// Canonical WebSocket endpoint form under an explicit transport policy.
pub(crate) fn canonical_ws_url_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> CoreResult<String> {
    whalerein_endpoint::normalized_websocket_url_with_policy(value, policy)
        .map(|endpoint| endpoint.to_string())
        .map_err(|_| CoreError::Config("invalid WebSocket URL".into()))
}

/// Whether two WebSocket endpoint spellings resolve to the same endpoint.
pub(crate) fn same_ws_endpoint(left: &str, right: &str) -> bool {
    whalerein_endpoint::same_websocket_endpoint(left, right)
}

impl PersistedConfig {
    pub fn new(
        access_url: String,
        ws_url: Option<String>,
        host_id: String,
        device_id: String,
    ) -> Self {
        Self {
            schema: REGIONAL_SCHEMA.into(),
            access_url,
            host_fingerprint: None,
            host_fingerprints: std::collections::BTreeMap::new(),
            host_grant_id: None,
            host_grant_ids: std::collections::BTreeMap::new(),
            ws_url,
            host_id,
            device_id,
            protocol_version: whalerein_proto::PROTOCOL_VERSION,
            route_generation: 0,
        }
    }

    /// The Host-assigned grant identity for `host_id`. `None` means no grant
    /// identity is known: a legacy pairing, or one recorded before this field
    /// existed. An empty persisted value is treated as absent.
    pub fn host_grant_id_for(&self, host_id: &str) -> Option<&str> {
        let value = if host_id == self.host_id {
            self.host_grant_id.as_deref()
        } else {
            self.host_grant_ids.get(host_id).map(String::as_str)
        };
        value.filter(|value| !value.is_empty())
    }

    /// Record the Host-assigned grant identity for `host_id`. An empty value is
    /// a legacy Host answer and leaves the stored identity untouched; the grant
    /// is never cleared or invented locally.
    pub fn set_host_grant_id(&mut self, host_id: &str, grant_id: &str) {
        if grant_id.is_empty() {
            return;
        }
        if host_id == self.host_id {
            self.host_grant_id = Some(grant_id.to_owned());
        } else {
            self.host_grant_ids
                .insert(host_id.to_owned(), grant_id.to_owned());
        }
    }

    /// Validate this profile under the Cloud transport policy.
    ///
    /// Retained as the strict default for callers that have no instance
    /// authority at hand (and for the existing tests); every instance-scoped
    /// path uses [`PersistedConfig::validate_with_policy`].
    #[allow(dead_code)]
    pub fn validate(&self) -> CoreResult<()> {
        self.validate_with_policy(TransportSecurityPolicy::StrictHttps)
    }

    /// Validate this profile under one explicit transport policy.
    ///
    /// The instance authority selects the policy once (Cloud is strict,
    /// Standalone is flexible); validation itself never rewrites a scheme.
    pub fn validate_with_policy(&self, policy: TransportSecurityPolicy) -> CoreResult<()> {
        let supported = self.schema == REGIONAL_SCHEMA;
        #[cfg(test)]
        let supported = supported || self.schema == CONFIG_SCHEMA;
        if !supported {
            return Err(CoreError::Config(
                "unsupported regional state schema".into(),
            ));
        }
        if self
            .host_fingerprint
            .as_ref()
            .is_some_and(|pin| pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(CoreError::Config("invalid Host fingerprint".into()));
        }
        if self.host_fingerprints.iter().any(|(host, pin)| {
            host.is_empty() || pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(CoreError::Config(
                "invalid additional Host fingerprint".into(),
            ));
        }
        if self.host_id.is_empty() || self.device_id.is_empty() {
            return Err(CoreError::Config(
                "configuration is missing identifiers".into(),
            ));
        }
        // A Host-owned grant identity is opaque but bounded. An absent value is
        // the legacy pairing; an empty string is accepted and used as absent.
        if self.host_grant_id.as_deref().is_some_and(|grant| {
            !grant.is_empty() && !crate::pairing::is_valid_host_grant_id(grant)
        }) {
            return Err(CoreError::Config("invalid Host grant identity".into()));
        }
        if self.host_grant_ids.iter().any(|(host, grant)| {
            host.is_empty() || (!grant.is_empty() && !crate::pairing::is_valid_host_grant_id(grant))
        }) {
            return Err(CoreError::Config(
                "invalid additional Host grant identity".into(),
            ));
        }
        let access = persisted_access_url_with_policy(&self.access_url, policy)?;
        if self.ws_url.is_none() && access.path() != "/" {
            return Err(CoreError::Config("invalid Access URL".into()));
        }
        if let Some(ws) = &self.ws_url {
            let settings = crate::access::WsSettings::parse_with_policy(ws, policy)
                .map_err(|_| CoreError::Config("invalid WebSocket URL".into()))?;
            // A persisted endpoint is a WebSocket endpoint, never an HTTP
            // URL; a local `ws` endpoint stays valid for development. URL
            // schemes are case-insensitive, so match them that way too.
            let lowercase = ws.to_ascii_lowercase();
            if lowercase.starts_with("http://") || lowercase.starts_with("https://") {
                return Err(CoreError::Config("invalid WebSocket URL".into()));
            }
            if !matches!(settings.endpoint.scheme(), "ws" | "wss") {
                return Err(CoreError::Config("invalid WebSocket URL".into()));
            }
        }
        if self.protocol_version != whalerein_proto::PROTOCOL_VERSION {
            return Err(CoreError::ProtocolIncompatible);
        }
        Ok(())
    }
}

pub struct ConfigStore {
    path: PathBuf,
    schema: &'static str,
    /// Transport policy of the instance that owns this profile. The store
    /// validates with it because access URLs and WebSocket endpoints have
    /// different accepted schemes for Cloud and Standalone.
    policy: TransportSecurityPolicy,
}

impl ConfigStore {
    #[cfg(test)]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(CONFIG_FILE),
            schema: CONFIG_SCHEMA,
            policy: TransportSecurityPolicy::StrictHttps,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_with_policy(data_dir: &Path, policy: TransportSecurityPolicy) -> Self {
        Self {
            path: data_dir.join(CONFIG_FILE),
            schema: CONFIG_SCHEMA,
            policy,
        }
    }

    /// One instance-scoped profile store under an explicit transport policy.
    pub(crate) fn for_instance_with_policy(
        data_dir: &Path,
        policy: TransportSecurityPolicy,
    ) -> Self {
        Self {
            path: data_dir.join(REGIONAL_STATE_FILE),
            schema: REGIONAL_SCHEMA,
            policy,
        }
    }

    pub(crate) fn file_name(&self) -> &std::ffi::OsStr {
        self.path
            .file_name()
            .expect("configuration path has a file name")
    }

    #[cfg(all(test, unix))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> CoreResult<Option<PersistedConfig>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CoreError::Config("configuration could not be read".into())),
        };
        let config: PersistedConfig = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Config("configuration is not valid JSON".into()))?;
        let mut config = config;
        // A pre-cutover `regional.json` stored the retired MQTT broker endpoint.
        // The WebSocket transport derives its endpoint from `access_url`, so the
        // retired value is residue, not an explicit WS override.
        if config
            .ws_url
            .as_deref()
            .is_some_and(|url| url.starts_with("mqtt://") || url.starts_with("mqtts://"))
        {
            config.ws_url = None;
        }
        if config.schema != self.schema {
            return Err(CoreError::Config(
                "unsupported regional state schema".into(),
            ));
        }
        config.validate_with_policy(self.policy)?;
        Ok(Some(config))
    }

    pub fn save(&self, config: &PersistedConfig) -> CoreResult<()> {
        self.reject_downgrade(config)?;
        config.validate_with_policy(self.policy)?;
        let mut config = config.clone();
        config.schema = self.schema.into();
        let bytes = serde_json::to_vec_pretty(&config)
            .map_err(|_| CoreError::Config("configuration could not encode".into()))?;
        #[cfg(test)]
        if self.schema == CONFIG_SCHEMA {
            return self.save_profile_fixture(&bytes);
        }
        crate::configuration::writer::write_atomically(&self.path, &bytes)?;
        Ok(())
    }

    /// Refuse a same-authority `https` -> `http` replacement of a bound
    /// Standalone Access origin.
    ///
    /// Validation is stateless, so the previous profile is read here rather
    /// than trusting a caller to compare. The rule is Standalone-only: Cloud
    /// cannot persist a non-loopback plaintext origin in the first place.
    fn reject_downgrade(&self, next: &PersistedConfig) -> CoreResult<()> {
        if self.policy != TransportSecurityPolicy::StandaloneFlexible {
            return Ok(());
        }
        let Ok(bytes) = std::fs::read(&self.path) else {
            return Ok(());
        };
        let Ok(previous) = serde_json::from_slice::<PersistedConfig>(&bytes) else {
            return Ok(());
        };
        let Ok(bound) = persisted_access_url_with_policy(&previous.access_url, self.policy) else {
            return Ok(());
        };
        let Ok(attempted) = persisted_access_url_with_policy(&next.access_url, self.policy) else {
            return Ok(());
        };
        if whalerein_endpoint::downgrade_conflict(&attempted, &bound) {
            return Err(CoreError::InsecureDowngrade);
        }
        let prev_ws_raw = previous.ws_url.clone().or_else(|| {
            let mut derived = bound.clone();
            let _ = derived.set_scheme(if bound.scheme() == "https" {
                "wss"
            } else {
                "ws"
            });
            Some(derived.to_string())
        });
        let next_ws_raw = next.ws_url.clone().or_else(|| {
            let mut derived = attempted.clone();
            let _ = derived.set_scheme(if attempted.scheme() == "https" {
                "wss"
            } else {
                "ws"
            });
            Some(derived.to_string())
        });
        if let (Some(prev_ws), Some(next_ws)) = (prev_ws_raw, next_ws_raw) {
            if let (Ok(prev_parsed), Ok(next_parsed)) = (
                whalerein_endpoint::parse_websocket_url_with_policy(&prev_ws, self.policy),
                whalerein_endpoint::parse_websocket_url_with_policy(&next_ws, self.policy),
            ) {
                if whalerein_endpoint::downgrade_conflict(&next_parsed, &prev_parsed) {
                    return Err(CoreError::InsecureDowngrade);
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn save_profile_fixture(&self, bytes: &[u8]) -> CoreResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| CoreError::Config("data directory could not be created".into()))?;
        }
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes)
            .map_err(|_| CoreError::Config("configuration could not be written".into()))?;
        set_private_permissions(&temporary)?;
        std::fs::rename(&temporary, &self.path)
            .map_err(|_| CoreError::Config("configuration could not be installed".into()))?;
        Ok(())
    }

    /// Remove this profile document so the instance is unpaired but kept.
    ///
    /// Used when the last Standalone Host is removed. The instance manifest,
    /// materialized TOML and CA bundle all survive; only the pairing profile
    /// (access URL, pins, grants and device route) is deleted. A missing file
    /// is success so an interrupted removal is idempotent.
    pub fn delete(&self) -> CoreResult<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CoreError::Config(
                "configuration could not be removed".into(),
            )),
        }
    }
}

pub fn set_private_permissions(_path: &Path) -> CoreResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(_path, permissions)
            .map_err(|_| CoreError::Config("file permissions could not be set".into()))?;
    }
    Ok(())
}

#[cfg(test)]
pub fn default_data_dir() -> PathBuf {
    if let Ok(value) = std::env::var("WHALEREIN_DATA_DIR") {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    directories::ProjectDirs::from("dev", "whalerein", "whalerein")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".whalerein"))
}

#[cfg(test)]
pub fn ca_pem_from_env() -> Option<Vec<u8>> {
    let path = std::env::var("WHALEREIN_CA_FILE").ok()?;
    if path.is_empty() {
        return None;
    }
    std::fs::read(path).ok()
}

#[cfg(test)]
pub fn ws_url_from_env() -> Option<String> {
    std::env::var("WHALEREIN_WS_URL")
        .ok()
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Environment variables are process-global; mutate them serially.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn config(_dir: &Path) -> PersistedConfig {
        PersistedConfig::new(
            "https://access.test".into(),
            None,
            "h-1".into(),
            "d-1".into(),
        )
    }

    #[test]
    fn saves_configuration_then_loads_and_deletes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path());
        assert!(store.load().unwrap().is_none());
        store.save(&config(dir.path())).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.host_id, "h-1");
        assert_eq!(loaded.protocol_version, whalerein_proto::PROTOCOL_VERSION);
        store.delete().unwrap();
        assert!(store.load().unwrap().is_none());
        store.delete().unwrap();
    }

    #[test]
    fn rejects_invalid_configuration() {
        let mut value = config(Path::new("."));
        value.access_url = "ftp://x".into();
        assert!(value.validate().is_err());
        value.access_url = "https://access.test".into();
        value.host_id.clear();
        assert!(value.validate().is_err());
        value.host_id = "h".into();
        value.device_id.clear();
        assert!(matches!(value.validate(), Err(CoreError::Config(_))));
        value.device_id = "d".into();
        value.schema = "other".into();
        assert!(value.validate().is_err());
        value.schema = CONFIG_SCHEMA.into();
        value.ws_url = Some("http://x".into());
        assert!(value.validate().is_err());
        value.ws_url = Some("wss://x".into());
        value.protocol_version = 99;
        assert!(matches!(
            value.validate(),
            Err(CoreError::ProtocolIncompatible)
        ));
    }

    #[test]
    fn rejects_access_url_with_zero_port() {
        let mut value = config(Path::new("."));
        value.access_url = "https://access.test:0".into();
        assert!(value.validate().is_err());
    }

    #[test]
    fn rejects_case_insensitive_http_url_as_a_persisted_websocket_endpoint() {
        let mut value = config(Path::new("."));
        for rejected in [
            "http://access.test/v1/ws",
            "HTTP://access.test/v1/ws",
            "HtTp://access.test/v1/ws",
            "https://access.test/v1/ws",
            "HTTPS://access.test/v1/ws",
            "HtTpS://access.test/v1/ws",
        ] {
            value.ws_url = Some(rejected.into());
            assert!(
                value.validate().is_err(),
                "accepted an HTTP URL as a persisted WebSocket endpoint: {rejected:?}"
            );
        }
        // WebSocket schemes are case-insensitive and stay valid.
        for accepted in [
            "wss://access.test/v1/ws",
            "WSS://access.test/v1/ws",
            "ws://127.0.0.1:8080/v1/ws",
            "WS://127.0.0.1:8080/v1/ws",
            "ws://127.0.0.3:8080/v1/ws",
        ] {
            value.ws_url = Some(accepted.into());
            assert!(
                value.validate().is_ok(),
                "rejected valid WebSocket endpoint {accepted:?}"
            );
        }
        // Plaintext WebSocket follows the loopback rule of plain HTTP.
        for rejected in [
            "ws://access.test/v1/ws",
            "WS://access.test/v1/ws",
            "ws://192.168.1.20:8080/v1/ws",
        ] {
            value.ws_url = Some(rejected.into());
            assert!(
                value.validate().is_err(),
                "accepted a non-loopback plaintext WebSocket endpoint: {rejected:?}"
            );
        }
    }

    #[test]
    fn rejects_ambiguous_or_path_bearing_access_urls() {
        let mut value = config(Path::new("."));
        for rejected in [
            "",
            "not a url",
            "ftp://access.test",
            "https://",
            "https:///app.whalerein.com",
            "https://\\app.whalerein.com",
            "https://\\@evil.example",
            "https://app.whalerein.com\\@evil.example",
            "https://app.whalerein.com\\base",
            "https://app.whalerein.com@evil.example",
            "https://app.whalerein.com\t",
            "https://app.whalerein.com\n",
            "https://access.test/base",
            "https://access.test//",
            "https://access.test?x=1",
            "https://access.test#frag",
            "http://app.whalerein.com",
        ] {
            value.access_url = rejected.into();
            assert!(
                value.validate().is_err(),
                "accepted invalid Access URL {rejected:?}"
            );
        }
        for accepted in [
            "https://access.test",
            "https://access.test/",
            "https://access.test:8443",
            "https://access.test:443",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            value.access_url = accepted.into();
            assert!(
                value.validate().is_ok(),
                "rejected valid Access URL {accepted:?}"
            );
        }
        // A self-hosted HTTP base path is allowed with an explicit WebSocket
        // endpoint; without one the derived endpoint would silently drop it.
        value.ws_url = Some("wss://access.test/v1/ws".into());
        for accepted in ["https://access.test/base", "http://127.0.0.1:8080/base"] {
            value.access_url = accepted.into();
            assert!(
                value.validate().is_ok(),
                "rejected path-bearing Access URL with explicit ws {accepted:?}"
            );
        }
    }

    #[test]
    fn host_grant_identity_round_trips_and_older_protocol_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path());
        let mut value = config(dir.path());
        assert_eq!(value.host_grant_id_for("h-1"), None);
        value.host_grant_id = Some("grant_01HZX:alpha-1".into());
        value
            .host_grant_ids
            .insert("h-2".into(), "grant_second".into());
        store.save(&value).unwrap();
        let loaded = store.load().unwrap().unwrap();
        let mut expected = value.clone();
        expected.schema = CONFIG_SCHEMA.into();
        assert_eq!(loaded, expected);
        assert_eq!(loaded.host_grant_id_for("h-1"), Some("grant_01HZX:alpha-1"));
        assert_eq!(loaded.host_grant_id_for("h-2"), Some("grant_second"));
        assert_eq!(loaded.host_grant_id_for("h-3"), None);

        // An older protocol instance must be reopened with its original build.
        let mut legacy = serde_json::json!({
            "schema": CONFIG_SCHEMA,
            "access_url": "https://access.test/",
            "host_id": "h-1",
            "device_id": "d-1",
            "protocol_version": whalerein_proto::MIN_SUPPORTED_PROTOCOL_VERSION - 1,
        });
        let file = dir.path().join(CONFIG_FILE);
        std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(matches!(store.load(), Err(CoreError::ProtocolIncompatible)));
        legacy["protocol_version"] = serde_json::json!(whalerein_proto::PROTOCOL_VERSION);
        std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.host_grant_id, None);
        assert!(loaded.host_grant_ids.is_empty());
        assert_eq!(loaded.host_grant_id_for("h-1"), None);
        store.save(&loaded).unwrap();
        let encoded = std::fs::read_to_string(&file).unwrap();
        assert!(!encoded.contains("host_grant_id"));
        assert!(!encoded.contains("host_grant_ids"));
    }

    #[test]
    fn an_empty_persisted_grant_identity_is_treated_as_absent() {
        let mut value = config(Path::new("."));
        value.host_grant_id = Some(String::new());
        value.host_grant_ids.insert("h-2".into(), String::new());
        assert!(value.validate().is_ok());
        assert_eq!(value.host_grant_id_for("h-1"), None);
        assert_eq!(value.host_grant_id_for("h-2"), None);
        // Recording an empty Host answer never invents or clears an identity.
        value.set_host_grant_id("h-1", "");
        assert_eq!(value.host_grant_id.as_deref(), Some(""));
        assert_eq!(value.host_grant_id_for("h-1"), None);
        value.set_host_grant_id("h-1", "grant_kept");
        value.set_host_grant_id("h-1", "");
        assert_eq!(value.host_grant_id.as_deref(), Some("grant_kept"));
    }

    #[test]
    fn invalid_host_grant_identity_is_rejected() {
        let mut value = config(Path::new("."));
        for invalid in [
            "a".repeat(129),
            "has space".into(),
            "has\nnewline".into(),
            "has|separator".into(),
            "has/slash".into(),
            "鲸".into(),
        ] {
            value.host_grant_id = Some(invalid.clone());
            assert!(
                matches!(value.validate(), Err(CoreError::Config(_))),
                "expected reject for {invalid:?}"
            );
        }
        value.host_grant_id = None;
        value.host_grant_ids.insert("h-2".into(), "a".repeat(129));
        assert!(matches!(value.validate(), Err(CoreError::Config(_))));
        value.host_grant_ids.insert(String::new(), "grant".into());
        assert!(matches!(value.validate(), Err(CoreError::Config(_))));
    }

    #[test]
    fn a_pre_cutover_regional_state_with_mqtt_url_still_opens() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ConfigStore::for_instance_with_policy(dir.path(), TransportSecurityPolicy::StrictHttps);
        let fixture = serde_json::json!({
            "schema": REGIONAL_SCHEMA,
            "access_url": "https://access.test/",
            "host_id": "h-1",
            "device_id": "d-1",
            "protocol_version": whalerein_proto::PROTOCOL_VERSION,
            "mqtt_url": "mqtts://access.test:8883",
        });
        let file = dir.path().join(REGIONAL_STATE_FILE);
        std::fs::write(&file, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.host_id, "h-1");
        assert_eq!(loaded.device_id, "d-1");
        // The retired broker endpoint is residue: the WS endpoint is derived
        // from `access_url`, never taken from `mqtt_url`.
        assert_eq!(loaded.ws_url, None);
        store.save(&loaded).unwrap();
        let rewritten = std::fs::read_to_string(&file).unwrap();
        assert!(!rewritten.contains("mqtt_url"));
        assert!(!rewritten.contains("mqtts://"));
        assert!(store.load().unwrap().is_some());
    }

    #[test]
    fn a_pre_cutover_mqtt_url_that_is_already_a_websocket_override_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            ConfigStore::for_instance_with_policy(dir.path(), TransportSecurityPolicy::StrictHttps);
        let fixture = serde_json::json!({
            "schema": REGIONAL_SCHEMA,
            "access_url": "https://access.test/",
            "host_id": "h-1",
            "device_id": "d-1",
            "protocol_version": whalerein_proto::PROTOCOL_VERSION,
            "mqtt_url": "wss://access.test/v1/ws",
        });
        std::fs::write(
            dir.path().join(REGIONAL_STATE_FILE),
            serde_json::to_vec(&fixture).unwrap(),
        )
        .unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().ws_url.as_deref(),
            Some("wss://access.test/v1/ws")
        );
    }

    #[test]
    fn unknown_configuration_fields_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let unknown = serde_json::json!({
            "schema": CONFIG_SCHEMA,
            "access_url": "https://access.test/",
            "host_id": "h-1",
            "device_id": "d-1",
            "protocol_version": 1,
            "unexpected": true,
        });
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            serde_json::to_vec(&unknown).unwrap(),
        )
        .unwrap();
        let store = ConfigStore::new(dir.path());
        assert!(store.load().is_err());
    }

    #[test]
    fn pinned_host_fingerprints_require_a_complete_sha256_hex_value() {
        let mut value = config(Path::new("."));
        for pin in ["f".repeat(63), "f".repeat(65), "z".repeat(64)] {
            value.host_fingerprint = Some(pin);
            assert!(matches!(value.validate(), Err(CoreError::Config(_))));
        }
        value.host_fingerprint = Some("AB".repeat(32));
        assert!(value.validate().is_ok());
    }

    #[test]
    fn rejects_non_json_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), b"not json").unwrap();
        let store = ConfigStore::new(dir.path());
        assert!(store.load().is_err());
    }

    #[test]
    fn config_file_permissions_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path());
        store.save(&config(dir.path())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn data_directory_environment_edge_cases_keep_the_documented_precedence() {
        let _guard = serial();
        let previous = std::env::var("WHALEREIN_DATA_DIR").ok();
        // An empty value means "unset", not "current directory".
        std::env::set_var("WHALEREIN_DATA_DIR", "");
        let default = default_data_dir();
        assert!(!default.as_os_str().is_empty());
        assert_ne!(default, PathBuf::from(""));
        // A relative override is preserved verbatim; the CLI resolves nothing.
        std::env::set_var("WHALEREIN_DATA_DIR", "relative/profile");
        assert_eq!(default_data_dir(), PathBuf::from("relative/profile"));
        // A path with a trailing separator is kept as written.
        std::env::set_var("WHALEREIN_DATA_DIR", "/tmp/profile/");
        assert_eq!(default_data_dir(), PathBuf::from("/tmp/profile/"));
        match previous {
            Some(previous) => std::env::set_var("WHALEREIN_DATA_DIR", previous),
            None => std::env::remove_var("WHALEREIN_DATA_DIR"),
        }
    }

    #[test]
    fn a_missing_or_unreadable_ca_file_is_reported_by_the_caller() {
        let _guard = serial();
        let previous = std::env::var("WHALEREIN_CA_FILE").ok();
        std::env::set_var("WHALEREIN_CA_FILE", "/definitely/not/a/ca.pem");
        // Core's accessor stays an Option so startup validation owns the error;
        // the CLI rejects it as invalid_configuration before any command runs.
        assert!(ca_pem_from_env().is_none());
        std::env::set_var("WHALEREIN_CA_FILE", "");
        assert!(ca_pem_from_env().is_none());
        match previous {
            Some(previous) => std::env::set_var("WHALEREIN_CA_FILE", previous),
            None => std::env::remove_var("WHALEREIN_CA_FILE"),
        }
    }

    #[test]
    fn uses_environment_override_for_default_data_directory() {
        let _guard = serial();
        let previous = std::env::var("WHALEREIN_DATA_DIR").ok();
        std::env::set_var("WHALEREIN_DATA_DIR", "/tmp/whalerein-test-dir");
        assert_eq!(default_data_dir(), PathBuf::from("/tmp/whalerein-test-dir"));
        std::env::remove_var("WHALEREIN_DATA_DIR");
        let default = default_data_dir();
        assert!(!default.as_os_str().is_empty());
        if let Some(previous) = previous {
            std::env::set_var("WHALEREIN_DATA_DIR", previous);
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::api::ClientService;

    fn profile(access_url: &str, host: &str) -> PersistedConfig {
        PersistedConfig::new(access_url.into(), None, host.into(), "device".into())
    }

    #[test]
    fn instance_service_selects_the_transport_policy() {
        assert_eq!(
            transport_policy_for(ClientService::WhaleReinCloud),
            TransportSecurityPolicy::StrictHttps
        );
        assert_eq!(
            transport_policy_for(ClientService::Standalone),
            TransportSecurityPolicy::StandaloneFlexible
        );

        // Cloud rejects a non-loopback plaintext origin even when it is valid
        // under the Standalone policy.
        let lan = profile("http://192.168.1.20:8080", "h-1");
        assert!(matches!(lan.validate(), Err(CoreError::Config(_))));
        lan.validate_with_policy(TransportSecurityPolicy::StandaloneFlexible)
            .expect("standalone accepts a LAN plaintext origin");
        // Loopback plaintext stays valid for both.
        profile("http://127.0.0.1:8080", "h-1")
            .validate()
            .expect("Cloud loopback plaintext");
    }

    #[test]
    fn standalone_policy_derives_a_plaintext_websocket_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::for_instance_with_policy(
            dir.path(),
            TransportSecurityPolicy::StandaloneFlexible,
        );
        let mut config = profile("http://192.168.1.20:8080/", "h-1");
        config.ws_url = Some("ws://192.168.1.20:8080/v1/ws".into());
        store.save(&config).unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().ws_url.as_deref(),
            Some("ws://192.168.1.20:8080/v1/ws")
        );
        // The Cloud policy refuses the same profile.
        let strict =
            ConfigStore::for_instance_with_policy(dir.path(), TransportSecurityPolicy::StrictHttps);
        assert!(matches!(strict.load(), Err(CoreError::Config(_))));
        assert_eq!(
            canonical_ws_url_with_policy(
                "http://192.168.1.20:8080",
                TransportSecurityPolicy::StandaloneFlexible
            )
            .unwrap(),
            "ws://192.168.1.20:8080/v1/ws"
        );
        assert!(canonical_ws_url("http://192.168.1.20:8080").is_err());
    }

    #[test]
    fn saving_a_profile_refuses_a_same_authority_https_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::for_instance_with_policy(
            dir.path(),
            TransportSecurityPolicy::StandaloneFlexible,
        );
        store
            .save(&profile("https://access.test:8443/", "h-1"))
            .unwrap();
        assert!(matches!(
            store.save(&profile("http://access.test:8443/", "h-1")),
            Err(CoreError::InsecureDowngrade)
        ));
        // The refused value was never installed.
        assert_eq!(
            store.load().unwrap().unwrap().access_url,
            "https://access.test:8443/"
        );
        // A different host is a different server rather than a downgrade and is
        // accepted by the store (the pairing path reports the mismatch).
        store
            .save(&profile("http://other.test:8443/", "h-1"))
            .unwrap();
        // The Cloud policy is not subject to the downgrade rewrite rule: a
        // non-loopback plaintext origin cannot be stored at all.
        let strict =
            ConfigStore::for_instance_with_policy(dir.path(), TransportSecurityPolicy::StrictHttps);
        assert!(strict
            .save(&profile("http://other.test:8443/", "h-1"))
            .is_err());
    }

    #[test]
    fn deleting_the_profile_unpairs_without_touching_the_instance() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::for_instance_with_policy(
            dir.path(),
            TransportSecurityPolicy::StandaloneFlexible,
        );
        store.save(&profile("https://access.test/", "h-1")).unwrap();
        assert!(store.load().unwrap().is_some());
        store.delete().unwrap();
        assert!(store.load().unwrap().is_none());
        // Idempotent: an interrupted unpair can repeat the delete.
        store.delete().unwrap();
        // The instance directory itself is not part of the profile.
        assert!(dir.path().is_dir());
    }
}
