//! Agent registry: the built-in Antigravity preset plus the optional
//! `<hub-data-dir>/acp-agents.json` custom agent list.
//!
//! Discovery is read-only and never launches an agent. A candidate exists only
//! when its command is a real executable file, so a device without Antigravity
//! installed sees no ACP row at all instead of an unusable one.
//!
//! The custom file is owner-authored configuration, so it is validated before a
//! single byte is used: a world-writable or foreign-owned file is refused on
//! Unix, ids are restricted to a conservative alphabet, and `env` values are
//! never logged, formatted or forwarded to diagnostics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// Built-in Antigravity agent id.
pub const ANTIGRAVITY_ID: &str = "antigravity";

/// Built-in Antigravity display label.
pub const ANTIGRAVITY_LABEL: &str = "Antigravity";

/// Environment seam naming the `agy` binary. A non-empty value is the only
/// candidate probed; an empty value disables the default probes entirely.
pub const ANTIGRAVITY_BIN_ENV: &str = "WHALEREIN_ANTIGRAVITY_BIN";

/// Arguments that put `agy` in ACP mode. Deliberately no
/// `--process-per-session`: one process serves every session over one stream.
pub const ANTIGRAVITY_DEFAULT_ARGS: &[&str] = &["acp"];

/// Custom agent configuration file inside the Hub data directory.
pub const AGENTS_FILE_NAME: &str = "acp-agents.json";

/// Most custom agents one file may define.
pub const MAX_CUSTOM_AGENTS: usize = 32;

/// Most arguments one agent may declare.
pub const MAX_ARGS: usize = 32;

/// Longest argument or environment value accepted.
pub const MAX_ARG_BYTES: usize = 4096;

/// Most environment entries one agent may declare.
pub const MAX_ENV_ENTRIES: usize = 32;

const PROFILE_KEY_DOMAIN: &str = "whalerein/acp/profile/v1";
const REGISTRATION_DOMAIN: &str = "whalerein/acp/registration/v1";
const ENDPOINT_DOMAIN: &str = "whalerein/acp/endpoint/v1";

/// One ACP agent the Hub may attach to.
#[derive(Clone, PartialEq, Eq)]
pub struct AcpAgentEntry {
    /// Stable profile id used for identity hashing.
    pub id: String,
    /// Owner-facing label.
    pub label: String,
    /// Absolute path to the agent executable.
    pub command: PathBuf,
    /// Arguments appended after the command.
    pub args: Vec<String>,
    /// Working directory the agent starts in.
    pub cwd: Option<PathBuf>,
    /// Extra environment entries. Never logged.
    pub env: BTreeMap<String, String>,
    /// True for the built-in Antigravity preset.
    pub builtin: bool,
}

impl std::fmt::Debug for AcpAgentEntry {
    /// Redacts the environment: it may carry an owner credential.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AcpAgentEntry")
            .field("id", &self.id)
            .field("label", &self.label)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("builtin", &self.builtin)
            .finish()
    }
}

impl AcpAgentEntry {
    /// The built-in Antigravity preset for one resolved binary.
    pub fn antigravity(command: PathBuf) -> Self {
        Self {
            id: ANTIGRAVITY_ID.to_string(),
            label: ANTIGRAVITY_LABEL.to_string(),
            command,
            args: ANTIGRAVITY_DEFAULT_ARGS
                .iter()
                .map(|arg| (*arg).to_string())
                .collect(),
            cwd: None,
            env: BTreeMap::new(),
            builtin: true,
        }
    }

    /// Durable profile identity: the built-in preset keeps its label, a custom
    /// agent keeps the label its owner gave it.
    pub fn profile(&self) -> &str {
        if self.builtin {
            ANTIGRAVITY_LABEL
        } else {
            &self.label
        }
    }

    /// Digest of the profile id. This is what the Hub registers under.
    pub fn agent_key(&self) -> String {
        digest(PROFILE_KEY_DOMAIN, &self.id)
    }

