//! Service-mode and Cloud-environment configuration for the Hub desktop app.
//!
//! The desktop app persists one non-secret selection in `<state-dir>/service.json`.
//! Cloud credentials stay in private files scoped by environment, so switching
//! environments never reuses another service's authority.
//!
//! The origins and service ids below mirror the baked client catalog at
//! `contracts/client-environment/catalog.json`. The desktop shell does not read
//! that file at runtime, so the catalog is compiled in here.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use whalerein_hub::cloud::{
    BrokerCredential, CloudEnrollment, CloudEnrollmentConfig, EnrollmentIntent,
};
use whalerein_hub::transport::crypto::HostIdentity;

/// Environment variable naming an explicit Cloud credential JSON file.
pub const CREDENTIAL_ENV: &str = "WHALEREIN_CLOUD_CREDENTIAL";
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
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Standalone,
            environment: CloudEnvironment::Production,
        }
    }
}

/// Read `service.json`. A missing file is not an error: the caller keeps the
/// legacy environment-derived behavior.
pub fn load_config(data_dir: &Path) -> Result<Option<ServiceConfig>, String> {
    let path = data_dir.join(SERVICE_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("service settings could not be read: {error}")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("service settings are invalid: {error}"))
}

/// Persist the selection atomically with mode 0600.
pub fn save_config(data_dir: &Path, config: &ServiceConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|error| format!("service settings could not be encoded: {error}"))?;
    write_private_atomic(&data_dir.join(SERVICE_FILE), &bytes)
}

/// Environment-scoped Cloud credential path.
pub fn credential_path(data_dir: &Path, environment: CloudEnvironment) -> PathBuf {
    data_dir.join(format!("cloud-credential-{}.json", environment.as_str()))
}

/// Persist an enrolled broker credential atomically with mode 0600.
pub fn save_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
    credential: &BrokerCredential,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(credential)
        .map_err(|error| format!("Cloud credential could not be encoded: {error}"))?;
    write_private_atomic(&credential_path(data_dir, environment), &bytes)
}

/// Look up the credential for one environment.
///
/// `WHALEREIN_CLOUD_CREDENTIAL` (a path to a JSON credential) wins for
/// compatibility with existing deployments; otherwise the environment-scoped
/// file is used.
pub fn read_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
) -> Result<Option<BrokerCredential>, String> {
    if let Some(path) = std::env::var_os(CREDENTIAL_ENV) {
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("Cloud credential could not be read: {error}"))?;
        let credential = parse_credential(&bytes)?;
        validate_credential(&credential, environment)?;
        return Ok(Some(credential));
    }
    read_credential_file(data_dir, environment)
}

/// Read only the environment-scoped credential file.
pub fn read_credential_file(
    data_dir: &Path,
    environment: CloudEnvironment,
) -> Result<Option<BrokerCredential>, String> {
    let path = credential_path(data_dir, environment);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cloud credential could not be read: {error}")),
    };
    let credential = parse_credential(&bytes)?;
    validate_credential(&credential, environment)?;
    Ok(Some(credential))
}

fn parse_credential(bytes: &[u8]) -> Result<BrokerCredential, String> {
    serde_json::from_slice(bytes).map_err(|error| format!("Cloud credential is invalid: {error}"))
}

fn validate_credential(
    credential: &BrokerCredential,
    environment: CloudEnvironment,
) -> Result<(), String> {
    if credential.environment != environment.as_str() {
        return Err(format!(
            "Cloud credential belongs to environment '{}', but '{}' is selected",
            credential.environment,
            environment.as_str()
        ));
    }
    if !credential.service.is_empty() && credential.service != environment.catalog().service {
        return Err(format!(
            "Cloud credential service '{}' does not match '{}'",
            credential.service,
            environment.catalog().service
        ));
    }
    Ok(())
}

/// Explain an unenrolled Cloud selection without leaking any path or secret.
pub fn missing_credential_message(environment: CloudEnvironment) -> String {
    format!(
        "Cloud ({}) is selected, but this Hub is not enrolled yet. Use Connect Cloud below to enroll.",
        environment.as_str()
    )
}

