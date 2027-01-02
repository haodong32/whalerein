//! Non-secret service settings, the exclusive service profile, and the private
//! self-hosted server binding.
//!
//! The persisted `service.json` holds exactly one profile: Cloud (a signed-in
//! account plus a Cloud relay credential) or Standalone (one self-hosted Access
//! origin, its WebSocket endpoint, the Host identity Access issued and the
//! one-time relay credential). The Standalone relay credential is a bearer
//! secret, so the file stays owner-only (`0600`) and every `Debug` render
//! redacts it. An enrollment code is never persisted: it is redeemed once and
//! discarded.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use whalerein_endpoint::{TransportSecurityPolicy, MAX_ENDPOINT_URL_BYTES};
use whalerein_hub::cloud::{CloudEnrollment, CloudEnrollmentConfig, RelayCredential};
use whalerein_hub::http_url::{validate_http_endpoint, HttpUrlError, LoopbackHttp};
use whalerein_hub::transport::crypto::HostIdentity;

pub use crate::auth::SignInView;

/// Environment variable naming the PEM root used by the local Cloud service.
pub const CA_ENV: &str = "WHALEREIN_CLOUD_CA";
/// Persisted selection file inside the app data directory.
pub const SERVICE_FILE: &str = "service.json";
/// Legacy fixed name of the owner-only PEM file holding the self-hosted Access
/// CA bundle. New bundles are written to unique generation files
/// (`standalone-ca-<id>.pem`) so staging a rebind can never overwrite the bundle
/// of the still-active profile; this fixed name is still recognised as durable
/// Hub state and is removed once a rebind commits and no longer references it.
pub const STANDALONE_CA_FILE: &str = "standalone-ca.pem";
/// Prefix of a generation CA bundle file.
const STANDALONE_CA_GENERATION_PREFIX: &str = "standalone-ca-";
/// Suffix of a generation CA bundle file.
const STANDALONE_CA_GENERATION_SUFFIX: &str = ".pem";
/// Upper bound on the self-hosted CA bundle, matching the Core validation.
pub const STANDALONE_CA_LIMIT: usize = 256 * 1024;
/// Upper bound on the Hub display name in UTF-8 bytes, matching the wire budget.
pub const DISPLAY_NAME_LIMIT: usize = ENROLL_DISPLAY_NAME_LIMIT;
/// Wire byte budget for an enrollment `displayName` and the `HostReady`
/// directory summary: Access caps enrollment at 64 bytes, HostReady truncates
/// its directory name to 64 bytes, and Cloud enrollment accepts at most 64
/// runes. Every Host name sent to a peer is clamped to this budget so an
/// accepted name never fails enrollment or disagrees with the directory.
pub const ENROLL_DISPLAY_NAME_LIMIT: usize = 64;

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

pub use whalerein_cloud_account::CloudEnvironment;

/// The Cloud half of an exclusive service profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudProfileConfig {
    #[serde(default)]
    pub environment: CloudEnvironment,
}

/// The self-hosted half of an exclusive service profile.
///
/// `relay_credential` is issued once by Access enrollment and presented as the
/// WebSocket bearer password. It is only ever written to the owner-only
/// `service.json`; it is redacted from every log, projection and diagnostic.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StandaloneServerConfig {
    /// Absolute `http(s)` origin of the self-hosted Access node.
    pub access_origin: String,
    /// WebSocket endpoint advertised by Access (`ws(s)://…/v1/ws`).
    pub ws_url: String,
    /// Host id Access registered for this Hub.
    pub host_id: String,
    /// Owner-visible name of this Hub.
    pub display_name: String,
    /// Opaque authority id Access derives from the deployment origin.
    pub authority_id: String,
    /// One-time Host WebSocket credential. Redacted everywhere.
    pub relay_credential: String,
    /// Owner-only CA bundle path for a self-signed deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem_path: Option<PathBuf>,
}

impl std::fmt::Debug for StandaloneServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneServerConfig")
            .field("access_origin", &self.access_origin)
            .field("ws_url", &self.ws_url)
            .field("host_id", &self.host_id)
            .field("display_name", &self.display_name)
            .field("authority_id", &self.authority_id)
            .field("relay_credential", &"<redacted>")
            .field("ca_pem_path", &self.ca_pem_path)
            .finish()
    }
}

impl StandaloneServerConfig {
    /// Whether a CA bundle is configured *and* still readable on disk.
    pub fn ca_configured(&self) -> bool {
        self.ca_pem_path.as_ref().is_some_and(|path| path.is_file())
    }
}

/// The exclusive service profile: exactly one of Cloud or Standalone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceProfile {
    Cloud(CloudProfileConfig),
    Standalone(StandaloneServerConfig),
}

/// Persisted, non-secret service selection.
///
/// `mode` stays the serialized selector consumed by the tray and windows. The
/// old mixed `standalone_relay` field is only read (under its legacy key) so a
/// pre-redesign installation surfaces a re-enrollment hint instead of a dead
/// relay form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub mode: Mode,
    #[serde(default)]
    pub environment: CloudEnvironment,
    /// Hold an idle-system-sleep assertion while this Hub shares an Agent.
    /// Explicit opt-in: an older `service.json` without the key stays off.
    #[serde(default)]
    pub prevent_sleep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standalone: Option<StandaloneServerConfig>,
    /// Deprecated `host:port` relay from a pre-redesign `service.json`.
    #[serde(
        default,
        alias = "standalone_relay",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_standalone_relay: Option<String>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Cloud,
            environment: CloudEnvironment::Production,
            prevent_sleep: false,
            standalone: None,
            legacy_standalone_relay: None,
        }
    }
}

impl ServiceConfig {
    /// The bound service profile.
    ///
    /// The selected mode is authoritative: switching to Cloud keeps a Standalone
    /// enrollment dormant (it is a one-time server-issued secret that an admin
    /// must mint again), and switching back reuses it. `None` means Standalone is
    /// selected but this Hub is not enrolled with any server yet.
    pub fn profile(&self) -> Option<ServiceProfile> {
        match self.mode {
            Mode::Cloud => Some(ServiceProfile::Cloud(CloudProfileConfig {
                environment: self.environment,
            })),
            Mode::Standalone => self.standalone.clone().map(ServiceProfile::Standalone),
        }
    }

    /// The persisted self-hosted server, when this Hub is enrolled.
    pub fn standalone(&self) -> Option<&StandaloneServerConfig> {
        self.standalone.as_ref()
    }

    /// A pre-redesign relay address with no new profile: the UI asks the owner
    /// to re-enroll instead of exposing an editable relay field.
    pub fn legacy_standalone_relay(&self) -> Option<&str> {
        (self.mode == Mode::Standalone)
            .then_some(self.legacy_standalone_relay.as_deref())
            .flatten()
            .filter(|_| self.standalone.is_none())
            .filter(|relay| !relay.trim().is_empty())
    }
}

pub fn allow_environment_selection() -> bool {
    crate::build_info::channel().allows_environment_selection_by_default()
        || std::env::var("WHALEREIN_HUB_DEBUG_ENV").as_deref() == Ok("1")
}