    /// Adapter-private attachment proof. It changes when the command or its
    /// arguments change, so a replaced install is a new attachment target.
    pub fn registration_key(&self) -> String {
        let mut material = format!("{}\0{}\0", self.id, self.command.display());
        for arg in &self.args {
            material.push_str(arg);
            material.push('\0');
        }
        if let Some(cwd) = &self.cwd {
            material.push_str(&cwd.display().to_string());
        }
        digest(REGISTRATION_DOMAIN, &material)
    }

    /// Adapter-private endpoint descriptor.
    pub fn endpoint_descriptor(&self) -> String {
        format!("acp-stdio:{}", self.id)
    }

    /// Internal endpoint fingerprint.
    pub fn endpoint_fingerprint(&self) -> String {
        digest(ENDPOINT_DOMAIN, &self.endpoint_descriptor())
    }

    /// Whether this entry can actually be launched right now.
    pub fn is_installed(&self) -> bool {
        is_executable_file(&self.command)
    }
}

fn digest(domain: &str, material: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    hasher.update(material.as_bytes());
    hex::encode(hasher.finalize())
}

/// Whether `path` is an executable regular file.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Environment inputs the Antigravity probe reads.
///
/// Every input is captured up front so tests can drive the probe through its
/// real decisions without mutating the process environment.
#[derive(Clone, Debug, Default)]
pub struct AntigravityProbe {
    /// `WHALEREIN_ANTIGRAVITY_BIN`; `Some("")` disables default probing.
    pub bin_override: Option<std::ffi::OsString>,
    /// `PATH`.
    pub path: Option<std::ffi::OsString>,
    /// `HOME`.
    pub home: Option<std::ffi::OsString>,
    /// `LOCALAPPDATA` (Windows default install root).
    pub local_appdata: Option<std::ffi::OsString>,
    /// Whether the Windows default path and `.exe` suffix apply.
    pub windows: bool,
}

impl AntigravityProbe {
    /// Capture the current process environment.
    pub fn from_env() -> Self {
        Self {
            bin_override: std::env::var_os(ANTIGRAVITY_BIN_ENV),
            path: std::env::var_os("PATH"),
            home: std::env::var_os("HOME"),
            local_appdata: std::env::var_os("LOCALAPPDATA"),
            windows: cfg!(windows),
        }
    }

    fn binary_name(&self) -> &'static str {
        if self.windows {
            "agy.exe"
        } else {
            "agy"
        }
    }
}

/// Every candidate path the probe would try, in priority order.
pub fn antigravity_binary_candidates(probe: &AntigravityProbe) -> Vec<PathBuf> {
    if let Some(override_value) = &probe.bin_override {
        if override_value.is_empty() {
            // Explicitly isolated: no default probing.
            return Vec::new();
        }
        return vec![PathBuf::from(override_value)];
    }
    let mut candidates = Vec::new();
    let binary = probe.binary_name();
    if let Some(path) = &probe.path {
        for directory in std::env::split_paths(path) {
            if directory.as_os_str().is_empty() {
                continue;
            }
            candidates.push(directory.join(binary));
        }
    }
    if probe.windows {
        if let Some(local_appdata) = probe
            .local_appdata
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            candidates.push(
                PathBuf::from(local_appdata)
                    .join("agy")
                    .join("bin")
                    .join(binary),
            );
        }
    } else {
        if let Some(home) = probe.home.as_deref().filter(|value| !value.is_empty()) {
            candidates.push(PathBuf::from(home).join(".local").join("bin").join(binary));
            candidates.push(
                PathBuf::from(home)
                    .join("Applications")
                    .join("Antigravity.app")
                    .join("Contents")
                    .join("Resources")
                    .join("app")
                    .join("bin")
                    .join(binary),
            );
        }
        candidates.push(
            PathBuf::from("/Applications")
                .join("Antigravity.app")
                .join("Contents")
                .join("Resources")
                .join("app")
                .join("bin")
                .join(binary),
        );
    }
    candidates
}

/// The first candidate that is an executable regular file.
pub fn resolve_antigravity_binary(probe: &AntigravityProbe) -> Option<PathBuf> {
    antigravity_binary_candidates(probe)
        .into_iter()
        .find(|candidate| is_executable_file(candidate))
}