/// Build an enrollment client for the compiled-in catalog entry.
pub fn enrollment_client(
    environment: CloudEnvironment,
    host_id: &str,
    identity: HostIdentity,
) -> Result<CloudEnrollment, String> {
    let catalog = environment.catalog();
    let ca_pem = std::env::var_os(CA_ENV).and_then(|path| std::fs::read(path).ok());
    CloudEnrollment::new(
        CloudEnrollmentConfig {
            api_origin: catalog.api_origin.to_string(),
            issuer: catalog.issuer.to_string(),
            host_id: host_id.to_string(),
            display_name: "WhaleRein Hub".to_string(),
            locale: "en".to_string(),
            service: catalog.service.to_string(),
            environment: environment.as_str().to_string(),
            allow_loopback: environment == CloudEnvironment::Local,
            ca_pem,
        },
        identity,
    )
    .map_err(|error| error.to_string())
}

/// Wait for approval, enroll, and persist the credential and selection.
///
/// The credential is written first, exactly as the Cloud enrollment contract
/// requires; the selection is written only after both files are durable.
pub async fn poll_and_enroll(
    client: &CloudEnrollment,
    intent: &EnrollmentIntent,
) -> Result<BrokerCredential, String> {
    let approved = client
        .poll(intent)
        .await
        .map_err(|error| error.to_string())?;
    client
        .enroll(&approved)
        .await
        .map_err(|error| error.to_string())
}

/// Persist an approved credential and the matching selection.
pub fn persist_enrollment(
    data_dir: &Path,
    environment: CloudEnvironment,
    credential: &BrokerCredential,
) -> Result<(), String> {
    save_credential(data_dir, environment, credential)?;
    save_config(
        data_dir,
        &ServiceConfig {
            mode: Mode::Cloud,
            environment,
        },
    )
}

/// Wait for approval, enroll, and persist the credential and selection.
///
/// The credential is written first, exactly as the Cloud enrollment contract
/// requires; the selection is written only after both files are durable.
#[cfg(test)]
pub async fn poll_and_persist(
    client: &CloudEnrollment,
    intent: &EnrollmentIntent,
    data_dir: &Path,
    environment: CloudEnvironment,
) -> Result<BrokerCredential, String> {
    let credential = poll_and_enroll(client, intent).await?;
    persist_enrollment(data_dir, environment, &credential)?;
    Ok(credential)
}

/// Display-safe settings returned to the tray UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSettings {
    /// Active mode of the running Host (not the persisted selection).
    pub mode: String,
    pub cloud_environment: String,
    /// Persisted selection; takes effect after a restart.
    pub configured_mode: String,
    /// Whether a Cloud credential is available for the configured environment.
    pub enrolled: bool,
    pub restart_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Process-local service state owned by the tray.
#[derive(Debug, Clone)]
pub struct ServiceRuntime {
    pub data_dir: PathBuf,
    pub installation_id: String,
    pub active_mode: Mode,
    pub configured: ServiceConfig,
    pub enrolled: bool,
    pub restart_required: bool,
    pub error: Option<String>,
}

impl Default for ServiceRuntime {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::new(),
            installation_id: String::new(),
            active_mode: Mode::Standalone,
            configured: ServiceConfig::default(),
            enrolled: false,
            restart_required: false,
            error: None,
        }
    }
}

impl ServiceRuntime {
    pub fn settings(&self) -> ServiceSettings {
        ServiceSettings {
            mode: self.active_mode.as_str().to_string(),
            cloud_environment: self.configured.environment.as_str().to_string(),
            configured_mode: self.configured.mode.as_str().to_string(),
            enrolled: self.enrolled,
            restart_required: self.restart_required,
            error: self.error.clone(),
        }
    }
}

/// Cloud enrollment progress shown by the tray.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EnrollmentPhase {
    #[default]
    Idle,
    Waiting,
    Approved,
    Error,
}

