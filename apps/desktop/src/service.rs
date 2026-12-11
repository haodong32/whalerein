//! Non-secret service settings and environment-scoped broker provisioning.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use whalerein_hub::cloud::{BrokerCredential, CloudEnrollment, CloudEnrollmentConfig};
use whalerein_hub::transport::crypto::HostIdentity;

pub use crate::auth::SignInView;

/// Environment variable naming the PEM root used by the local Cloud service.
pub const CA_ENV: &str = "WHALEREIN_CLOUD_CA";
/// Persisted selection file inside the app data directory.
pub const SERVICE_FILE: &str = "service.json";

/// Standalone (local-only) or Cloud service mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Standalone,
    Cloud,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Cloud => "cloud",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "standalone" => Ok(Self::Standalone),
            "cloud" => Ok(Self::Cloud),
            other => Err(format!("unknown service mode: {other}")),
        }
    }
}

/// Official Cloud environment. Production is the default when unspecified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudEnvironment {
    Local,
    Staging,
    #[default]
    Production,
}

impl CloudEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Staging => "staging",
            Self::Production => "production",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "local" => Ok(Self::Local),
            "staging" => Ok(Self::Staging),
            "production" => Ok(Self::Production),
            other => Err(format!("unknown Cloud environment: {other}")),
        }
    }

    /// Compiled-in origin and service identity for this environment.
    pub fn catalog(self) -> CatalogEntry {
        match self {
            Self::Local => CatalogEntry {
                api_origin: "https://app.whalerein.test",
                issuer: "https://auth.whalerein.test/oidc",
                service: "official-local",
            },
            Self::Staging => CatalogEntry {
                api_origin: "https://app.staging.whalerein.com",
                issuer: "https://auth.staging.whalerein.com/oidc",
                service: "official-staging",
            },
            Self::Production => CatalogEntry {
                api_origin: "https://app.whalerein.com",
                issuer: "https://login.whalerein.com/oidc",
                service: "official-production",
            },
        }
    }
}

/// One baked catalog row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogEntry {
    pub api_origin: &'static str,
    pub issuer: &'static str,
    pub service: &'static str,
}

/// Persisted, non-secret service selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub mode: Mode,
    #[serde(default)]
    pub environment: CloudEnvironment,
    #[serde(default)]
    pub standalone_relay: Option<String>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Cloud,
            environment: CloudEnvironment::Production,
            standalone_relay: None,
        }
    }
}

impl ServiceConfig {
    pub fn relay(&self) -> Option<String> {
        self.standalone_relay.clone().or_else(|| {
            std::env::var("WHALEREIN_HUB_MQTT")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
    }
}

pub fn allow_environment_selection() -> bool {
    cfg!(debug_assertions) || std::env::var("WHALEREIN_HUB_DEBUG_ENV").as_deref() == Ok("1")
}

pub fn load_config(data_dir: &Path) -> Result<Option<ServiceConfig>, String> {
    let mut config: ServiceConfig = match std::fs::read(data_dir.join(SERVICE_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("service settings are invalid: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("service settings could not be read: {error}")),
    };
    if !allow_environment_selection() {
        config.environment = CloudEnvironment::Production;
    }
    Ok(Some(config))
}

pub fn save_config(data_dir: &Path, config: &ServiceConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|error| format!("service settings could not be encoded: {error}"))?;
    write_private_atomic(&data_dir.join(SERVICE_FILE), &bytes)
}

pub fn split_relay(value: &str) -> Result<(&str, u16), String> {
    let error = || "Enter a relay address as hostname:port.".to_string();
    let (host, port) = value.trim().rsplit_once(':').ok_or_else(error)?;
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(error)?;
    if let Some(ipv6) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        ipv6.parse::<std::net::Ipv6Addr>().map_err(|_| error())?;
        return Ok((ipv6, port));
    }
    if host.is_empty()
        || !host
            .bytes()
            .all(|part| part.is_ascii_alphanumeric() || matches!(part, b'.' | b'-'))
    {
        return Err(error());
    }
    Ok((host, port))
}

const ENVIRONMENTS: [CloudEnvironment; 3] = [
    CloudEnvironment::Local,
    CloudEnvironment::Staging,
    CloudEnvironment::Production,
];

fn credential_path(data_dir: &Path, environment: CloudEnvironment) -> PathBuf {
    data_dir.join(format!("broker-credential-{}.json", environment.as_str()))
}

pub fn save_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
    credential: &BrokerCredential,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(credential)
        .map_err(|_| "Cloud broker credential could not be encoded.".to_string())?;
    write_private_atomic(&credential_path(data_dir, environment), &bytes)
}

pub fn read_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
    workspace: &str,
) -> Option<BrokerCredential> {
    let bytes = std::fs::read(credential_path(data_dir, environment)).ok()?;
    let credential: BrokerCredential = serde_json::from_slice(&bytes).ok()?;
    (credential.environment == environment.as_str()
        && credential.service == environment.catalog().service
        && credential.workspace_id == workspace)
        .then_some(credential)
}