/// Why a custom agent file was refused. Each variant is owner-actionable.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("the ACP agent configuration could not be read: {0}")]
    NotReadable(String),
    #[error("the ACP agent configuration is not valid JSON: {0}")]
    InvalidJson(String),
    #[error("the ACP agent configuration is writable by other users or owned by another account")]
    InsecurePermissions,
    #[error("the ACP agent configuration entry is invalid: {0}")]
    InvalidEntry(String),
    #[error("the ACP agent configuration entry id {0:?} duplicates an existing agent")]
    DuplicateId(String),
}

/// Result of reading the custom agent file.
#[derive(Clone, Debug, Default)]
pub struct CustomAgents {
    pub agents: Vec<AcpAgentEntry>,
    /// Whether the file exists at all.
    pub present: bool,
}

/// Read and validate `<data-dir>/acp-agents.json`.
///
/// A missing file is not an error: it simply contributes no custom agents.
pub fn load_custom_agents(path: &Path) -> Result<CustomAgents, RegistryError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CustomAgents::default())
        }
        Err(error) => return Err(RegistryError::NotReadable(error.to_string())),
    };
    if !metadata.is_file() {
        return Err(RegistryError::NotReadable(
            "the configured path is not a regular file".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Refuse world-writable files (0o002) while permitting normal 0664
        // files created under `umask 002` on macOS/Linux.
        if metadata.mode() & 0o002 != 0 {
            return Err(RegistryError::InsecurePermissions);
        }
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if metadata.uid() != euid {
            return Err(RegistryError::InsecurePermissions);
        }
    }
    let bytes =
        std::fs::read(path).map_err(|error| RegistryError::NotReadable(error.to_string()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| RegistryError::InvalidJson("the file is not UTF-8 text".into()))?;
    parse_agents(&text)
}

/// Parse the custom agent document.
pub fn parse_agents(text: &str) -> Result<CustomAgents, RegistryError> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| RegistryError::InvalidJson(error.to_string()))?;
    let Some(list) = value.get("agents") else {
        return Err(RegistryError::InvalidJson(
            "the document has no `agents` array".into(),
        ));
    };
    let Some(list) = list.as_array() else {
        return Err(RegistryError::InvalidJson(
            "`agents` is not an array".into(),
        ));
    };
    if list.len() > MAX_CUSTOM_AGENTS {
        return Err(RegistryError::InvalidEntry(format!(
            "at most {MAX_CUSTOM_AGENTS} agents may be configured"
        )));
    }
    let mut agents = Vec::with_capacity(list.len());
    for entry in list {
        agents.push(parse_agent(entry)?);
    }
    let mut seen = std::collections::HashSet::new();
    for agent in &agents {
        if agent.id == ANTIGRAVITY_ID {
            return Err(RegistryError::DuplicateId(agent.id.clone()));
        }
        if !seen.insert(agent.id.as_str()) {
            return Err(RegistryError::DuplicateId(agent.id.clone()));
        }
    }
    Ok(CustomAgents {
        agents,
        present: true,
    })
}