pub fn load_config(data_dir: &Path) -> Result<Option<ServiceConfig>, String> {
    let mut config: ServiceConfig = match std::fs::read(data_dir.join(SERVICE_FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("service settings are invalid: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A missing settings file is a fresh installation only when the
            // state directory holds no other Hub state. A Host identity seed, a
            // relay credential or a CA bundle proves this Hub existed, so the
            // selection was lost (for example a rename that did not survive a
            // crash). Falling back to the default Cloud selection here would
            // silently enroll the wrong profile instead of reporting the loss.
            if directory_has_existing_state(data_dir) {
                return Err(
                    "service settings are missing although this Hub has existing state".to_string(),
                );
            }
            return Ok(None);
        }
        Err(error) => return Err(format!("service settings could not be read: {error}")),
    };
    if !allow_environment_selection() {
        config.environment = CloudEnvironment::Production;
    }
    if let Some(server) = config.standalone.as_mut() {
        // Profiles persisted by older builds may carry a display name longer
        // than the 64-byte wire budget, or a boundary space left by an earlier
        // clamp. Canonicalize on load so local windows, the Host directory and
        // the next save all report the same trimmed fixed point.
        server.display_name = canonical_standalone_display_name(&server.display_name);
    }
    Ok(Some(config))
}

/// Whether `name` is a generation CA bundle written by [`save_standalone_ca`].
fn is_standalone_ca_generation(name: &str) -> bool {
    name.starts_with(STANDALONE_CA_GENERATION_PREFIX)
        && name.ends_with(STANDALONE_CA_GENERATION_SUFFIX)
}

/// Whether the state directory already holds durable Hub state besides the
/// optional `service.json` selection.
fn directory_has_existing_state(data_dir: &Path) -> bool {
    const HOST_IDENTITY: &str = "host-identity-seed-v1";
    let Ok(entries) = std::fs::read_dir(data_dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name == HOST_IDENTITY
            || name == STANDALONE_CA_FILE
            || is_standalone_ca_generation(&name)
            || name.starts_with("relay-credential-")
    })
}

pub fn save_config(data_dir: &Path, config: &ServiceConfig) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|error| format!("service settings could not be encoded: {error}"))?;
    write_private_atomic(&data_dir.join(SERVICE_FILE), &bytes)
}

fn credential_path(data_dir: &Path, environment: CloudEnvironment) -> PathBuf {
    data_dir.join(format!("relay-credential-{}.json", environment.as_str()))
}

pub fn save_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
    credential: &RelayCredential,
) -> Result<(), String> {
    save_credential_for_env_name(data_dir, environment.as_str(), credential)
}

pub fn save_credential_for_env_name(
    data_dir: &Path,
    env_name: &str,
    credential: &RelayCredential,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(credential)
        .map_err(|_| "Cloud relay credential could not be encoded.".to_string())?;
    write_private_atomic(
        &data_dir.join(format!("relay-credential-{env_name}.json")),
        &bytes,
    )
}

pub fn read_credential(
    data_dir: &Path,
    environment: CloudEnvironment,
    workspace: &str,
) -> Option<RelayCredential> {
    let bytes = std::fs::read(credential_path(data_dir, environment)).ok()?;
    let credential: RelayCredential = serde_json::from_slice(&bytes).ok()?;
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

/// Trim and validate one raw OS machine name and clamp it to the enrollment
/// wire budget.
///
/// The machine name is sent as the Cloud enrollment `displayName` (Cloud
/// rejects more than 64 runes) and as the `HostReady` directory name (the
/// relay summary truncates it to 64 bytes), so the raw hostname is clamped to
/// that same 64-byte budget at its source. Every consumer then reports the
/// same usable value that the remote peer accepts. Owner-typed Standalone
/// names are validated directly against [`DISPLAY_NAME_LIMIT`] (64 UTF-8 bytes)
/// by [`normalize_display_name`].
fn normalize_host_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        return None;
    }
    Some(enroll_display_name(name))
}

pub fn host_name() -> String {
    hostname::get()
        .ok()
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(normalize_host_name)
        .unwrap_or_else(|| "WhaleRein Hub".to_string())
}

/// The OS family Access records for a Host (`osFamily` field).
pub fn os_family() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// Validate and normalize one self-hosted Access origin.
///
/// Standalone accepts plain HTTP on any host, but the value must be one
/// absolute `http(s)` origin with no credentials, path, query or fragment: the
/// enrollment response is matched against exactly this string. The trimmed raw
/// value is bounded to [`MAX_ENDPOINT_URL_BYTES`] UTF-8 bytes; the desktop UI's
/// `safeOrigin` projection enforces the same byte bound.
pub fn validate_access_origin(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("The server address is empty.".to_string());
    }
    // The bound is UTF-8 bytes of the trimmed raw value, so it agrees with the
    // desktop UI's `safeOrigin` byte bound rather than JavaScript's UTF-16
    // code-unit count. No valid origin approaches it (a DNS host is at most
    // 253 bytes); it only refuses a pasted value that is unusably large.
    if value.len() > MAX_ENDPOINT_URL_BYTES {
        return Err("The server address is too long.".to_string());
    }
    let url = whalerein_endpoint::parse_http_endpoint_with_policy(
        value,
        TransportSecurityPolicy::StandaloneFlexible,
    )
    .map_err(access_origin_error)?;
    if url.path() != "/" {
        return Err("The server address must not include a path.".to_string());
    }
    whalerein_endpoint::require_no_query_or_fragment(&url).map_err(access_origin_error)?;
    Ok(url.origin().ascii_serialization())
}

fn access_origin_error(error: whalerein_endpoint::EndpointError) -> String {
    use whalerein_endpoint::EndpointError;
    match error {
        EndpointError::MissingHost | EndpointError::MissingAuthority => {
            "The server address has no host.".to_string()
        }
        EndpointError::Credentials => {
            "The server address must not include a user name or password.".to_string()
        }
        EndpointError::ZeroPort | EndpointError::InvalidPort => {
            "The server address has an invalid port.".to_string()
        }
        EndpointError::UnsupportedScheme | EndpointError::Insecure => {
            "The server address must start with http:// or https://.".to_string()
        }
        EndpointError::NotAnOrigin => {
            "The server address must not include a query or fragment.".to_string()
        }
        _ => "The server address is not a valid URL.".to_string(),
    }
}