fn remove_file(path: &Path) -> Result<bool, String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("A local Cloud credential could not be removed.".to_string()),
    }
}

pub fn remove_credential(data_dir: &Path, environment: CloudEnvironment) -> Result<(), String> {
    remove_file(&credential_path(data_dir, environment)).map(|_| ())
}

pub fn remove_legacy_credentials(data_dir: &Path) -> Result<bool, String> {
    let mut removed = false;
    for environment in ENVIRONMENTS {
        let path = data_dir.join(format!("cloud-credential-{}.json", environment.as_str()));
        removed |= remove_file(&path)?;
    }
    Ok(removed)
}

pub fn enrollment_client(
    environment: CloudEnvironment,
    host_id: &str,
    identity: HostIdentity,
) -> Result<CloudEnrollment, String> {
    let catalog = environment.catalog();
    let ca_pem = if environment == CloudEnvironment::Local {
        std::env::var_os(CA_ENV)
            .map(std::fs::read)
            .transpose()
            .map_err(|_| "Could not read the configured Cloud CA.".to_string())?
    } else {
        None
    };
    CloudEnrollment::new(
        CloudEnrollmentConfig {
            api_origin: catalog.api_origin.to_string(),
            host_id: host_id.to_string(),
            display_name: host_name(),
            service: catalog.service.to_string(),
            environment: environment.as_str().to_string(),
            allow_loopback: environment == CloudEnvironment::Local,
            ca_pem,
        },
        identity,
    )
    .map_err(|error| error.to_string())
}