impl EnrollmentPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Waiting => "waiting",
            Self::Approved => "approved",
            Self::Error => "error",
        }
    }
}

/// In-flight or last completed enrollment.
#[derive(Clone, Default)]
pub struct EnrollmentState {
    pub phase: EnrollmentPhase,
    pub approval_url: Option<String>,
    pub intent: Option<EnrollmentIntent>,
    pub error: Option<String>,
}

impl EnrollmentState {
    pub fn begin(&mut self, intent: EnrollmentIntent) {
        self.phase = EnrollmentPhase::Waiting;
        self.approval_url = Some(intent.approve_url.clone());
        self.intent = Some(intent);
        self.error = None;
    }

    pub fn approve(&mut self) {
        self.phase = EnrollmentPhase::Approved;
        self.error = None;
    }

    pub fn fail(&mut self, error: String) {
        self.phase = EnrollmentPhase::Error;
        self.error = Some(error);
    }

    pub fn view(&self) -> EnrollmentView {
        EnrollmentView {
            state: self.phase.as_str().to_string(),
            approval_url: self.approval_url.clone(),
            error: self.error.clone(),
        }
    }
}

/// Serialized enrollment status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollmentView {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    fn temporary_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "whalerein-hub-service-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn enrollment_intent(approval_url: &str) -> EnrollmentIntent {
        EnrollmentIntent {
            id: "req-1".to_string(),
            intent_id: "intent-1".to_string(),
            approve_url: approval_url.to_string(),
            poll_token: "poll-token".to_string(),
            expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 60_000,
            poll_after_ms: 100,
            fingerprint: String::new(),
            display_fingerprint: String::new(),
            state: "awaiting_approval".to_string(),
        }
    }

    fn credential(environment: &str, service: &str) -> BrokerCredential {
        BrokerCredential {
            mqtt_url: "mqtts://broker.example:8883".to_string(),
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node".to_string(),
            incarnation: "1".to_string(),
            authority_public_key: "authority".to_string(),
            access_origin: "https://access.example".to_string(),
            issuer: "https://cloud.example".to_string(),
            workspace_id: "ws".to_string(),
            region: "local".to_string(),
            service: service.to_string(),
            environment: environment.to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        }
    }

    // Test-only STANDARD base64 for the approved Host key binding.
    fn standard_base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut encoded = String::new();
        for chunk in bytes.chunks(3) {
            let first = chunk[0];
            let second = *chunk.get(1).unwrap_or(&0);
            let third = *chunk.get(2).unwrap_or(&0);
            encoded.push(ALPHABET[(first >> 2) as usize] as char);
            encoded.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
            if chunk.len() > 1 {
                encoded.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
            } else {
                encoded.push('=');
            }
            if chunk.len() > 2 {
                encoded.push(ALPHABET[(third & 0x3f) as usize] as char);
            } else {
                encoded.push('=');
            }
        }
        encoded
    }

    #[test]
    fn service_config_round_trips_atomically_and_privately() {
        let dir = temporary_dir("config");
        let selected = ServiceConfig {
            mode: Mode::Cloud,
            environment: CloudEnvironment::Staging,
        };
        save_config(&dir, &selected).unwrap();
        assert_eq!(load_config(&dir).unwrap(), Some(selected.clone()));

        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(SERVICE_FILE)).unwrap()).unwrap();
        assert_eq!(raw["mode"], "cloud");
        assert_eq!(raw["environment"], "staging");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join(SERVICE_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // Replacing the selection must keep the same private mode.
        save_config(&dir, &ServiceConfig::default()).unwrap();
        assert_eq!(load_config(&dir).unwrap(), Some(ServiceConfig::default()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.join(SERVICE_FILE))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_config_keeps_legacy_behavior() {
        let dir = temporary_dir("missing");
        assert_eq!(load_config(&dir).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalid_modes_and_environments_are_rejected() {
        assert!(Mode::parse("cloud").is_ok());
        assert!(Mode::parse("standalone").is_ok());
        assert!(Mode::parse("Cloud").is_err());
        assert!(Mode::parse("").is_err());

        assert!(CloudEnvironment::parse("local").is_ok());
        assert!(CloudEnvironment::parse("staging").is_ok());
        assert!(CloudEnvironment::parse("production").is_ok());
        assert!(CloudEnvironment::parse("prod").is_err());
        assert!(CloudEnvironment::parse("Production").is_err());

        let dir = temporary_dir("invalid");
        std::fs::write(
            dir.join(SERVICE_FILE),
            json!({"mode": "server", "environment": "production"}).to_string(),
        )
        .unwrap();
        assert!(load_config(&dir).is_err());
        std::fs::write(
            dir.join(SERVICE_FILE),
            json!({"mode": "cloud", "environment": "qa"}).to_string(),
        )
        .unwrap();
        assert!(load_config(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn catalog_matches_the_baked_client_catalog() {
        assert_eq!(
            CloudEnvironment::Local.catalog(),
            CatalogEntry {
                api_origin: "https://app.whalerein.test",
                issuer: "https://auth.whalerein.test/oidc",
                service: "official-local",
            }
        );
        assert_eq!(
            CloudEnvironment::Staging.catalog(),
            CatalogEntry {
                api_origin: "https://app.staging.whalerein.com",
                issuer: "https://auth.staging.whalerein.com/oidc",
                service: "official-staging",
            }
        );
        assert_eq!(
            CloudEnvironment::Production.catalog(),
            CatalogEntry {
                api_origin: "https://app.whalerein.com",
                issuer: "https://login.whalerein.com/oidc",
                service: "official-production",
            }
        );
        assert_eq!(CloudEnvironment::default(), CloudEnvironment::Production);
    }

    #[test]
    fn credentials_are_environment_scoped_and_private() {
        let dir = temporary_dir("credential");
        let local = credential("local", "official-local");
        save_credential(&dir, CloudEnvironment::Local, &local).unwrap();
        let loaded = read_credential_file(&dir, CloudEnvironment::Local)
            .unwrap()
            .expect("stored credential");
        assert_eq!(loaded.username, local.username);
        assert!(read_credential_file(&dir, CloudEnvironment::Production)
            .unwrap()
            .is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(credential_path(&dir, CloudEnvironment::Local))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // A credential for another environment is refused instead of reused.
        save_credential(
            &dir,
            CloudEnvironment::Local,
            &credential("staging", "official-staging"),
        )
        .unwrap();
        assert!(read_credential_file(&dir, CloudEnvironment::Local).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enrollment_status_transitions_are_explicit() {
        let mut state = EnrollmentState::default();
        assert_eq!(state.view().state, "idle");

        state.begin(enrollment_intent("https://app.whalerein.com/approvals/1"));
        let waiting = state.view();
        assert_eq!(waiting.state, "waiting");
        assert_eq!(
            waiting.approval_url.as_deref(),
            Some("https://app.whalerein.com/approvals/1")
        );

        state.approve();
        assert_eq!(state.view().state, "approved");
        assert!(state.view().error.is_none());

        let mut failed = EnrollmentState::default();
        failed.begin(enrollment_intent("https://app.whalerein.com/approvals/2"));
        failed.fail("approval was denied".to_string());
        let failed = failed.view();
        assert_eq!(failed.state, "error");
        assert_eq!(failed.error.as_deref(), Some("approval was denied"));
    }

    #[test]
    fn external_urls_are_restricted() {
        assert_eq!(
            validate_external_url("https://app.whalerein.com/approvals/1").unwrap(),
            "https://app.whalerein.com/approvals/1"
        );
        assert!(validate_external_url("http://127.0.0.1:18090/approve").is_ok());
        assert!(validate_external_url("http://127.0.0.1/").is_ok());
        assert!(validate_external_url("http://example.com").is_err());
        assert!(validate_external_url("http://127.0.0.1.evil.com").is_err());
        assert!(validate_external_url("file:///etc/passwd").is_err());
        assert!(validate_external_url("https://").is_err());
        assert!(validate_external_url("https://example.com/a b").is_err());
    }

    #[tokio::test]
    async fn enrollment_polls_enrolls_and_persists() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = temporary_dir("enrollment");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let server_origin = origin.clone();
        let identity = HostIdentity::generate();
        let signing = standard_base64(&identity.authorization_public_key());
        let noise = standard_base64(identity.pq_public_key());
        let host_id = "installation-test";
        let authorization = json!({
            "authVersion": "whalerein/v1/ext-auth-v1",
            "purpose": "host_enrollment",
            "hostId": host_id,
            "audience": origin,
            "operationId": "op-1",
            "enrollmentRevision": "1",
            "expiresAtUnixMs": whalerein_hub::util::now_unix_ms() + 60_000,
            "hostPublicKeys": [signing, noise],
        });
        let approved = json!({
            "id": "req-1",
            "hostId": host_id,
            "state": "approved",
            "authorization": authorization,
            "route": {
                "region": "local",
                "accessOrigin": origin,
                "expiresAt": whalerein_hub::util::now_unix_ms() + 60_000,
            },
        });
        let server = tokio::spawn(async move {
            let mut polls = 0;
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buffer = vec![0u8; 65536];
                let read = stream.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let (status, body) = if request.starts_with("POST /api/enrollment-requests ") {
                    (
                        "201 Created",
                        json!({
                            "id": "req-1",
                            "pollToken": "poll-token",
                            "service": "official-local",
                            "environment": "local",
                            "approveUrl": format!("{server_origin}/approvals/req-1"),
                            "expiresAt": whalerein_hub::util::now_unix_ms() + 120_000,
                            "pollAfterMs": 100,
                            "state": "awaiting_approval",
                        })
                        .to_string(),
                    )
                } else if request.starts_with("GET /api/enrollment-requests/req-1 ") {
                    polls += 1;
                    if polls == 1 {
                        (
                            "200 OK",
                            json!({"id": "req-1", "state": "pending"}).to_string(),
                        )
                    } else {
                        ("200 OK", approved.clone().to_string())
                    }
                } else if request.starts_with("POST /v1/enrollments/hosts ") {
                    (
                        "200 OK",
                        json!({
                            "status": {
                                "hostId": host_id,
                                "enrollmentRevision": "1",
                            },
                            "credential": {
                                "mqttUrl": "mqtts://broker.example:8883",
                                "username": "host-1",
                                "password": "secret",
                                "nodeId": "node-1",
                                "incarnation": "inc-1",
                                "authorityPublicKey": "authority",
                            },
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });

        let client = CloudEnrollment::new(
            CloudEnrollmentConfig {
                api_origin: origin.clone(),
                issuer: origin.clone(),
                host_id: host_id.to_string(),
                display_name: "WhaleRein Hub".to_string(),
                locale: "en".to_string(),
                service: "official-local".to_string(),
                environment: "local".to_string(),
                allow_loopback: true,
                ca_pem: None,
            },
            identity,
        )
        .unwrap();
        let intent = client.create_intent().await.unwrap();
        assert_eq!(intent.approve_url, format!("{origin}/approvals/req-1"));

        let mut progress = EnrollmentState::default();
        progress.begin(intent.clone());
        assert_eq!(progress.view().state, "waiting");

        let credential = poll_and_persist(&client, &intent, &dir, CloudEnvironment::Local)
            .await
            .unwrap();
        assert_eq!(credential.username, "host-1");
        progress.approve();
        assert_eq!(progress.view().state, "approved");

        let stored = read_credential_file(&dir, CloudEnvironment::Local)
            .unwrap()
            .expect("credential file");
        assert_eq!(stored.username, "host-1");
        assert_eq!(stored.environment, "local");
        assert_eq!(
            load_config(&dir).unwrap(),
            Some(ServiceConfig {
                mode: Mode::Cloud,
                environment: CloudEnvironment::Local,
            })
        );

        server.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