/// Normalize one owner-typed display name.
pub fn normalize_display_name(value: &str) -> Result<String, String> {
    let name = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("Enter a display name.".to_string());
    }
    if name.len() > DISPLAY_NAME_LIMIT {
        return Err(format!(
            "The display name must be at most {DISPLAY_NAME_LIMIT} bytes."
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("The display name contains unsupported characters.".to_string());
    }
    Ok(name)
}

/// Clamp a Host name to the enrollment/directory wire budget (64 bytes).
///
/// `HostReady` trims the directory name before Access stores it, so trailing
/// whitespace left when the clamp lands on a space is trimmed here as well.
/// The result is therefore idempotent: clamping an already-clamped value
/// returns it unchanged, and the enrollment request, persisted profile, local
/// projection and peer directory are byte-identical.
pub fn enroll_display_name(name: &str) -> String {
    let mut clamped = String::new();
    for character in name.chars() {
        if clamped.len() + character.len_utf8() > ENROLL_DISPLAY_NAME_LIMIT {
            break;
        }
        clamped.push(character);
    }
    let trimmed = clamped.trim_end().len();
    clamped.truncate(trimmed);
    clamped
}

/// Canonical display name of a Standalone Host: trimmed, whitespace-collapsed,
/// free of control characters, and validated against the 64-byte UTF-8 wire
/// budget ([`DISPLAY_NAME_LIMIT`]).
///
/// Owner input exceeding 64 UTF-8 bytes is rejected rather than silently
/// truncated, so the Settings UI, persisted profile, enrollment request and
/// `HostReady` directory always agree. Legacy over-budget profiles on disk are
/// handled on load by [`canonical_standalone_display_name`].
pub fn normalize_standalone_display_name(value: &str) -> Result<String, String> {
    normalize_display_name(value)
}

/// Best-effort canonical form for projections and load-time migration.
///
/// Valid owner input is normalized and clamped exactly like an enrollment or
/// rename. An already-persisted invalid value is at least clamped and
/// boundary-trimmed so no projection can exceed the wire budget; this never
/// fails.
pub fn canonical_standalone_display_name(value: &str) -> String {
    normalize_standalone_display_name(value).unwrap_or_else(|_| enroll_display_name(value))
}

/// Validate one CA PEM bundle before it is written to disk.
pub fn validate_ca_pem(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err("The CA certificate is empty.".to_string());
    }
    if value.len() > STANDALONE_CA_LIMIT {
        return Err("The CA certificate is larger than 256 KiB.".to_string());
    }
    if !value.contains("-----BEGIN CERTIFICATE-----")
        || !value.contains("-----END CERTIFICATE-----")
    {
        return Err("The CA certificate is not a PEM certificate bundle.".to_string());
    }
    if whalerein_hub::transport::ws::parsable_ca_certificates(value.as_bytes()) == 0 {
        return Err("The CA certificate could not be parsed.".to_string());
    }
    Ok(())
}

/// Persist the validated CA bundle into the owner-only state directory.
///
/// Every save writes a fresh generation file (`standalone-ca-<id>.pem`) instead
/// of overwriting the legacy fixed [`STANDALONE_CA_FILE`]. The file is fully
/// written and synced before `service.json` starts naming it, so a rebind whose
/// profile commit fails can clean up its staged bundle without ever touching
/// the trust anchor of the profile that remains active.
pub fn save_standalone_ca(data_dir: &Path, value: &str) -> Result<PathBuf, String> {
    validate_ca_pem(value)?;
    use rand::RngCore;
    let mut nonce = [0u8; 8];
    rand::rng().fill_bytes(&mut nonce);
    let path = data_dir.join(format!(
        "{STANDALONE_CA_GENERATION_PREFIX}{}{STANDALONE_CA_GENERATION_SUFFIX}",
        hex::encode(nonce)
    ));
    if let Err(error) = write_private_atomic(&path, value.as_bytes()) {
        // A post-rename parent-directory flush failure leaves the new
        // generation file in place even though the save reports an error.
        // `path` is a fresh random name no profile references yet, so remove
        // it instead of orphaning an unreferenced trust bundle.
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Read the persisted CA bundle of one self-hosted profile.
pub fn read_standalone_ca(server: &StandaloneServerConfig) -> Result<Option<Vec<u8>>, String> {
    let Some(path) = &server.ca_pem_path else {
        return Ok(None);
    };
    let metadata = std::fs::metadata(path)
        .map_err(|_| "Could not read the configured self-hosted CA.".to_string())?;
    if metadata.len() > STANDALONE_CA_LIMIT as u64 {
        return Err("The CA certificate is larger than 256 KiB.".to_string());
    }
    std::fs::read(path)
        .map(Some)
        .map_err(|_| "Could not read the configured self-hosted CA.".to_string())
}

pub fn remove_standalone_ca(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSettings {
    pub mode: String,
    pub build_channel: String,
    pub cloud_environment: String,
    pub allow_environment_selection: bool,
    pub account_email: Option<String>,
    /// Whether the owner opted into keeping the host awake while sharing.
    pub prevent_sleep: bool,
    /// Deprecated relay address, kept only for downgrade compatibility.
    pub standalone_relay: Option<String>,
    /// `service.json` still holds an old relay and no self-hosted profile.
    pub legacy_standalone_relay: bool,
    /// The self-hosted server this Hub is enrolled with.
    pub standalone: Option<StandaloneServerInfo>,
    pub host_name: Option<String>,
    pub host_id: Option<String>,
    pub fingerprint: Option<String>,
    pub enrolled: bool,
    pub error: Option<String>,
}

/// Projection of the persisted [`StandaloneServerConfig`]. It never carries the
/// relay credential or an enrollment code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StandaloneServerInfo {
    pub access_origin: String,
    pub display_name: String,
    pub host_id: String,
    pub authority_id: Option<String>,
    pub ca_configured: bool,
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
    /// Durable configuration or startup damage (for example a corrupt or
    /// missing `service.json`, an unusable state directory, or a relay profile
    /// that cannot be composed at startup). It stays reported until the
    /// configuration is validly saved or otherwise repaired; a successful
    /// Cloud sync must never clear it.
    pub config_error: Option<String>,
    /// Transient operational failure from the latest Cloud sync or relay
    /// operation (network outage, Keychain save refusal, enrollment failure,
    /// reconnect error). Any successful authenticated refresh, save or
    /// reconfigure is recovery and clears it.
    pub error: Option<String>,
}

impl ServiceRuntime {
    pub fn settings(&self) -> ServiceSettings {
        let standalone = (self.configured.mode == Mode::Standalone)
            .then(|| self.configured.standalone())
            .flatten();
        ServiceSettings {
            mode: self.configured.mode.as_str().to_string(),
            build_channel: crate::build_info::channel().as_str().to_string(),
            cloud_environment: self.configured.environment.as_str().to_string(),
            allow_environment_selection: allow_environment_selection(),
            account_email: self.account.as_ref().map(|value| value.email().to_string()),
            prevent_sleep: self.configured.prevent_sleep,
            standalone_relay: self
                .configured
                .legacy_standalone_relay()
                .map(str::to_string),
            legacy_standalone_relay: self.configured.legacy_standalone_relay().is_some(),
            standalone: standalone.map(|server| StandaloneServerInfo {
                access_origin: server.access_origin.clone(),
                display_name: canonical_standalone_display_name(&server.display_name),
                host_id: server.host_id.clone(),
                authority_id: (!server.authority_id.is_empty())
                    .then(|| server.authority_id.clone()),
                ca_configured: server.ca_configured(),
            }),
            host_name: standalone
                .map(|server| canonical_standalone_display_name(&server.display_name))
                .or_else(|| self.host_name.clone()),
            host_id: standalone.map(|server| server.host_id.clone()).or_else(|| {
                (!self.installation_id.is_empty()).then(|| self.installation_id.clone())
            }),
            fingerprint: self.fingerprint.clone(),
            enrolled: self.enrolled,
            error: self.config_error.clone().or_else(|| self.error.clone()),
        }
    }
}

/// Validate a URL before handing it to the operating system opener.
///
/// Only HTTPS is accepted, plus plain HTTP to `127.0.0.1` for a local Cloud
/// deployment. The caller passes the result as one process argument, never
/// through a shell. The trimmed value is bounded to [`MAX_ENDPOINT_URL_BYTES`]
/// UTF-8 bytes, matching the desktop UI's `safeHttpUrl` projection.
pub fn validate_external_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_ENDPOINT_URL_BYTES {
        return Err("the URL is empty or too long".to_string());
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("the URL contains whitespace or control characters".to_string());
    }
    let lower = value.to_ascii_lowercase();
    match validate_http_endpoint(value, LoopbackHttp::AddressOnly) {
        Ok(_) => Ok(value.to_string()),
        Err(HttpUrlError::MissingHost) => Err("the URL has no host".to_string()),
        Err(HttpUrlError::Invalid) => Err("the URL is invalid".to_string()),
        Err(HttpUrlError::Insecure) => Err(if lower.starts_with("http://") {
            "plain HTTP is only allowed for 127.0.0.1".to_string()
        } else {
            "only HTTPS URLs can be opened".to_string()
        }),
        Err(HttpUrlError::Credentials) => Err("the URL contains credentials".to_string()),
        Err(HttpUrlError::ZeroPort) => Err("the URL port is invalid".to_string()),
    }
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
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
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
        .map_err(|error| format!("Hub state file could not be replaced: {error}"))?;
    sync_parent_directory(path)
}

#[cfg(not(unix))]
fn write_and_rename(temporary: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|error| format!("Hub state file could not be created: {error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("Hub state file could not be written: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("Hub state file could not be stored: {error}"))?;
    drop(file);
    std::fs::rename(temporary, path)
        .map_err(|error| format!("Hub state file could not be replaced: {error}"))?;
    sync_parent_directory(path)
}

/// Flush the directory entry created by the atomic rename.
///
/// `rename` replaces a name in the parent directory; without a directory flush
/// the entry is not guaranteed durable, so a crash could leave the previous
/// version (or no file), and the next launch would silently fall back to a
/// default selection. A failure here is a typed save error: a save must never
/// look successful while it might not survive a crash.
fn sync_parent_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Hub state path has no parent".to_string())?;
    #[cfg(test)]
    if directory_sync_failure_is_forced(parent) {
        return Err(
            "Hub state directory could not be stored: injected directory sync failure".to_string(),
        );
    }
    sync_directory_handle(parent)
        .map_err(|error| format!("Hub state directory could not be stored: {error}"))
}