pub fn host_name() -> String {
    hostname::get()
        .ok()
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
        .map(|name| name.chars().take(120).collect())
        .unwrap_or_else(|| "WhaleRein Hub".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSettings {
    pub mode: String,
    pub cloud_environment: String,
    pub allow_environment_selection: bool,
    pub account_email: Option<String>,
    pub standalone_relay: Option<String>,
    pub host_name: Option<String>,
    pub host_id: Option<String>,
    pub fingerprint: Option<String>,
    pub enrolled: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct ServiceRuntime {
    pub data_dir: PathBuf,
    pub installation_id: String,
    pub host_name: Option<String>,
    pub fingerprint: Option<String>,
    pub configured: ServiceConfig,
    pub account: Option<crate::auth::Account>,
    pub enrolled: bool,
    pub error: Option<String>,
}

impl ServiceRuntime {
    pub fn settings(&self) -> ServiceSettings {
        ServiceSettings {
            mode: self.configured.mode.as_str().to_string(),
            cloud_environment: self.configured.environment.as_str().to_string(),
            allow_environment_selection: allow_environment_selection(),
            account_email: self.account.as_ref().map(|value| value.email().to_string()),
            standalone_relay: self.configured.relay(),
            host_name: self.host_name.clone(),
            host_id: (!self.installation_id.is_empty()).then(|| {
                if self.configured.mode == Mode::Standalone {
                    if let Ok(host_id) = std::env::var("WHALEREIN_HUB_HOST_ID") {
                        let host_id = host_id.trim();
                        if !host_id.is_empty() {
                            return host_id.to_string();
                        }
                    }
                }
                self.installation_id.clone()
            }),
            fingerprint: self.fingerprint.clone(),
            enrolled: self.enrolled,
            error: self.error.clone(),
        }
    }
}

/// Validate a URL before handing it to the operating system opener.
///
/// Only HTTPS is accepted, plus plain HTTP to `127.0.0.1` for a local Cloud
/// deployment. The caller passes the result as one process argument, never
/// through a shell.
pub fn validate_external_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 2048 {
        return Err("the URL is empty or too long".to_string());
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("the URL contains whitespace or control characters".to_string());
    }
    if let Some(rest) = value.strip_prefix("https://") {
        validate_authority(rest)?;
        return Ok(value.to_string());
    }
    if let Some(rest) = value.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        // Reject URL userinfo outright: `127.0.0.1:80@evil.example` would pass
        // a naive host split while the browser connects to evil.example.
        if authority.contains('@') {
            return Err("plain HTTP is only allowed for 127.0.0.1".to_string());
        }
        let host = authority.split(':').next().unwrap_or_default();
        if host != "127.0.0.1" {
            return Err("plain HTTP is only allowed for 127.0.0.1".to_string());
        }
        validate_authority(rest)?;
        return Ok(value.to_string());
    }
    Err("only HTTPS URLs can be opened".to_string())
}

fn validate_authority(rest: &str) -> Result<(), String> {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') {
        return Err("the URL has no host".to_string());
    }
    Ok(())
}

/// Create (or tighten) the private state directory.
fn ensure_private_directory(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| "Hub state directory permissions could not be secured".to_string())?;
    }
    Ok(())
}

/// Replace `path` atomically with a private temporary file in the same
/// directory. The temporary file is created with its final mode before any
/// content is written and is renamed into place after it is durable.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Hub state path has no parent".to_string())?;
    ensure_private_directory(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Hub state file name is invalid".to_string())?;
    use rand::RngCore;
    let mut nonce = [0u8; 8];
    rand::rng().fill_bytes(&mut nonce);
    let temporary = parent.join(format!(".{name}.{}.tmp", hex::encode(nonce)));
    let result = write_and_rename(&temporary, path, bytes);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(unix)]