fn parse_agent(value: &serde_json::Value) -> Result<AcpAgentEntry, RegistryError> {
    let object = value
        .as_object()
        .ok_or_else(|| RegistryError::InvalidEntry("an entry is not an object".into()))?;
    let id = object
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RegistryError::InvalidEntry("an entry has no id".into()))?;
    if !valid_agent_id(id) {
        return Err(RegistryError::InvalidEntry(format!(
            "{id:?} is not a valid agent id"
        )));
    }
    let label = object
        .get("label")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(id)
        .trim();
    if label.is_empty() || label.chars().count() > 64 {
        return Err(RegistryError::InvalidEntry(format!(
            "{id:?} needs a label of 1..=64 characters"
        )));
    }
    let command = object
        .get("command")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| RegistryError::InvalidEntry(format!("{id:?} has no command")))?;
    let command = PathBuf::from(command);
    if !command.is_absolute() {
        return Err(RegistryError::InvalidEntry(format!(
            "{id:?} command must be an absolute path"
        )));
    }
    let mut args = Vec::new();
    if let Some(list) = object.get("args") {
        let Some(list) = list.as_array() else {
            return Err(RegistryError::InvalidEntry(format!(
                "{id:?} args is not an array"
            )));
        };
        if list.len() > MAX_ARGS {
            return Err(RegistryError::InvalidEntry(format!(
                "{id:?} has more than {MAX_ARGS} arguments"
            )));
        }
        for arg in list {
            let arg = arg.as_str().ok_or_else(|| {
                RegistryError::InvalidEntry(format!("{id:?} has a non-string argument"))
            })?;
            args.push(checked_text(arg, id, "argument")?);
        }
    }
    let cwd = match object.get("cwd") {
        Some(serde_json::Value::String(cwd)) => {
            let cwd = PathBuf::from(cwd);
            if !cwd.is_absolute() {
                return Err(RegistryError::InvalidEntry(format!(
                    "{id:?} cwd must be an absolute path"
                )));
            }
            Some(cwd)
        }
        Some(serde_json::Value::Null) | None => None,
        Some(_) => {
            return Err(RegistryError::InvalidEntry(format!(
                "{id:?} cwd is not a string"
            )))
        }
    };
    let mut env = BTreeMap::new();
    if let Some(value) = object.get("env") {
        let Some(map) = value.as_object() else {
            return Err(RegistryError::InvalidEntry(format!(
                "{id:?} env is not an object"
            )));
        };
        if map.len() > MAX_ENV_ENTRIES {
            return Err(RegistryError::InvalidEntry(format!(
                "{id:?} has more than {MAX_ENV_ENTRIES} environment entries"
            )));
        }
        for (key, value) in map {
            if !valid_env_key(key) {
                // The key itself is a name, so naming it cannot leak a value.
                return Err(RegistryError::InvalidEntry(format!(
                    "{id:?} has an invalid environment key"
                )));
            }
            let value = value.as_str().ok_or_else(|| {
                RegistryError::InvalidEntry(format!("{id:?} environment values must be strings"))
            })?;
            env.insert(key.clone(), checked_text(value, id, "environment value")?);
        }
    }
    Ok(AcpAgentEntry {
        id: id.to_string(),
        label: label.to_string(),
        command,
        args,
        cwd,
        env,
        builtin: false,
    })
}

fn checked_text(value: &str, id: &str, what: &str) -> Result<String, RegistryError> {
    if value.len() > MAX_ARG_BYTES || value.contains('\0') {
        return Err(RegistryError::InvalidEntry(format!(
            "{id:?} has an invalid {what}"
        )));
    }
    Ok(value.to_string())
}

/// `[a-z0-9][a-z0-9_-]{0,31}` exactly.
pub fn valid_agent_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if bytes.len() > 32 {
        return false;
    }
    bytes[1..].iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
    })
}

fn valid_env_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || *first == b'_') {
        return false;
    }
    if bytes.len() > 64 {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// The Hub data directory's custom agent file, when one is configured.
pub fn agents_file(data_dir: &Path) -> PathBuf {
    data_dir.join(AGENTS_FILE_NAME)
}

/// Everything discovery needs: the probe, the custom file and any explicit
/// entries supplied by the embedding build or a test.
#[derive(Clone, Debug, Default)]
pub struct DiscoveryConfig {
    pub probe: AntigravityProbe,
    pub agents_file: Option<PathBuf>,
    pub entries: Vec<AcpAgentEntry>,
}

/// Resolve every currently launchable agent, in display order.
///
/// Explicit entries win as-is; the built-in Antigravity preset is added when
/// `agy` exists; custom agents from the file are appended. Installed-ness is
/// re-proven here, so a removed binary never produces a candidate.
pub fn discover_entries(config: &DiscoveryConfig) -> Result<Vec<AcpAgentEntry>, RegistryError> {
    if !config.entries.is_empty() {
        return Ok(config
            .entries
            .iter()
            .filter(|entry| entry.is_installed())
            .cloned()
            .collect());
    }
    let mut entries = Vec::new();
    if let Some(binary) = resolve_antigravity_binary(&config.probe) {
        entries.push(AcpAgentEntry::antigravity(binary));
    }
    if let Some(path) = &config.agents_file {
        let custom = load_custom_agents(path)?;
        for agent in custom.agents {
            if agent.is_installed() {
                entries.push(agent);
            }
        }
    }
    Ok(entries)
}