#[cfg(unix)]
fn sync_directory_handle(directory: &Path) -> std::io::Result<()> {
    // A read-only directory handle; `sync_all` flushes the directory entry
    // metadata that the rename created.
    std::fs::File::open(directory)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory_handle(_directory: &Path) -> std::io::Result<()> {
    // Windows FlushFileBuffers on a directory handle fails with
    // ERROR_ACCESS_DENIED for non-privileged callers; file contents are
    // already flushed via `file.sync_all()` before the atomic rename.
    Ok(())
}

/// Test seam: one entry per directory whose post-rename directory flush is
/// currently forced to fail. Tracking a set (rather than a single slot) keeps
/// parallel seam users independent: creating a second guard cannot overwrite
/// another test's forced directory, and each guard's `Drop` removes only its
/// own entry whether it leaves scope normally, early, or through a panic.
#[cfg(test)]
static FORCED_DIRECTORY_SYNC_FAILURE: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn directory_sync_failure_is_forced(directory: &Path) -> bool {
    FORCED_DIRECTORY_SYNC_FAILURE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|forced| forced.as_path() == directory)
}

/// Test seam: force the post-rename directory flush to fail for one directory
/// only, so parallel tests saving to other directories are unaffected.
#[cfg(test)]
struct ForcedDirectorySyncFailure(std::path::PathBuf);

#[cfg(test)]
impl ForcedDirectorySyncFailure {
    fn new(directory: &Path) -> Self {
        FORCED_DIRECTORY_SYNC_FAILURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(directory.to_path_buf());
        Self(directory.to_path_buf())
    }
}