fn write_and_rename(temporary: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options
        .open(temporary)
        .map_err(|error| format!("Hub state file could not be created: {error}"))?;
    std::fs::set_permissions(temporary, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| "Hub state file permissions could not be secured".to_string())?;
    file.write_all(bytes)
        .map_err(|error| format!("Hub state file could not be written: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("Hub state file could not be stored: {error}"))?;
    std::fs::rename(temporary, path)
        .map_err(|error| format!("Hub state file could not be replaced: {error}"))
}

#[cfg(not(unix))]
fn write_and_rename(temporary: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(temporary, bytes)
        .map_err(|error| format!("Hub state file could not be written: {error}"))?;
    std::fs::rename(temporary, path)
        .map_err(|error| format!("Hub state file could not be replaced: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(environment: CloudEnvironment, workspace: &str) -> BrokerCredential {
        BrokerCredential {
            mqtt_url: "mqtts://broker.example.test:8883".to_string(),
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node".to_string(),
            incarnation: "inc-1".to_string(),
            authority_public_key: "key".to_string(),
            access_origin: "https://access.example.test".to_string(),
            issuer: "https://login.example.test/oidc".to_string(),
            workspace_id: workspace.to_string(),
            region: "test".to_string(),
            service: environment.catalog().service.to_string(),
            environment: environment.as_str().to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "operation".to_string(),
        }
    }

    #[test]
    fn service_selectors_round_trip_and_reject_unknown_values() {
        for mode in [Mode::Standalone, Mode::Cloud] {
            assert_eq!(Mode::parse(mode.as_str()), Ok(mode));
        }
        assert_eq!(
            Mode::parse("hybrid").unwrap_err(),
            "unknown service mode: hybrid"
        );
        for environment in [
            CloudEnvironment::Local,
            CloudEnvironment::Staging,
            CloudEnvironment::Production,
        ] {
            assert_eq!(
                CloudEnvironment::parse(environment.as_str()),
                Ok(environment)
            );
        }
        assert_eq!(
            CloudEnvironment::parse("qa").unwrap_err(),
            "unknown Cloud environment: qa"
        );
        assert_eq!(CloudEnvironment::default(), CloudEnvironment::Production);
        assert_eq!(
            serde_json::to_string(&Mode::Standalone).unwrap(),
            "\"standalone\""
        );
        assert_eq!(
            serde_json::to_string(&CloudEnvironment::Staging).unwrap(),
            "\"staging\""
        );
    }

    #[test]
    fn each_environment_bakes_its_own_control_plane() {
        let local = CloudEnvironment::Local.catalog();
        assert_eq!(local.api_origin, "https://app.whalerein.test");
        assert_eq!(local.issuer, "https://auth.whalerein.test/oidc");
        assert_eq!(local.service, "official-local");
        let staging = CloudEnvironment::Staging.catalog();
        assert_eq!(staging.api_origin, "https://app.staging.whalerein.com");
        assert_eq!(staging.service, "official-staging");
        let production = CloudEnvironment::Production.catalog();
        assert_eq!(production.issuer, "https://login.whalerein.com/oidc");
        assert_eq!(production.service, "official-production");
    }

    #[test]
    fn relay_uses_the_persisted_value_before_the_environment() {
        let _guard = crate::test_support::env_lock();
        // Serialized by the test-only environment lock.
        std::env::set_var("WHALEREIN_HUB_MQTT", " relay.example:1883 ");
        let config = ServiceConfig {
            standalone_relay: Some("chosen.example:1883".to_string()),
            ..ServiceConfig::default()
        };
        assert_eq!(config.relay().as_deref(), Some("chosen.example:1883"));
        let empty = ServiceConfig::default();
        assert_eq!(empty.relay().as_deref(), Some(" relay.example:1883 "));
        // Serialized by the test-only environment lock.
        std::env::set_var("WHALEREIN_HUB_MQTT", "   ");
        assert_eq!(ServiceConfig::default().relay(), None);
        std::env::remove_var("WHALEREIN_HUB_MQTT");
        assert_eq!(ServiceConfig::default().relay(), None);
    }

    #[test]
    fn service_settings_refuse_a_state_path_that_is_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state");
        std::fs::write(&file, b"occupied").unwrap();
        let error = save_config(&file, &ServiceConfig::default()).unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn relay_parser_rejects_malformed_ipv6_and_ports() {
        for invalid in [
            "host:port",
            "[::1:1883",
            "host:-1",
            "host: 1",
            "2001:db8::1:1883",
        ] {
            assert!(split_relay(invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            split_relay("[2001:db8::1]:1883").unwrap(),
            ("2001:db8::1", 1883)
        );
    }

    #[test]
    fn credentials_reject_a_mismatched_environment() {
        let dir = tempfile::tempdir().unwrap();
        let staging = credential(CloudEnvironment::Staging, "workspace-a");
        save_credential(dir.path(), CloudEnvironment::Production, &staging).unwrap();
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "workspace-a").is_none());
    }

    #[test]
    fn malformed_service_settings_are_reported_not_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(SERVICE_FILE), b"{not json").unwrap();
        let error = load_config(dir.path()).unwrap_err();
        assert!(error.starts_with("service settings are invalid"), "{error}");

        let unreadable = tempfile::tempdir().unwrap();
        std::fs::create_dir(unreadable.path().join(SERVICE_FILE)).unwrap();
        let error = load_config(unreadable.path()).unwrap_err();
        assert!(
            error.starts_with("service settings could not be read"),
            "{error}"
        );
    }

    #[test]
    fn saving_settings_reports_a_failed_atomic_replace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(SERVICE_FILE)).unwrap();
        let error = save_config(dir.path(), &ServiceConfig::default()).unwrap_err();
        assert!(error.contains("could not be replaced"), "{error}");
        // The temporary file never survives a failed replace.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn credentials_are_environment_and_workspace_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let production = credential(CloudEnvironment::Production, "workspace-a");
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "workspace-a").is_none());
        save_credential(dir.path(), CloudEnvironment::Production, &production).unwrap();
        let restored = read_credential(dir.path(), CloudEnvironment::Production, "workspace-a")
            .expect("stored credential");
        assert_eq!(restored.workspace_id, "workspace-a");
        // A different environment, workspace or service never reuses it.
        assert!(read_credential(dir.path(), CloudEnvironment::Staging, "workspace-a").is_none());
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "workspace-b").is_none());
        let mut foreign_service = production.clone();
        foreign_service.service = "another-service".to_string();
        save_credential(dir.path(), CloudEnvironment::Production, &foreign_service).unwrap();
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "workspace-a").is_none());
        remove_credential(dir.path(), CloudEnvironment::Production).unwrap();
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "workspace-a").is_none());
        // Removing an absent credential is idempotent.
        remove_credential(dir.path(), CloudEnvironment::Production).unwrap();
    }

    #[test]
    fn unreadable_credentials_are_discarded_instead_of_panicking() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("broker-credential-production.json"),
            b"not a credential",
        )
        .unwrap();
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "w").is_none());
    }

    #[test]
    fn unremovable_credentials_surface_a_safe_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("broker-credential-production.json")).unwrap();
        assert_eq!(
            remove_credential(dir.path(), CloudEnvironment::Production),
            Err("A local Cloud credential could not be removed.".to_string())
        );
    }

    #[test]
    fn legacy_credentials_are_removed_for_every_environment() {
        let dir = tempfile::tempdir().unwrap();
        for environment in ENVIRONMENTS {
            std::fs::write(
                dir.path()
                    .join(format!("cloud-credential-{}.json", environment.as_str())),
                b"legacy",
            )
            .unwrap();
        }
        assert!(remove_legacy_credentials(dir.path()).unwrap());
        for environment in ENVIRONMENTS {
            assert!(!dir
                .path()
                .join(format!("cloud-credential-{}.json", environment.as_str()))
                .exists());
        }
        assert!(!remove_legacy_credentials(dir.path()).unwrap());
    }

    #[test]
    fn enrollment_clients_cover_every_environment() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let identity = || HostIdentity::generate();
        for environment in [
            CloudEnvironment::Production,
            CloudEnvironment::Staging,
            CloudEnvironment::Local,
        ] {
            enrollment_client(environment, "host-test", identity())
                .unwrap_or_else(|error| panic!("{environment:?}: {error}"));
        }
        let _guard = crate::test_support::env_lock();
        let missing = std::env::temp_dir().join("whalerein-missing-ca-test.pem");
        let _ = std::fs::remove_file(&missing);
        // Serialized by the test-only environment lock.
        std::env::set_var(CA_ENV, &missing);
        assert_eq!(
            enrollment_client(CloudEnvironment::Local, "host-test", identity())
                .map(|_| ())
                .unwrap_err(),
            "Could not read the configured Cloud CA."
        );
        let invalid = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            invalid.path(),
            b"-----BEGIN CERTIFICATE-----\nnot-base64!!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        // Serialized by the test-only environment lock.
        std::env::set_var(CA_ENV, invalid.path());
        let error = enrollment_client(CloudEnvironment::Local, "host-test", identity())
            .map(|_| ())
            .unwrap_err();
        assert!(
            error.contains("Cloud CA certificate is invalid")
                || error.contains("Cloud HTTP client configuration is invalid"),
            "{error}"
        );
        // Serialized by the test-only environment lock.
        std::env::remove_var(CA_ENV);
    }

    #[test]
    fn host_name_is_a_display_safe_non_empty_string() {
        let name = host_name();
        assert!(!name.is_empty());
        assert!(name.chars().count() <= 120);
        assert!(!name.chars().any(char::is_control));
    }

    #[test]
    fn service_settings_project_the_runtime_selection() {
        let _guard = crate::test_support::env_lock();
        let runtime = ServiceRuntime {
            data_dir: PathBuf::from("/tmp/hub"),
            installation_id: "installation-1".to_string(),
            host_name: Some("Studio".to_string()),
            fingerprint: Some("fingerprint-1".to_string()),
            configured: ServiceConfig {
                mode: Mode::Standalone,
                environment: CloudEnvironment::Staging,
                standalone_relay: Some("relay.example:1883".to_string()),
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: true,
            error: Some("reconnecting".to_string()),
        };
        let settings = runtime.settings();
        assert_eq!(settings.mode, "standalone");
        assert_eq!(settings.cloud_environment, "staging");
        assert_eq!(
            settings.account_email.as_deref(),
            Some("owner@example.test")
        );
        assert_eq!(
            settings.standalone_relay.as_deref(),
            Some("relay.example:1883")
        );
        assert_eq!(settings.host_name.as_deref(), Some("Studio"));
        assert_eq!(settings.host_id.as_deref(), Some("installation-1"));
        assert_eq!(settings.fingerprint.as_deref(), Some("fingerprint-1"));
        assert!(settings.enrolled);
        assert_eq!(settings.error.as_deref(), Some("reconnecting"));
        assert_eq!(
            settings.allow_environment_selection,
            allow_environment_selection()
        );

        let empty = ServiceRuntime::default().settings();
        assert_eq!(empty.mode, "cloud");
        assert_eq!(empty.host_id, None);
        assert_eq!(empty.account_email, None);
    }

    #[test]
    fn standalone_settings_prefer_the_access_host_id_override() {
        let _guard = crate::test_support::env_lock();
        let runtime = ServiceRuntime {
            installation_id: "installation-1".to_string(),
            configured: ServiceConfig {
                mode: Mode::Standalone,
                ..ServiceConfig::default()
            },
            ..ServiceRuntime::default()
        };
        // Serialized by the test-only environment lock.
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "  access-host  ");
        assert_eq!(
            runtime.settings().host_id.as_deref(),
            Some("access-host"),
            "the trimmed Access host id wins in Standalone mode"
        );
        // Serialized by the test-only environment lock.
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "   ");
        assert_eq!(
            runtime.settings().host_id.as_deref(),
            Some("installation-1")
        );
        // Serialized by the test-only environment lock.
        std::env::remove_var("WHALEREIN_HUB_HOST_ID");
        let cloud = ServiceRuntime {
            installation_id: "installation-1".to_string(),
            ..ServiceRuntime::default()
        };
        // Serialized by the test-only environment lock.
        std::env::set_var("WHALEREIN_HUB_HOST_ID", "ignored-host");
        assert_eq!(cloud.settings().host_id.as_deref(), Some("installation-1"));
        // Serialized by the test-only environment lock.
        std::env::remove_var("WHALEREIN_HUB_HOST_ID");
    }

    #[test]
    fn external_url_validation_rejects_every_unsafe_shape() {
        assert_eq!(
            validate_external_url("   ").unwrap_err(),
            "the URL is empty or too long"
        );
        let long = format!("https://example.test/{}", "a".repeat(2048));
        assert_eq!(
            validate_external_url(&long).unwrap_err(),
            "the URL is empty or too long"
        );
        assert_eq!(
            validate_external_url("https://example.test/a\nb").unwrap_err(),
            "the URL contains whitespace or control characters"
        );
        assert_eq!(
            validate_external_url("https:///path").unwrap_err(),
            "the URL has no host"
        );
        assert_eq!(
            validate_external_url("https://:443/path").unwrap_err(),
            "the URL has no host"
        );
        assert_eq!(
            validate_external_url("http://localhost:8080").unwrap_err(),
            "plain HTTP is only allowed for 127.0.0.1"
        );
        assert_eq!(
            validate_external_url("ftp://example.test").unwrap_err(),
            "only HTTPS URLs can be opened"
        );
        assert_eq!(
            validate_external_url("https://example.test/path?x=1#frag").unwrap(),
            "https://example.test/path?x=1#frag"
        );
        assert_eq!(
            validate_external_url(" http://127.0.0.1:18090/status ").unwrap(),
            "http://127.0.0.1:18090/status"
        );
    }

    #[cfg(unix)]
    #[test]
    fn credential_files_are_private_to_the_current_user() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        save_credential(
            &nested,
            CloudEnvironment::Production,
            &credential(CloudEnvironment::Production, "w"),
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(nested.join("broker-credential-production.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn fresh_install_uses_cloud_and_persists_standalone_relay() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_config(dir.path()).unwrap(), None);
        assert_eq!(ServiceConfig::default().mode, Mode::Cloud);
        let config = ServiceConfig {
            mode: Mode::Standalone,
            standalone_relay: Some("relay.example:1883".to_string()),
            ..ServiceConfig::default()
        };
        save_config(dir.path(), &config).unwrap();
        assert_eq!(load_config(dir.path()).unwrap(), Some(config));
    }

    #[test]
    fn upgrade_removes_old_credentials_without_touching_host_state() {
        let dir = tempfile::tempdir().unwrap();
        let obsolete = dir.path().join("cloud-credential-production.json");
        std::fs::write(&obsolete, b"obsolete-format").unwrap();
        let host = dir.path().join("host");
        std::fs::create_dir(&host).unwrap();
        let sqlite = host.join("hub.sqlite3");
        std::fs::write(&sqlite, b"untouched-agent-state").unwrap();

        assert!(remove_legacy_credentials(dir.path()).unwrap());
        assert!(!obsolete.exists());
        assert_eq!(std::fs::read(&sqlite).unwrap(), b"untouched-agent-state");
        assert!(!remove_legacy_credentials(dir.path()).unwrap());
    }

    #[test]
    fn relay_address_requires_a_host_and_valid_port() {
        assert_eq!(
            split_relay(" localhost:1883 ").unwrap(),
            ("localhost", 1883)
        );
        assert_eq!(split_relay("[::1]:1883").unwrap(), ("::1", 1883));
        for invalid in [
            "",
            "mqtt://host:1883",
            "host:0",
            ":1883",
            "host:66000",
            "a b:80",
        ] {
            assert!(split_relay(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn external_urls_are_restricted() {
        assert!(validate_external_url("https://app.whalerein.com/").is_ok());
        assert!(validate_external_url("http://127.0.0.1:18090/").is_ok());
        assert!(validate_external_url("http://127.0.0.1.evil.com").is_err());
        assert!(validate_external_url("http://127.0.0.1:80@evil.example/").is_err());
        assert!(validate_external_url("http://user@127.0.0.1/").is_err());
        assert!(validate_external_url("file:///etc/passwd").is_err());
        assert!(validate_external_url("https://").is_err());
        assert!(validate_external_url("https://example.com/a b").is_err());
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn release_build_locks_environment_to_production_by_default() {
        let _guard = std::env::var_os("WHALEREIN_HUB_DEBUG_ENV");
        assert!(
            _guard.is_none(),
            "run release gating test without WHALEREIN_HUB_DEBUG_ENV set"
        );
        assert!(!allow_environment_selection());
        let dir = tempfile::tempdir().unwrap();
        save_config(
            dir.path(),
            &ServiceConfig {
                mode: Mode::Cloud,
                environment: CloudEnvironment::Staging,
                standalone_relay: None,
            },
        )
        .unwrap();
        let loaded = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.environment, CloudEnvironment::Production);
    }
}