#[cfg(test)]
impl Drop for ForcedDirectorySyncFailure {
    fn drop(&mut self) {
        let mut forced = FORCED_DIRECTORY_SYNC_FAILURE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Remove one matching entry so nested guards for the same directory
        // behave like a reference count; `Drop` also runs during panic unwind.
        if let Some(position) = forced.iter().position(|entry| entry == &self.0) {
            forced.swap_remove(position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Public self-signed test certificate; no private key is stored here.
    const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIC+DCCAeCgAwIBAgIUVMN6tW7JM72dYWXmTs1g7G3omGMwDQYJKoZIhvcNAQEL
BQAwHDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMjIzMDI0NzUx
WhcNMzYxMjIwMDI0NzUxWjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTCC
ASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBANfTmwh+SlSVYWG1Vd9OGW3G
6CCK4IsfJfZltM5Nu146oClL/+r/IA4ozedH4IYi6+1PYdftM8byfDhvOEtr5G6I
CQ6OFPb8Wpaan+D9dvz/qW2hXOH8a6CLu2TUISVVI6WqXUYkho67BqP3wc7nwjJS
OBq5WrS4BO5T7WRx3KWLSWpiUuGm1i8TemTvsPF4wa1ehWer8gK0tsbVHyT8jTSi
YYMdnteo96yB2mQbr10ctHI4UK44u2VRgwsWYRvqUIH/+MRAl/kM2FJT3Jmkr8Bn
bGxpwQiXM69Gwa4xK4Gs/GK3pGpiMgVEe0Vt1MkmXHj2oQMQ3dM4RSv9Wn+JuCEC
AwEAAaMyMDAwHQYDVR0OBBYEFP383oxuPuSwbammJ1qaKSxs0nZ4MA8GA1UdEwEB
/wQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBABcDc2WaoOuXPPMK0uILJ/vxa75q
O/gz4zZk9NgFLjt1FA2nRq0YZH8jIalNk6l2bcMzmQyhk68vZigv1Vh6GG2Tq6xQ
01cLFMykUM+MoI5POvjWIdH2rF522GxDOivkg/a+0Igxkb8pTUtSaAD1M+Txnxop
4KEaSzb4MVxcV38zaTIDDH0WilRve/YIvvbaUUaOyjIyoStyIUCV4e3e47Asym10
+rObgaSFEap7nQp8X6JCq0p+IztDEM1KrjUAbOQyw4mSjSGodi/PQVYU6xeBPjpl
OVHgG+hy6do2uQOy09l48IkmNlv6q9DNXDCkwYx9pPJmuAI3P9Mh7I5c0z4=
-----END CERTIFICATE-----
";

    fn credential(environment: CloudEnvironment, workspace: &str) -> RelayCredential {
        RelayCredential {
            ws_url: "wss://relay.example.test:443".to_string(),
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

    fn server() -> StandaloneServerConfig {
        StandaloneServerConfig {
            access_origin: "http://192.168.1.20:8080".to_string(),
            ws_url: "ws://192.168.1.20:8080/v1/ws".to_string(),
            host_id: "host-1".to_string(),
            display_name: "Studio".to_string(),
            authority_id: "authority-1".to_string(),
            relay_credential: "relay-secret".to_string(),
            ca_pem_path: None,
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
        assert_eq!(local.api_origin, "https://app.local.whalerein.com");
        assert_eq!(local.issuer, "https://auth.local.whalerein.com/oidc");
        assert_eq!(local.service, "official-local");
        let staging = CloudEnvironment::Staging.catalog();
        assert_eq!(staging.api_origin, "https://app.staging.whalerein.com");
        assert_eq!(staging.service, "official-staging");
        let production = CloudEnvironment::Production.catalog();
        assert_eq!(production.issuer, "https://login.whalerein.com/oidc");
        assert_eq!(production.service, "official-production");
    }

    #[test]
    fn the_service_profile_is_exclusive_and_unenrolled_standalone_has_none() {
        let cloud = ServiceConfig::default();
        assert_eq!(
            cloud.profile(),
            Some(ServiceProfile::Cloud(CloudProfileConfig {
                environment: CloudEnvironment::Production
            }))
        );
        let unenrolled = ServiceConfig {
            mode: Mode::Standalone,
            ..ServiceConfig::default()
        };
        assert_eq!(unenrolled.profile(), None);

        let standalone = ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(server()),
            ..ServiceConfig::default()
        };
        assert_eq!(
            standalone.profile(),
            Some(ServiceProfile::Standalone(server()))
        );
        // The selected mode is authoritative; a Standalone enrollment stays
        // dormant while Cloud is selected and is reused on the way back.
        let dormant = ServiceConfig {
            mode: Mode::Cloud,
            standalone: Some(server()),
            ..ServiceConfig::default()
        };
        assert_eq!(
            dormant.profile(),
            Some(ServiceProfile::Cloud(CloudProfileConfig {
                environment: CloudEnvironment::Production
            }))
        );
        assert_eq!(dormant.standalone(), Some(&server()));
    }

    #[test]
    fn the_relay_credential_is_redacted_from_every_debug_render() {
        let config = ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(server()),
            ..ServiceConfig::default()
        };
        for rendered in [
            format!("{:?}", config),
            format!("{:?}", config.standalone().unwrap()),
            format!(
                "{:?}",
                ServiceSettings {
                    mode: "standalone".to_string(),
                    build_channel: "prod".to_string(),
                    cloud_environment: "production".to_string(),
                    allow_environment_selection: false,
                    account_email: None,
                    prevent_sleep: false,
                    standalone_relay: None,
                    legacy_standalone_relay: false,
                    standalone: None,
                    host_name: None,
                    host_id: None,
                    fingerprint: None,
                    enrolled: false,
                    error: None,
                }
            ),
        ] {
            assert!(!rendered.contains("relay-secret"), "{rendered}");
        }
    }

    #[test]
    fn legacy_service_json_loads_and_surfaces_a_re_enrollment_hint() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(SERVICE_FILE),
            br#"{"mode":"standalone","environment":"production","standalone_relay":"relay.example:8443"}"#,
        )
        .unwrap();
        let config = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(config.mode, Mode::Standalone);
        assert_eq!(
            config.legacy_standalone_relay(),
            Some("relay.example:8443"),
            "the old relay is only a hint, never a profile"
        );
        assert_eq!(config.profile(), None);
        let runtime = ServiceRuntime {
            configured: config,
            installation_id: "installation-1".to_string(),
            ..ServiceRuntime::default()
        };
        let settings = runtime.settings();
        assert!(settings.legacy_standalone_relay);
        assert_eq!(
            settings.standalone_relay.as_deref(),
            Some("relay.example:8443")
        );
        assert_eq!(settings.standalone, None);
        assert_eq!(settings.mode, "standalone");
        // The hint is only meaningful while Standalone is selected.
        let cloud = ServiceRuntime {
            configured: ServiceConfig {
                mode: Mode::Cloud,
                legacy_standalone_relay: Some("relay.example:8443".to_string()),
                ..ServiceConfig::default()
            },
            ..ServiceRuntime::default()
        };
        assert!(!cloud.settings().legacy_standalone_relay);
        assert_eq!(cloud.settings().standalone_relay, None);
        // A blank legacy relay is not a hint.
        let blank = ServiceConfig {
            mode: Mode::Standalone,
            legacy_standalone_relay: Some("   ".to_string()),
            ..ServiceConfig::default()
        };
        assert_eq!(blank.legacy_standalone_relay(), None);
    }

    #[test]
    fn a_standalone_profile_round_trips_through_private_json() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_config(dir.path()).unwrap(), None);
        let config = ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(StandaloneServerConfig {
                ca_pem_path: Some(dir.path().join(STANDALONE_CA_FILE)),
                ..server()
            }),
            ..ServiceConfig::default()
        };
        save_config(dir.path(), &config).unwrap();
        let loaded = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.mode, Mode::Standalone);
        // The old relay field is not revived by a profile save.
        assert_eq!(loaded.legacy_standalone_relay(), None);
    }

    #[test]
    fn prevent_sleep_is_off_by_default_and_round_trips_through_service_json() {
        assert!(!ServiceConfig::default().prevent_sleep);
        assert!(!ServiceRuntime::default().settings().prevent_sleep);

        let dir = tempfile::tempdir().unwrap();
        // A service.json written before the toggle existed must load disabled.
        std::fs::write(
            dir.path().join(SERVICE_FILE),
            br#"{"mode":"cloud","environment":"production"}"#,
        )
        .unwrap();
        let legacy = load_config(dir.path()).unwrap().unwrap();
        assert!(!legacy.prevent_sleep);

        let enabled = ServiceConfig {
            prevent_sleep: true,
            ..ServiceConfig::default()
        };
        save_config(dir.path(), &enabled).unwrap();
        let loaded = load_config(dir.path()).unwrap().unwrap();
        assert!(loaded.prevent_sleep);
        assert_eq!(loaded, enabled);

        let projected = ServiceRuntime {
            configured: loaded,
            installation_id: "installation-1".to_string(),
            ..ServiceRuntime::default()
        };
        assert!(projected.settings().prevent_sleep);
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
                prevent_sleep: true,
                standalone: Some(StandaloneServerConfig {
                    display_name: "Lab Mac".to_string(),
                    ..server()
                }),
                legacy_standalone_relay: None,
            },
            account: Some(crate::auth::test_account("owner@example.test")),
            enrolled: true,
            config_error: None,
            error: Some("reconnecting".to_string()),
        };
        let settings = runtime.settings();
        assert_eq!(settings.mode, "standalone");
        assert_eq!(settings.cloud_environment, "staging");
        assert_eq!(
            settings.account_email.as_deref(),
            Some("owner@example.test")
        );
        assert_eq!(settings.standalone_relay, None);
        assert!(!settings.legacy_standalone_relay);
        let standalone = settings.standalone.expect("projected server");
        assert_eq!(standalone.access_origin, "http://192.168.1.20:8080");
        assert_eq!(standalone.display_name, "Lab Mac");
        assert_eq!(standalone.host_id, "host-1");
        assert_eq!(standalone.authority_id.as_deref(), Some("authority-1"));
        assert!(!standalone.ca_configured);
        assert_eq!(settings.host_name.as_deref(), Some("Lab Mac"));
        assert_eq!(settings.host_id.as_deref(), Some("host-1"));
        assert_eq!(settings.fingerprint.as_deref(), Some("fingerprint-1"));
        assert!(settings.enrolled);
        assert!(settings.prevent_sleep);
        assert_eq!(settings.error.as_deref(), Some("reconnecting"));
        assert_eq!(
            settings.allow_environment_selection,
            allow_environment_selection()
        );

        let empty = ServiceRuntime::default().settings();
        assert_eq!(empty.mode, "cloud");
        assert_eq!(empty.host_id, None);
        assert_eq!(empty.account_email, None);
        assert_eq!(empty.standalone, None);
    }

    #[test]
    fn standalone_settings_use_the_persisted_server_identity() {
        let _guard = crate::test_support::env_lock();
        let runtime = ServiceRuntime {
            installation_id: "installation-1".to_string(),
            configured: ServiceConfig {
                mode: Mode::Standalone,
                standalone: Some(server()),
                ..ServiceConfig::default()
            },
            ..ServiceRuntime::default()
        };
        let settings = runtime.settings();
        assert_eq!(settings.host_id.as_deref(), Some("host-1"));
        assert_eq!(settings.mode, "standalone");
        // An un-enrolled Standalone selection still reports the installation id.
        let unenrolled = ServiceRuntime {
            installation_id: "installation-1".to_string(),
            configured: ServiceConfig {
                mode: Mode::Standalone,
                ..ServiceConfig::default()
            },
            ..ServiceRuntime::default()
        };
        assert_eq!(
            unenrolled.settings().host_id.as_deref(),
            Some("installation-1")
        );
        assert_eq!(unenrolled.settings().standalone, None);
    }

    #[test]
    fn access_origins_accept_lan_http_and_reject_non_origin_shapes() {
        assert_eq!(
            validate_access_origin(" http://192.168.1.20:8080 ").unwrap(),
            "http://192.168.1.20:8080"
        );
        assert_eq!(
            validate_access_origin("https://access.example.test").unwrap(),
            "https://access.example.test"
        );
        assert_eq!(
            validate_access_origin("https://access.example.test/").unwrap(),
            "https://access.example.test"
        );
        // Rust's `str::trim` removes Unicode White_Space (including U+0085)
        // at the edges; U+FEFF is not whitespace to Rust, so at the edge of a
        // host it is ignored by IDNA normalization rather than trimmed.
        assert_eq!(
            validate_access_origin("\u{0085}http://192.168.1.20:8080\u{0085}").unwrap(),
            "http://192.168.1.20:8080"
        );
        assert_eq!(
            validate_access_origin("https://access.example.test\u{0085}").unwrap(),
            "https://access.example.test"
        );
        assert_eq!(
            validate_access_origin("https://access.example.test/\u{0085}").unwrap(),
            "https://access.example.test"
        );
        assert_eq!(
            validate_access_origin("https://access.example.test\u{FEFF}").unwrap(),
            "https://access.example.test"
        );
        let long_ascii = format!("https://{}", "a".repeat(2041));
        let long_idn = format!("https://{}", vec!["自"; 600].join("."));
        for (value, expected) in [
            ("", "The server address is empty."),
            (
                "ftp://access.example.test",
                "The server address must start with http:// or https://.",
            ),
            (
                "https://access.example.test/path",
                "The server address must not include a path.",
            ),
            (
                "https://user:pass@access.example.test",
                "The server address must not include a user name or password.",
            ),
            (
                "https://access.example.test:0",
                "The server address has an invalid port.",
            ),
            ("not a url", "The server address is not a valid URL."),
            ("https:///path", "The server address has no host."),
            (
                "https://access.example.test?x=1",
                "The server address must not include a query or fragment.",
            ),
            (
                "https://access.example.test/#frag",
                "The server address must not include a query or fragment.",
            ),
            (
                "https://access.example.test?x=1#frag",
                "The server address must not include a query or fragment.",
            ),
            (
                "https://access.example.test?",
                "The server address must not include a query or fragment.",
            ),
            (
                "https://access.example.test#",
                "The server address must not include a query or fragment.",
            ),
            (
                "https://access.example.test/?#",
                "The server address must not include a query or fragment.",
            ),
            (
                "\u{FEFF}https://access.example.test",
                "The server address is not a valid URL.",
            ),
            (
                "https://access.example.test/\u{FEFF}",
                "The server address must not include a path.",
            ),
            (
                "https://access\u{0085}.example.test",
                "The server address has no host.",
            ),
            (
                "https://access\u{0080}.example.test",
                "The server address has no host.",
            ),
            (long_ascii.as_str(), "The server address is too long."),
            (long_idn.as_str(), "The server address is too long."),
        ] {
            assert_eq!(
                validate_access_origin(value).unwrap_err(),
                expected,
                "input {value:?}"
            );
        }
        // The canonical bound is 2048 UTF-8 bytes of the trimmed value, not
        // UTF-16 code units: a 2407-byte IDN host can be only 1207 JavaScript
        // code units while still exceeding the limit.
        let longest = format!("https://{}", "a".repeat(2040));
        assert_eq!(longest.len(), 2048);
        assert_eq!(validate_access_origin(&longest).unwrap(), longest);
        let idn = format!("https://{}", vec!["自"; 600].join("."));
        assert!(idn.len() > 2048 && idn.encode_utf16().count() < 2048);
    }

    /// The shared `access_origin` vectors drive the real validator, so the
    /// desktop Host and the UI projection cannot drift on the Standalone origin
    /// grammar or on its 2048 UTF-8-byte bound.
    #[test]
    fn access_origins_follow_the_shared_vector_table() {
        #[derive(Deserialize)]
        struct Vectors {
            access_origin: Section,
        }

        #[derive(Deserialize)]
        struct Section {
            accepted: Vec<String>,
            normalized: std::collections::BTreeMap<String, String>,
            rejected: Vec<String>,
        }

        let vectors: Vectors =
            serde_json::from_str(include_str!("../../../proto/v1/endpoint_url_vectors.json"))
                .unwrap();
        assert!(!vectors.access_origin.accepted.is_empty());
        for value in &vectors.access_origin.accepted {
            let expected = vectors
                .access_origin
                .normalized
                .get(value)
                .map(String::as_str)
                .unwrap_or(value);
            assert_eq!(
                validate_access_origin(value).unwrap(),
                expected,
                "shared access-origin vector did not normalize as expected: {value:?}"
            );
        }
        for value in vectors.access_origin.normalized.keys() {
            assert!(
                vectors.access_origin.accepted.contains(value),
                "normalized entry is not an accepted vector: {value:?}"
            );
        }
        for value in &vectors.access_origin.rejected {
            assert!(
                validate_access_origin(value).is_err(),
                "shared rejected access-origin vector was accepted: {value:?}"
            );
        }
    }

    #[test]
    fn display_names_normalize_and_clamp_to_the_access_byte_budget() {
        assert_eq!(normalize_display_name("  Lab   Mac ").unwrap(), "Lab Mac");
        assert_eq!(
            normalize_display_name("   ").unwrap_err(),
            "Enter a display name."
        );
        assert_eq!(
            normalize_display_name(&"a".repeat(DISPLAY_NAME_LIMIT + 1)).unwrap_err(),
            format!("The display name must be at most {DISPLAY_NAME_LIMIT} bytes.")
        );
        assert!(normalize_display_name("bad\u{0007}name").is_err());
        assert_eq!(enroll_display_name("Lab Mac"), "Lab Mac");
        // A multi-byte name is clamped on a character boundary, never split.
        let wide = "自".repeat(60);
        let clamped = enroll_display_name(&wide);
        assert!(clamped.len() <= ENROLL_DISPLAY_NAME_LIMIT);
        assert!(wide.starts_with(&clamped));
        // Owner input is validated directly against the 64-byte wire budget
        // without silent truncation.
        assert_eq!(
            normalize_standalone_display_name("  Lab   Mac ").unwrap(),
            "Lab Mac"
        );
        let long = "界".repeat(30);
        assert_eq!(long.len(), 90);
        assert_eq!(
            normalize_display_name(&long).unwrap_err(),
            format!("The display name must be at most {DISPLAY_NAME_LIMIT} bytes.")
        );
        assert_eq!(
            normalize_standalone_display_name(&long).unwrap_err(),
            format!("The display name must be at most {DISPLAY_NAME_LIMIT} bytes.")
        );
        let canonical = canonical_standalone_display_name(&long);
        assert_eq!(canonical, enroll_display_name(&long));
        assert_eq!(canonical.len(), 63);
        assert!(canonical.len() <= ENROLL_DISPLAY_NAME_LIMIT);
        assert_eq!(
            normalize_standalone_display_name("   ").unwrap_err(),
            "Enter a display name."
        );
        assert_eq!(os_family(), os_family());
        assert!(!os_family().is_empty());
    }

    /// When the 64-byte clamp for OS hostnames or legacy persisted profiles
    /// lands on an ASCII space, the clamped name must trim it once so repeated
    /// canonicalization is idempotent and byte-identical to `HostReady`.
    #[test]
    fn standalone_boundary_space_canonical_name_is_idempotent() {
        let boundary = format!("{} b", "a".repeat(63));
        assert_eq!(boundary.len(), 65);
        assert!(normalize_display_name(&boundary).is_err());
        let expected = "a".repeat(63);
        assert_eq!(
            enroll_display_name(&boundary),
            expected,
            "the trailing space at byte 64 must be trimmed like HostReady trims the directory"
        );
        let canonical = canonical_standalone_display_name(&boundary);
        assert_eq!(canonical, expected);
        assert_eq!(canonical.len(), 63);
        assert_eq!(canonical, canonical.trim());
        assert_eq!(enroll_display_name(&canonical), canonical);
        assert_eq!(
            normalize_standalone_display_name(&canonical).unwrap(),
            canonical,
            "canonicalizing an already-canonical name must be a fixed point"
        );

        // The same boundary behind a multi-byte prefix: 21 × 界 = 63 bytes,
        // then a space at byte 64 and `b` at byte 65.
        let wide_boundary = format!("{} b", "界".repeat(21));
        assert_eq!(wide_boundary.len(), 65);
        let wide_expected = "界".repeat(21);
        assert_eq!(
            canonical_standalone_display_name(&wide_boundary),
            wide_expected
        );
        assert_eq!(
            normalize_standalone_display_name(&wide_expected).unwrap(),
            wide_expected
        );

        // Short names, unicode and emoji behaviour is enforced in UTF-8 bytes.
        assert_eq!(
            normalize_standalone_display_name("  Lab   Mac ").unwrap(),
            "Lab Mac"
        );
        assert_eq!(
            normalize_standalone_display_name(&"界".repeat(21)).unwrap(),
            "界".repeat(21)
        );
        assert!(normalize_standalone_display_name(&"界".repeat(22)).is_err());
        assert_eq!(
            normalize_standalone_display_name(&"😀".repeat(16)).unwrap(),
            "😀".repeat(16)
        );
        assert!(normalize_standalone_display_name(&"😀".repeat(17)).is_err());
        assert_eq!(
            normalize_standalone_display_name("   ").unwrap_err(),
            "Enter a display name."
        );
        assert_eq!(
            normalize_standalone_display_name("bad\u{0007}name").unwrap_err(),
            "The display name contains unsupported characters."
        );
    }

    #[test]
    fn ca_bundles_are_validated_persisted_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = save_standalone_ca(dir.path(), TEST_CA_PEM).unwrap();
        assert!(path.starts_with(dir.path()));
        assert_ne!(
            path,
            dir.path().join(STANDALONE_CA_FILE),
            "a new CA bundle must use its own generation file, not the legacy fixed name"
        );
        assert!(is_standalone_ca_generation(
            path.file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(std::fs::read(&path).unwrap(), TEST_CA_PEM.as_bytes());
        let second = save_standalone_ca(dir.path(), TEST_CA_PEM).unwrap();
        assert_ne!(second, path, "each save gets a distinct generation file");
        assert_eq!(std::fs::read(&second).unwrap(), TEST_CA_PEM.as_bytes());
        assert!(validate_ca_pem(TEST_CA_PEM).is_ok());
        for (value, expected) in [
            ("   ", "The CA certificate is empty."),
            (
                "not a pem",
                "The CA certificate is not a PEM certificate bundle.",
            ),
            (
                "-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n",
                "The CA certificate could not be parsed.",
            ),
        ] {
            assert_eq!(validate_ca_pem(value).unwrap_err(), expected);
        }
        let oversized = format!("{}{}", TEST_CA_PEM, "A".repeat(STANDALONE_CA_LIMIT));
        assert_eq!(
            validate_ca_pem(&oversized).unwrap_err(),
            "The CA certificate is larger than 256 KiB."
        );
        let mut profile = server();
        profile.ca_pem_path = Some(path.clone());
        assert!(profile.ca_configured());
        assert_eq!(
            read_standalone_ca(&profile).unwrap().as_deref(),
            Some(TEST_CA_PEM.as_bytes())
        );
        assert_eq!(read_standalone_ca(&server()).unwrap(), None);
        // An oversized file is rejected instead of being loaded into memory.
        let oversized = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut oversized.as_file().try_clone().unwrap(),
            &vec![b'A'; STANDALONE_CA_LIMIT + 1],
        )
        .unwrap();
        let mut oversized_server = server();
        oversized_server.ca_pem_path = Some(oversized.path().to_path_buf());
        assert_eq!(
            read_standalone_ca(&oversized_server).unwrap_err(),
            "The CA certificate is larger than 256 KiB."
        );
        remove_standalone_ca(&path);
        assert!(!profile.ca_configured());
        assert_eq!(
            read_standalone_ca(&profile).unwrap_err(),
            "Could not read the configured self-hosted CA."
        );
        // An unreadable destination reports a display-safe error.
        let blocked = tempfile::NamedTempFile::new().unwrap();
        assert!(save_standalone_ca(blocked.path(), TEST_CA_PEM).is_err());
    }

    /// a post-rename directory-flush failure reports a typed
    /// save error but leaves the just-renamed generation file in place; the
    /// failed save must remove that unreferenced bundle rather than orphaning it.
    #[test]
    fn standalone_ca_commit_failed_generation_flush_leaves_no_orphan() {
        let dir = tempfile::tempdir().unwrap();
        {
            let _forced = ForcedDirectorySyncFailure::new(dir.path());
            let error = save_standalone_ca(dir.path(), TEST_CA_PEM).unwrap_err();
            assert!(error.contains("could not be stored"), "{error}");
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed generation CA save must remove the renamed bundle: {leftovers:?}"
        );
        // Once the directory flush can succeed, the same save works normally.
        let path = save_standalone_ca(dir.path(), TEST_CA_PEM).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), TEST_CA_PEM.as_bytes());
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
    fn missing_settings_with_existing_state_are_reported_not_defaulted() {
        let dir = tempfile::tempdir().unwrap();
        // An existing identity/credential proves this is not a fresh install,
        // so a missing service.json must not silently fall back to Cloud.
        std::fs::write(dir.path().join("host-identity-seed-v1"), [7u8; 32]).unwrap();
        let error = load_config(dir.path()).unwrap_err();
        assert!(
            error.contains("missing although this Hub has existing state"),
            "{error}"
        );

        // A generation CA bundle staged before a profile commit is durable
        // state too, and the legacy fixed bundle name stays recognised.
        let generation_only = tempfile::tempdir().unwrap();
        let generation = save_standalone_ca(generation_only.path(), TEST_CA_PEM).unwrap();
        assert!(is_standalone_ca_generation(
            generation.file_name().unwrap().to_str().unwrap()
        ));
        let error = load_config(generation_only.path()).unwrap_err();
        assert!(
            error.contains("missing although this Hub has existing state"),
            "{error}"
        );
        let legacy_ca = tempfile::tempdir().unwrap();
        std::fs::write(legacy_ca.path().join(STANDALONE_CA_FILE), TEST_CA_PEM).unwrap();
        let error = load_config(legacy_ca.path()).unwrap_err();
        assert!(
            error.contains("missing although this Hub has existing state"),
            "{error}"
        );

        let fresh = tempfile::tempdir().unwrap();
        assert_eq!(load_config(fresh.path()).unwrap(), None);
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
    fn a_failed_post_rename_directory_sync_is_reported_and_a_retry_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let config = ServiceConfig {
            mode: Mode::Standalone,
            ..ServiceConfig::default()
        };
        {
            let _forced = ForcedDirectorySyncFailure::new(dir.path());
            let error = save_config(dir.path(), &config).unwrap_err();
            assert!(error.contains("could not be stored"), "{error}");
            // The atomic rename already happened, so the replacement content is
            // complete; the failure is the durability guarantee being reported
            // instead of a save that looks successful and silently vanishes.
            assert_eq!(load_config(dir.path()).unwrap(), Some(config.clone()));
        }
        // Without the injected failure the same save succeeds normally.
        save_config(dir.path(), &config).unwrap();
        assert_eq!(load_config(dir.path()).unwrap(), Some(config));
    }

    /// The forced-sync seam must track every forced directory independently so
    /// parallel tests cannot overwrite each other's injection, and each guard
    /// must release its directory on drop (including an early or unwinding drop).
    #[test]
    fn forced_directory_sync_failures_are_tracked_per_directory_and_released_on_drop() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        let first_guard = ForcedDirectorySyncFailure::new(first.path());
        let second_guard = ForcedDirectorySyncFailure::new(second.path());
        assert!(
            directory_sync_failure_is_forced(first.path()),
            "creating a second guard must not overwrite the first forced directory"
        );
        assert!(directory_sync_failure_is_forced(second.path()));
        assert!(!directory_sync_failure_is_forced(unrelated.path()));

        drop(second_guard);
        assert!(directory_sync_failure_is_forced(first.path()));
        assert!(!directory_sync_failure_is_forced(second.path()));

        drop(first_guard);
        assert!(!directory_sync_failure_is_forced(first.path()));

        // Releasing then re-forcing the same directory works cleanly.
        let again = ForcedDirectorySyncFailure::new(first.path());
        assert!(directory_sync_failure_is_forced(first.path()));
        drop(again);
        assert!(!directory_sync_failure_is_forced(first.path()));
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
            dir.path().join("relay-credential-production.json"),
            b"not a credential",
        )
        .unwrap();
        assert!(read_credential(dir.path(), CloudEnvironment::Production, "w").is_none());
    }

    #[test]
    fn unremovable_credentials_surface_a_safe_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("relay-credential-production.json")).unwrap();
        assert_eq!(
            remove_credential(dir.path(), CloudEnvironment::Production),
            Err("A local Cloud credential could not be removed.".to_string())
        );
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
        assert!(name.chars().count() <= DISPLAY_NAME_LIMIT);
        assert!(name.len() <= ENROLL_DISPLAY_NAME_LIMIT);
        assert!(!name.chars().any(char::is_control));
    }

    #[test]
    fn host_names_fit_the_wire_display_name_budget() {
        // The OS hostname is sent as the Cloud enrollment `displayName` (at
        // most 64 runes) and as the HostReady directory name (truncated to 64
        // bytes), so a longer machine name must be clamped at its source.
        let ascii = normalize_host_name(&"a".repeat(80)).expect("usable host name");
        assert_eq!(ascii, "a".repeat(ENROLL_DISPLAY_NAME_LIMIT));
        assert!(ascii.len() <= ENROLL_DISPLAY_NAME_LIMIT);

        let multibyte = normalize_host_name(&"é".repeat(40)).expect("usable host name");
        assert!(
            multibyte.len() <= ENROLL_DISPLAY_NAME_LIMIT,
            "a multi-byte hostname must stay within the 64-byte wire budget, got {} bytes",
            multibyte.len()
        );
        assert_eq!(
            multibyte,
            "é".repeat(32),
            "clamping must not split a character"
        );

        assert_eq!(
            normalize_host_name("  Lab   Mac  "),
            Some("Lab   Mac".to_string())
        );
        assert_eq!(normalize_host_name("   "), None);
        assert_eq!(normalize_host_name("bad\u{7}name"), None);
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
        assert!(validate_external_url("https://user:pass@example.test/").is_err());
        assert!(validate_external_url("https://example.test:0/").is_err());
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
    fn credential_and_ca_files_are_private_to_the_current_user() {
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
            std::fs::metadata(nested.join("relay-credential-production.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let ca = save_standalone_ca(&nested, TEST_CA_PEM).unwrap();
        assert_eq!(
            std::fs::metadata(ca).unwrap().permissions().mode() & 0o777,
            0o600
        );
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
        // Unicode White_Space (U+0085) is trimmed at the edges and rejected
        // inside; U+FEFF is not Rust whitespace, so it is rejected when it
        // precedes the scheme but percent-encoded when it appears in a path.
        assert!(validate_external_url("\u{0085}https://example.test/path").is_ok());
        assert!(validate_external_url("https://example.test/path\u{0085}").is_ok());
        assert!(validate_external_url("https://example.test/a\u{0085}b").is_err());
        assert!(validate_external_url("https://example.test/a\u{0080}b").is_err());
        assert!(validate_external_url("https://example.test/a\u{FEFF}b").is_ok());
        assert!(validate_external_url("\u{FEFF}https://example.test/path").is_err());
        // The 2048 bound is UTF-8 bytes, not characters: 1100 two-byte
        // characters exceed it even though the string is shorter than 2048
        // JavaScript/UTF-16 code units.
        assert!(
            validate_external_url(&format!("https://example.test/{}", "é".repeat(1100))).is_err()
        );
    }

    #[test]
    fn external_urls_use_the_shared_endpoint_vectors() {
        #[derive(serde::Deserialize)]
        struct Vectors {
            openable: Section,
        }

        #[derive(serde::Deserialize)]
        struct Section {
            accepted: Vec<String>,
            rejected: Vec<String>,
        }

        let vectors: Vectors =
            serde_json::from_str(include_str!("../../../proto/v1/endpoint_url_vectors.json"))
                .unwrap();
        for value in &vectors.openable.accepted {
            assert!(
                validate_external_url(value).is_ok(),
                "shared openable vector was rejected: {value:?}"
            );
        }
        for value in &vectors.openable.rejected {
            assert!(
                validate_external_url(value).is_err(),
                "shared openable vector was accepted: {value:?}"
            );
        }
    }

    #[cfg(all(not(debug_assertions), not(feature = "preview")))]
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
                prevent_sleep: false,
                standalone: None,
                legacy_standalone_relay: None,
            },
        )
        .unwrap();
        let loaded = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.environment, CloudEnvironment::Production);
    }

    #[cfg(feature = "preview")]
    #[test]
    fn preview_build_allows_environment_selection_by_default() {
        assert!(allow_environment_selection());
        let runtime = ServiceRuntime::default();
        assert_eq!(runtime.settings().build_channel, "preview");
        assert!(runtime.settings().allow_environment_selection);
    }
}
