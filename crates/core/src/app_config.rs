//! The authoritative client-configuration document.
//!
//! One versioned TOML owns the App selection and the typed Core instance
//! entries. Core validates every candidate through the same rules as
//! `Core::open`; this module owns document shape, relative-path anchoring,
//! and atomic commit order. All document and CA writes are atomic through
//! Core's shared configuration writer. Platform shells call this module
//! directly; the UniFFI surface is a thin wrapper in [`crate::ffi::app_config`].
//!
//! Commit rules:
//!
//! - PEM bundles are validated in memory before any disk write;
//! - the materialized per-instance TOML is written before the app document;
//! - the app document's `[app] active_instance` is the startup commit point.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::instance::Instance;
use crate::api::{ClientConfig, ClientService, Core, Environment, TransportSettings};
use crate::app_state::{AppError, AppResult, ErrorCode};

const APP_DOCUMENT_VERSION: u32 = 1;
const INSTANCE_VERSION: u32 = 1;
const MAX_PATH_BYTES: usize = 4096;
const MAX_PEM_BYTES: usize = 1024 * 1024;
/// Bound for an imported Standalone CA bundle. The bundle is a small trust
/// root; a value above this is refused before any parse or disk write.
const MAX_STANDALONE_CA_BYTES: usize = 256 * 1024;
const ACTIVE_CLOUD_ID: &str = "cloud-production";
const STANDALONE_ID: &str = "standalone";
const LOCAL_ENVIRONMENT: &str = "local";

/// App-level settings exposed to mobile shells.
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSettingsView {
    pub active_instance_id: String,
    pub reasoning_visible: bool,
    /// Composer default while a turn is running: `queue` or `steer`.
    pub default_running_delivery: String,
}

/// One typed instance entry with app-document-relative paths resolved.
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceView {
    pub id: String,
    pub service: String,
    pub environment: Option<String>,
    /// Absolute data directory resolved against the app document.
    pub data_dir: String,
    /// Absolute materialized Core TOML path for this instance.
    pub config_path: String,
    pub has_standalone_ca: bool,
    /// Absolute CA bundle path when the instance references one.
    pub standalone_ca_path: Option<String>,
    /// True when the local Cloud instance pins an imported root CA.
    pub has_cloud_ca: bool,
    /// Absolute local Cloud CA bundle path when one is referenced.
    pub cloud_ca_path: Option<String>,
}

/// The whole authoritative document as mobile shells see it.
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfigView {
    pub path: String,
    pub version: u32,
    pub app: AppSettingsView,
    pub instances: Vec<InstanceView>,
}

/// Editable instance fields. `data_dir` is relative to the app document.
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceInput {
    pub id: String,
    pub service: String,
    pub environment: Option<String>,
    pub data_dir: String,
    pub standalone_ca_pem: Option<String>,
    /// Imported mkcert root bundle for the local Cloud instance.
    pub cloud_ca_pem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppDocument {
    version: u32,
    app: AppSettingsDoc,
    instances: BTreeMap<String, InstanceRecord>,
    /// Unknown document keys are preserved across a rewrite instead of being
    /// silently deleted by the typed round trip.
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppSettingsDoc {
    active_instance: String,
    #[serde(default)]
    reasoning_visible: bool,
    #[serde(default = "default_running_delivery_value")]
    default_running_delivery: String,
    /// Forward-compatible `[app]` residue.
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstanceRecord {
    version: u32,
    service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cloud_environment: Option<String>,
    data_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    standalone_ca_certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cloud_ca_certificate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transport: Option<TransportRecord>,
    /// Forward-compatible per-instance residue.
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

/// App-document transport settings plus forward-compatible `[transport]`
/// residue. The materialized Core config keeps the typed settings; the app
/// document is authoritative and must not delete keys it does not know.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TransportRecord {
    #[serde(flatten)]
    settings: TransportSettings,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
struct LoadedDocument {
    path: PathBuf,
    doc: AppDocument,
}

fn default_running_delivery_value() -> String {
    "queue".to_owned()
}

impl AppConfigView {
    #[cfg(test)]
    fn active_instance(&self) -> Option<&InstanceView> {
        self.instances
            .iter()
            .find(|instance| instance.id == self.app.active_instance_id)
    }
}

impl LoadedDocument {
    fn view(&self) -> AppConfigView {
        let base = self.base();
        AppConfigView {
            path: self.path.to_string_lossy().into_owned(),
            version: APP_DOCUMENT_VERSION,
            app: AppSettingsView {
                active_instance_id: self.doc.app.active_instance.clone(),
                reasoning_visible: self.doc.app.reasoning_visible,
                default_running_delivery: self.doc.app.default_running_delivery.clone(),
            },
            instances: self
                .doc
                .instances
                .iter()
                .map(|(id, record)| instance_view(&base, id, record))
                .collect(),
        }
    }

    fn base(&self) -> PathBuf {
        app_base(&self.path)
    }
}

// ---------------------------------------------------------------------------
// Document operations
// ---------------------------------------------------------------------------

/// Read the authoritative document without writing anything.
pub fn read(path: &Path) -> AppResult<AppConfigView> {
    Ok(read_document(path)?.view())
}

/// Validate a candidate instance without touching the filesystem.
pub fn validate_instance(path: &Path, input: &InstanceInput) -> AppResult<AppConfigView> {
    let loaded = read_document(path)?;
    let candidate = candidate_record(&loaded, input)?;
    validate_candidate(
        &loaded,
        &input.id,
        &candidate,
        input.standalone_ca_pem.as_deref(),
        input.cloud_ca_pem.as_deref(),
    )?;
    Ok(loaded.view())
}

/// Remove one non-active instance entry. Instance data is left on disk.
pub fn remove_instance(path: &Path, id: &str) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    validate_id(id)?;
    if loaded.doc.app.active_instance == id {
        return Err(conflict());
    }
    if loaded.doc.instances.remove(id).is_none() {
        return Err(not_found());
    }
    commit_document(&loaded, &write_document)?;
    Ok(loaded.view())
}

/// Remove the local Cloud instance and its CA bundle.
///
/// A local instance cannot resolve trust without its explicit CA, so clearing
/// the reference would leave it unopenable. Removing it returns the selector to
/// its create-Local path; the data directory is left on disk.
pub fn remove_cloud_ca(path: &Path, id: &str) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    validate_id(id)?;
    if loaded.doc.app.active_instance == id {
        return Err(conflict());
    }
    let Some(record) = loaded.doc.instances.get(id).cloned() else {
        return Err(not_found());
    };
    if record.service != "whalerein_cloud"
        || record.cloud_environment.as_deref() != Some(LOCAL_ENVIRONMENT)
    {
        return Err(invalid_input());
    }
    loaded.doc.instances.remove(id);
    let outcome = commit_document(&loaded, &write_document);
    let applied = outcome.is_ok() || document_matches(&loaded);
    if applied {
        if let Some(reference) = record.cloud_ca_certificate {
            // Post-commit cleanup is best effort; a failed unlink is an orphan
            // public bundle, not a failed removal.
            let _ = remove_file_if_present(&resolve_reference_path(&loaded.base(), &reference));
        }
    }
    outcome.map(|()| loaded.view())
}

/// Remove the Standalone CA reference and delete the instance-owned bundle.
pub fn remove_ca(path: &Path, id: &str) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    validate_id(id)?;
    let Some(record) = loaded.doc.instances.get(id).cloned() else {
        return Err(not_found());
    };
    let Some(reference) = record.standalone_ca_certificate.clone() else {
        return Ok(loaded.view());
    };
    let mut next = record;
    next.standalone_ca_certificate = None;
    loaded.doc.instances.insert(id.to_owned(), next);
    let materialized =
        PriorFile::capture(instance_directory(&loaded.base(), id).join("instance.toml"))?;
    let outcome = materialize(&loaded, id).and_then(|()| commit_document(&loaded, &write_document));
    let applied = outcome.is_ok() || document_matches(&loaded);
    if !applied {
        materialized.restore();
        return Err(outcome.expect_err("not applied"));
    }
    // The document carries the removal; the bundle unlink is best effort after
    // the commit point (a failed unlink is an orphan, not a trust change).
    let _ = remove_file_if_present(&resolve_reference_path(&loaded.base(), &reference));
    outcome.map(|()| loaded.view())
}

/// Persist only the App-section reasoning visibility flag.
pub fn set_reasoning_visible(path: &Path, visible: bool) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    loaded.doc.app.reasoning_visible = visible;
    commit_document(&loaded, &write_document)?;
    Ok(loaded.view())
}

/// Persist the composer's default delivery while a turn is running.
pub fn set_default_running_delivery(path: &Path, mode: &str) -> AppResult<AppConfigView> {
    let mode = parse_running_delivery(mode)?;
    let mut loaded = read_document(path)?;
    loaded.doc.app.default_running_delivery = mode.to_owned();
    commit_document(&loaded, &write_document)?;
    Ok(loaded.view())
}

// ---------------------------------------------------------------------------
// Document lifecycle
// ---------------------------------------------------------------------------

fn invalid_input() -> AppError {
    AppError::new(ErrorCode::InvalidInput)
}

fn not_found() -> AppError {
    AppError::new(ErrorCode::NotFound)
}

fn conflict() -> AppError {
    AppError::new(ErrorCode::Conflict)
}

fn internal() -> AppError {
    AppError::new(ErrorCode::Internal)
}

type DocumentWriter<'a> = &'a dyn Fn(&Path, &[u8]) -> AppResult<()>;

fn write_document(path: &Path, bytes: &[u8]) -> AppResult<()> {
    Core::write_config_atomically(path, bytes).map_err(|_| internal())
}

fn remove_file_if_present(path: &Path) -> AppResult<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(internal()),
    }
}

/// Create the document on first launch and materialize every instance.
///
/// An existing document is never overwritten. Legacy `preferences.json` and
/// `core/` paths are never read, migrated or deleted.
///
/// Control-plane isolation: once the authoritative document itself is valid,
/// materializing each instance is best-effort. A corrupt or polluted `data_dir`
/// on one instance must not prevent the shell from loading the configuration
/// document or from opening another healthy instance, so one failure never
/// stops the remaining entries. Opening or activating an instance still
/// enforces full validation.
pub fn bootstrap(path: &Path) -> AppResult<AppConfigView> {
    validate_path(path)?;
    let path = absolute(path)?;
    if !path.exists() {
        let loaded = LoadedDocument {
            path: path.clone(),
            doc: default_document(),
        };
        commit_document(&loaded, &write_document)?;
    }
    let loaded = read_document(&path)?;
    // Every built-in and user instance gets its Core TOML now: a shell may open
    // a non-active instance (the temporary Standalone bridge, a service switch)
    // without first forcing `active_instance`, and it must not have to write a
    // file itself.
    for id in loaded.doc.instances.keys() {
        let _ = materialize(&loaded, id);
    }
    Ok(loaded.view())
}

/// Materialize one instance's Core TOML without changing the active selection.
///
/// This is the idempotent preparation primitive a shell calls before it opens a
/// non-active instance. It never rewrites the app document and never creates
/// instance runtime state; a failure leaves the document untouched.
pub fn prepare_instance(path: &Path, id: &str) -> AppResult<AppConfigView> {
    let loaded = read_document(path)?;
    validate_id(id)?;
    if !loaded.doc.instances.contains_key(id) {
        return Err(not_found());
    }
    materialize(&loaded, id)?;
    Ok(loaded.view())
}

fn read_document(path: &Path) -> AppResult<LoadedDocument> {
    validate_path(path)?;
    let path = absolute(path)?;
    let text = fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            not_found()
        } else {
            internal()
        }
    })?;
    let doc: AppDocument = toml_edit::de::from_str(&text).map_err(|_| invalid_input())?;
    validate_document(&doc)?;
    Ok(LoadedDocument { path, doc })
}

fn validate_document(doc: &AppDocument) -> AppResult<()> {
    if doc.version != APP_DOCUMENT_VERSION {
        return Err(invalid_input());
    }
    validate_id(&doc.app.active_instance)?;
    parse_running_delivery(&doc.app.default_running_delivery)?;
    for (id, record) in &doc.instances {
        validate_id(id)?;
        validate_instance_record(record)?;
    }
    if !doc.instances.contains_key(&doc.app.active_instance) {
        return Err(invalid_input());
    }
    Ok(())
}

fn is_contained_reference(reference: &str) -> bool {
    if reference.is_empty() {
        return false;
    }
    let path = Path::new(reference);
    if path.is_absolute() {
        return false;
    }
    path.components().all(|component| {
        matches!(
            component,
            std::path::Component::CurDir | std::path::Component::Normal(_)
        )
    })
}

fn validate_instance_record(record: &InstanceRecord) -> AppResult<()> {
    if record.version != INSTANCE_VERSION {
        return Err(invalid_input());
    }
    parse_service(&record.service)?;
    if !is_contained_reference(&record.data_dir) {
        return Err(invalid_input());
    }
    if let Some(environment) = &record.cloud_environment {
        parse_environment(environment)?;
    }
    if let Some(path) = &record.standalone_ca_certificate {
        if !is_contained_reference(path) {
            return Err(invalid_input());
        }
    }
    if let Some(path) = &record.cloud_ca_certificate {
        if !is_contained_reference(path) {
            return Err(invalid_input());
        }
    }
    Ok(())
}

fn default_document() -> AppDocument {
    let mut instances = BTreeMap::new();
    instances.insert(
        ACTIVE_CLOUD_ID.to_owned(),
        InstanceRecord {
            version: INSTANCE_VERSION,
            service: "whalerein_cloud".to_owned(),
            data_dir: "instances/cloud-production/data".to_owned(),
            cloud_environment: Some("production".to_owned()),
            standalone_ca_certificate: None,
            cloud_ca_certificate: None,
            transport: None,
            extra: BTreeMap::new(),
        },
    );
    instances.insert(
        STANDALONE_ID.to_owned(),
        InstanceRecord {
            version: INSTANCE_VERSION,
            service: "standalone".to_owned(),
            data_dir: "instances/standalone/data".to_owned(),
            cloud_environment: None,
            standalone_ca_certificate: None,
            cloud_ca_certificate: None,
            transport: None,
            extra: BTreeMap::new(),
        },
    );
    AppDocument {
        version: APP_DOCUMENT_VERSION,
        app: AppSettingsDoc {
            active_instance: ACTIVE_CLOUD_ID.to_owned(),
            reasoning_visible: false,
            default_running_delivery: default_running_delivery_value(),
            extra: BTreeMap::new(),
        },
        instances,
        extra: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// Mutations
// ---------------------------------------------------------------------------

/// Save one instance and materialize it before committing the document.
pub fn save_instance(path: &Path, input: InstanceInput) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    let mut record = candidate_record(&loaded, &input)?;
    validate_candidate(
        &loaded,
        &input.id,
        &record,
        input.standalone_ca_pem.as_deref(),
        input.cloud_ca_pem.as_deref(),
    )?;

    let base = loaded.base();
    let previous_standalone = record.standalone_ca_certificate.clone();
    let previous_cloud = record.cloud_ca_certificate.clone();
    // Capture every owned file this save can replace before the first write so
    // the previous generation survives a failed document commit.
    let rollback = InstanceRollback::capture(&base, &input.id, &input)?;

    if input.standalone_ca_pem.is_some() {
        record.standalone_ca_certificate = Some(format!("instances/{}/ca.pem", input.id));
    }
    if input.cloud_ca_pem.is_some() {
        record.cloud_ca_certificate = Some(format!("instances/{}/cloud-ca.pem", input.id));
    }
    match parse_service(&record.service)? {
        ClientService::WhaleReinCloud => record.standalone_ca_certificate = None,
        ClientService::Standalone => record.cloud_ca_certificate = None,
    }

    let standalone_cleared = record.standalone_ca_certificate.is_none();
    let cloud_cleared = record.cloud_ca_certificate.is_none();
    loaded.doc.instances.insert(input.id.clone(), record);

    // Stage the derived files first. A post-rename failure here means the
    // document write was never attempted, so the previous generation must be
    // restored (a writer can report an error after its rename landed - the
    // directory-fsync failure - and the new CA bundle must not stay installed
    // while this call reported nothing saved).
    let prepared = write_ca_if_provided(
        &base,
        &input.id,
        "ca.pem",
        input.standalone_ca_pem.as_deref(),
        MAX_STANDALONE_CA_BYTES,
    )
    .and_then(|()| {
        write_ca_if_provided(
            &base,
            &input.id,
            "cloud-ca.pem",
            input.cloud_ca_pem.as_deref(),
            MAX_PEM_BYTES,
        )
    })
    .and_then(|()| materialize(&loaded, &input.id));
    if let Err(error) = prepared {
        rollback.restore();
        return Err(error);
    }
    // The app document is the commit point. A post-rename document failure
    // (directory-fsync equivalent) means the rename already landed: keep the new
    // derived files so nothing disagrees with app.toml; otherwise restore them.
    let outcome = commit_document(&loaded, &write_document);
    let applied = outcome.is_ok() || document_matches(&loaded);
    if !applied {
        rollback.restore();
        return Err(outcome.expect_err("not applied"));
    }
    remove_cleared_bundles(
        &base,
        previous_standalone,
        previous_cloud,
        standalone_cleared,
        cloud_cleared,
    );
    outcome.map(|()| loaded.view())
}

/// Write a validated CA bundle atomically. `InstanceRollback` owns restoring
/// the previous bundle when the app-document commit later fails.
fn write_ca_if_provided(
    base: &Path,
    id: &str,
    file_name: &str,
    pem: Option<&str>,
    max_bytes: usize,
) -> AppResult<()> {
    let Some(pem) = pem else {
        return Ok(());
    };
    if pem.is_empty() || pem.len() > max_bytes {
        return Err(invalid_input());
    }
    let target = instance_directory(base, id).join(file_name);
    Core::write_config_atomically(&target, pem.as_bytes()).map_err(|_| internal())
}

/// Previous bytes of one file Core owns, captured before a multi-file commit.
///
/// The app document is the commit point, but materializing an instance writes
/// the Core TOML and CA bundles first. If the final document write fails (IO
/// error, crash-window test, permission change), restoring these snapshots keeps
/// the previous complete generation installed: a failed save must never leave a
/// new trust bundle or instance configuration active while the caller was told
/// nothing was saved.
struct PriorFile {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

impl PriorFile {
    fn capture(path: PathBuf) -> AppResult<Self> {
        match fs::read(&path) {
            Ok(bytes) => Ok(Self {
                path,
                bytes: Some(bytes),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(Self { path, bytes: None })
            }
            Err(_) => Err(internal()),
        }
    }

    /// Best effort: the app document is still the previous generation, so a
    /// failed restore can only leave the new file beside an old document and
    /// never a missing or partial one (each write is atomic).
    fn restore(&self) {
        match &self.bytes {
            Some(bytes) => {
                let _ = Core::write_config_atomically(&self.path, bytes);
            }
            None => {
                let _ = remove_file_if_present(&self.path);
            }
        }
    }
}

/// Previous generation of every file `save_instance`/CA edits may replace.
struct InstanceRollback {
    files: Vec<PriorFile>,
}

impl InstanceRollback {
    fn capture(base: &Path, id: &str, input: &InstanceInput) -> AppResult<Self> {
        let instance_dir = instance_directory(base, id);
        let mut files = vec![PriorFile::capture(instance_dir.join("instance.toml"))?];
        if input.standalone_ca_pem.is_some() {
            files.push(PriorFile::capture(instance_dir.join("ca.pem"))?);
        }
        if input.cloud_ca_pem.is_some() {
            files.push(PriorFile::capture(instance_dir.join("cloud-ca.pem"))?);
        }
        Ok(Self { files })
    }

    fn restore(&self) {
        for file in &self.files {
            file.restore();
        }
    }
}

/// Make one existing instance the startup selection.
///
/// The destination is materialized and validated before the app document
/// commits. A failure leaves the previous document and selection untouched.
pub fn set_active(path: &Path, id: &str) -> AppResult<AppConfigView> {
    set_active_with(path, id, &write_document)
}

fn set_active_with(path: &Path, id: &str, writer: DocumentWriter<'_>) -> AppResult<AppConfigView> {
    let mut loaded = read_document(path)?;
    validate_id(id)?;
    if !loaded.doc.instances.contains_key(id) {
        return Err(not_found());
    }
    let materialized =
        PriorFile::capture(instance_directory(&loaded.base(), id).join("instance.toml"))?;
    let result = materialize(&loaded, id).and_then(|()| {
        loaded.doc.app.active_instance = id.to_owned();
        commit_document(&loaded, writer)
    });
    if let Err(error) = result {
        if !document_matches(&loaded) {
            materialized.restore();
        }
        return Err(error);
    }
    Ok(loaded.view())
}

fn commit_document(loaded: &LoadedDocument, writer: DocumentWriter<'_>) -> AppResult<()> {
    let text = toml_edit::ser::to_string_pretty(&loaded.doc).map_err(|_| internal())?;
    writer(&loaded.path, text.as_bytes())
}

/// True when the document on disk is exactly the intended new generation.
///
/// A writer can report an error after its rename landed (a directory-fsync
/// failure). Re-reading the commit point distinguishes "the change is applied
/// but not proven durable" from "the change was not applied": only the latter
/// may restore the derived CA/instance files.
fn document_matches(loaded: &LoadedDocument) -> bool {
    let Ok(intended) = toml_edit::ser::to_string_pretty(&loaded.doc) else {
        return false;
    };
    matches!(fs::read(&loaded.path), Ok(bytes) if bytes == intended.as_bytes())
}

/// Post-commit cleanup of CA bundles a save no longer references. Best effort:
/// the document already committed, so a failed unlink must not be reported as a
/// failed save (it would be an orphan public bundle, not a trust change).
fn remove_cleared_bundles(
    base: &Path,
    previous_standalone: Option<String>,
    previous_cloud: Option<String>,
    standalone_cleared: bool,
    cloud_cleared: bool,
) {
    if standalone_cleared {
        if let Some(previous) = previous_standalone {
            let _ = fs::remove_file(resolve_reference_path(base, &previous));
        }
    }
    if cloud_cleared {
        if let Some(previous) = previous_cloud {
            let _ = fs::remove_file(resolve_reference_path(base, &previous));
        }
    }
}

fn candidate_record(loaded: &LoadedDocument, input: &InstanceInput) -> AppResult<InstanceRecord> {
    validate_id(&input.id)?;
    let service = parse_service(&input.service)?;
    let environment = match input.environment.as_deref() {
        None => None,
        Some(environment) => Some(environment_name(parse_environment(environment)?).to_owned()),
    };
    if service == ClientService::WhaleReinCloud {
        if environment.is_none() {
            return Err(invalid_input());
        }
    } else if environment.is_some() {
        return Err(invalid_input());
    }
    if input.data_dir.is_empty() || input.data_dir.len() > MAX_PATH_BYTES {
        return Err(invalid_input());
    }
    if input.standalone_ca_pem.is_some() && service != ClientService::Standalone {
        return Err(invalid_input());
    }
    if input.cloud_ca_pem.is_some()
        && (service != ClientService::WhaleReinCloud
            || environment.as_deref() != Some(LOCAL_ENVIRONMENT))
    {
        return Err(invalid_input());
    }
    let existing = loaded.doc.instances.get(&input.id);
    Ok(InstanceRecord {
        version: INSTANCE_VERSION,
        service: input.service.clone(),
        data_dir: input.data_dir.clone(),
        cloud_environment: environment,
        standalone_ca_certificate: match service {
            ClientService::Standalone => {
                existing.and_then(|record| record.standalone_ca_certificate.clone())
            }
            ClientService::WhaleReinCloud => None,
        },
        cloud_ca_certificate: match service {
            ClientService::WhaleReinCloud => {
                existing.and_then(|record| record.cloud_ca_certificate.clone())
            }
            ClientService::Standalone => None,
        },
        transport: existing.and_then(|record| record.transport.clone()),
        // Unknown keys on a re-saved instance survive the rewrite.
        extra: existing
            .map(|record| record.extra.clone())
            .unwrap_or_default(),
    })
}

fn validate_candidate(
    loaded: &LoadedDocument,
    id: &str,
    record: &InstanceRecord,
    standalone_ca_pem: Option<&str>,
    cloud_ca_pem: Option<&str>,
) -> AppResult<()> {
    // A Standalone CA is validated here, before any disk write: non-empty,
    // within the small-bundle bound, and at least one parseable X.509
    // certificate. The local Cloud CA keeps the legacy larger bound because it
    // can be a full development trust bundle.
    if let Some(pem) = standalone_ca_pem {
        validate_standalone_ca_pem(pem)?;
    }
    if let Some(pem) = cloud_ca_pem {
        if pem.is_empty() || pem.len() > MAX_PEM_BYTES {
            return Err(invalid_input());
        }
    }
    let pem_override = standalone_ca_pem.or(cloud_ca_pem);
    let instance_dir = instance_directory(&loaded.base(), id);
    let config_path = instance_dir.join("instance.toml");
    let config = client_config(record, &loaded.base(), &instance_dir)?;
    Instance::validate_with_ca(&config_path, &config, pem_override.map(str::as_bytes))
        .map_err(|_| invalid_input())
}

/// Validate one imported Standalone CA bundle before it reaches the disk.
///
/// The bundle must be non-empty, at most [`MAX_STANDALONE_CA_BYTES`], and decode
/// to at least one parseable X.509 certificate. Arbitrary text or a truncated
/// PEM is rejected instead of being staged as a trust root.
fn validate_standalone_ca_pem(pem: &str) -> AppResult<()> {
    if pem.is_empty() || pem.len() > MAX_STANDALONE_CA_BYTES {
        return Err(invalid_input());
    }
    crate::configuration::trust::validate_x509_ca_pem(pem.as_bytes()).map_err(|_| invalid_input())
}

fn materialize(loaded: &LoadedDocument, id: &str) -> AppResult<()> {
    let record = loaded.doc.instances.get(id).ok_or_else(not_found)?;
    let instance_dir = instance_directory(&loaded.base(), id);
    let config_path = instance_dir.join("instance.toml");
    let config = client_config(record, &loaded.base(), &instance_dir)?;
    Core::validate_client_config(&config_path, &config).map_err(|_| invalid_input())?;
    let text = toml_edit::ser::to_string(&config).map_err(|_| internal())?;
    Core::write_config_atomically(&config_path, text.as_bytes()).map_err(|_| internal())
}

/// Build a typed Core config whose relative paths resolve from the
/// materialized instance file's directory.
fn client_config(
    record: &InstanceRecord,
    base: &Path,
    instance_dir: &Path,
) -> AppResult<ClientConfig> {
    let service = parse_service(&record.service)?;
    let environment = match record.cloud_environment.as_deref() {
        None => None,
        Some(environment) => Some(parse_environment(environment)?),
    };
    let data_dir = relative_to_instance(base, &record.data_dir, instance_dir);
    let standalone_ca_certificate = record
        .standalone_ca_certificate
        .as_deref()
        .map(|reference| {
            relative_or_absolute(&resolve_reference_path(base, reference), instance_dir)
        });
    let cloud_ca_certificate = record.cloud_ca_certificate.as_deref().map(|reference| {
        relative_or_absolute(&resolve_reference_path(base, reference), instance_dir)
    });
    Ok(ClientConfig {
        version: INSTANCE_VERSION,
        service,
        data_dir,
        cloud_environment: environment,
        standalone_ca_certificate,
        cloud_ca_certificate,
        transport: record
            .transport
            .as_ref()
            .map(|transport| transport.settings.clone()),
    })
}

fn relative_to_instance(base: &Path, reference: &str, instance_dir: &Path) -> PathBuf {
    let absolute = resolve_reference_path(base, reference);
    relative_or_absolute(&absolute, instance_dir)
}

fn relative_or_absolute(path: &Path, directory: &Path) -> PathBuf {
    let resolved_path = absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved_directory = absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
    resolved_path
        .strip_prefix(&resolved_directory)
        .map(Path::to_path_buf)
        .unwrap_or(resolved_path)
}

fn resolve_reference_path(base: &Path, reference: &str) -> PathBuf {
    let path = Path::new(reference);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn instance_view(base: &Path, id: &str, record: &InstanceRecord) -> InstanceView {
    let ca_path = record
        .standalone_ca_certificate
        .as_deref()
        .map(|reference| resolve_reference_path(base, reference));
    let cloud_ca_path = record
        .cloud_ca_certificate
        .as_deref()
        .map(|reference| resolve_reference_path(base, reference));
    InstanceView {
        id: id.to_owned(),
        service: record.service.clone(),
        environment: record.cloud_environment.clone(),
        data_dir: resolve_reference_path(base, &record.data_dir)
            .to_string_lossy()
            .into_owned(),
        config_path: instance_directory(base, id)
            .join("instance.toml")
            .to_string_lossy()
            .into_owned(),
        has_standalone_ca: ca_path.as_ref().is_some_and(|path| path.is_file()),
        standalone_ca_path: ca_path.map(|path| path.to_string_lossy().into_owned()),
        has_cloud_ca: cloud_ca_path.as_ref().is_some_and(|path| path.is_file()),
        cloud_ca_path: cloud_ca_path.map(|path| path.to_string_lossy().into_owned()),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn validate_path(path: &Path) -> AppResult<()> {
    let text = path.to_string_lossy();
    if text.is_empty() || text.len() > MAX_PATH_BYTES {
        return Err(invalid_input());
    }
    Ok(())
}

fn validate_id(id: &str) -> AppResult<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(invalid_input());
    }
    Ok(())
}

fn parse_service(value: &str) -> AppResult<ClientService> {
    match value {
        "whalerein_cloud" => Ok(ClientService::WhaleReinCloud),
        "standalone" => Ok(ClientService::Standalone),
        _ => Err(invalid_input()),
    }
}

fn environment_name(value: Environment) -> &'static str {
    match value {
        Environment::Production => "production",
        Environment::Staging => "staging",
        Environment::Local => "local",
        _ => "unknown",
    }
}

fn parse_running_delivery(value: &str) -> AppResult<&str> {
    match value {
        "queue" => Ok("queue"),
        "steer" => Ok("steer"),
        _ => Err(invalid_input()),
    }
}

fn parse_environment(value: &str) -> AppResult<Environment> {
    match value {
        "production" => Ok(Environment::Production),
        "staging" => Ok(Environment::Staging),
        "local" => Ok(Environment::Local),
        _ => Err(invalid_input()),
    }
}

fn app_base(path: &Path) -> PathBuf {
    absolute(path)
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn instance_directory(base: &Path, id: &str) -> PathBuf {
    base.join("instances").join(id)
}

fn absolute(path: &Path) -> AppResult<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(invalid_input());
    }
    std::path::absolute(path).map_err(|_| invalid_input())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const VALID_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBazCCARKgAwIBAgIUCYEJf6AWvrWHzQnqALYWDNrwYfgwCgYIKoZIzj0EAwIw
HDEaMBgGA1UEAwwRV2hhbGVSZWluIFRlc3QgQ0EwHhcNMjYxMTE0MDQzMDA2WhcN
MzYxMTExMDQzMDA2WjAcMRowGAYDVQQDDBFXaGFsZVJlaW4gVGVzdCBDQTBZMBMG
ByqGSM49AgEGCCqGSM49AwEHA0IABIDzEtmehsRaR0Vx65NWD4y1kflMTDFblTA8
64kOENsLgnPx+O1z8BV4JzL5+wqRd/gcxvR5WULQOuxjCoDpm4ejMjAwMB0GA1Ud
DgQWBBQ0nEJTr/TR1J9+vLqmx9euDviHNzAPBgNVHRMBAf8EBTADAQH/MAoGCCqG
SM49BAMCA0cAMEQCIEyFy7p0NegnWrzl41pLP89cCp9itTXSeJ8I13iKpm28AiAR
kg3kmwrRgJT2uxIVgusk+cBIKzWjxMwkC7uvy8RsrQ==
-----END CERTIFICATE-----
";

    fn document(root: &Path) -> PathBuf {
        root.join("client/app.toml")
    }

    fn bootstrap(root: &Path) -> AppConfigView {
        super::bootstrap(&document(root)).unwrap()
    }

    fn save(root: &Path, input: InstanceInput) -> AppResult<AppConfigView> {
        save_instance(&document(root), input)
    }

    fn standalone_input(ca: Option<&str>) -> InstanceInput {
        InstanceInput {
            id: "standalone".into(),
            service: "standalone".into(),
            environment: None,
            data_dir: "instances/standalone/data".into(),
            standalone_ca_pem: ca.map(str::to_owned),
            cloud_ca_pem: None,
        }
    }

    #[test]
    fn bootstrap_creates_both_instances_only_once() {
        let root = tempfile::tempdir().unwrap();
        let view = bootstrap(root.path());
        assert_eq!(view.app.active_instance_id, "cloud-production");
        assert_eq!(
            view.instances
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cloud-production", "standalone"]
        );
        let standalone = view
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(
            Path::new(&standalone.data_dir).ends_with("client/instances/standalone/data"),
            "{:?}",
            standalone
        );
        assert!(Path::new(&standalone.config_path)
            .ends_with("client/instances/standalone/instance.toml"));
        assert!(Path::new(&view.path).is_file());
        // Bootstrap materializes every entry, not only the active one, so a
        // shell can open a non-active instance without forcing activation.
        for instance in &view.instances {
            assert!(
                Path::new(&instance.config_path).is_file(),
                "{} was not materialized",
                instance.id
            );
        }
        let active = view.active_instance().unwrap();
        assert_eq!(active.id, "cloud-production");

        // An existing document is never overwritten.
        let path = Path::new(&view.path);
        let mut text = fs::read_to_string(path).unwrap();
        text = text.replace("reasoning_visible = false", "reasoning_visible = true");
        fs::write(path, &text).unwrap();
        let again = bootstrap(root.path());
        assert!(again.app.reasoning_visible);
        assert_eq!(fs::read_to_string(path).unwrap(), text);
    }

    #[test]
    fn malformed_document_is_an_error_and_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "version = 1\n[app\n").unwrap();
        let before = fs::read(path).unwrap();
        assert!(read(&document(root.path())).is_err());
        assert!(super::bootstrap(&document(root.path())).is_err());
        assert_eq!(fs::read(path).unwrap(), before);

        fs::write(
            path,
            "version = 1\n[app]\nactive_instance = 'cloud-production'\n[instances]\n",
        )
        .unwrap();
        assert!(read(&document(root.path())).is_err());
    }

    #[test]
    fn editing_one_field_preserves_transport_and_other_instances() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        let mut text = fs::read_to_string(path).unwrap();
        text = text.replace(
            "data_dir = \"instances/cloud-production/data\"",
            "data_dir = \"instances/cloud-production/data\"\n[instances.cloud-production.transport]\nprofile = \"compact\"\n",
        );
        fs::write(path, &text).unwrap();
        let before = fs::read_to_string(path).unwrap();

        let view = save(root.path(), standalone_input(None)).unwrap();
        let after = fs::read_to_string(path).unwrap();
        assert!(after.contains("profile = \"compact\""));
        assert!(after.contains("cloud-production"));
        assert!(after.contains("instances/cloud-production/data"));
        assert_eq!(
            view.instances
                .iter()
                .find(|instance| instance.id == "cloud-production")
                .unwrap()
                .service,
            "whalerein_cloud"
        );
        // The standalone edit did not rewrite the cloud transport block.
        let cloud = after
            .split("[instances.cloud-production]")
            .nth(1)
            .unwrap()
            .split("[instances.standalone]")
            .next()
            .unwrap();
        assert!(cloud.contains("profile = \"compact\""));
        assert!(before.contains("profile = \"compact\""));
    }

    #[test]
    fn unknown_document_and_transport_keys_do_not_block_a_rewrite() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        let mut text = fs::read_to_string(path).unwrap();
        text = text.replace("version = 1", "version = 1\nfuture_root = \"keep\"");
        text = text.replace(
            "data_dir = \"instances/cloud-production/data\"",
            "data_dir = \"instances/cloud-production/data\"\nfuture_instance = 7\n[instances.cloud-production.transport]\nprofile = \"compact\"\nfuture_transport = true",
        );
        fs::write(path, &text).unwrap();

        // A hand-edited key must never make the whole document unreadable, and
        // top-level/per-instance residue survives the rewrite.
        save(root.path(), standalone_input(None)).unwrap();
        let after = fs::read_to_string(path).unwrap();
        assert!(after.contains("future_root = \"keep\""));
        assert!(after.contains("future_instance = 7"));
        assert!(after.contains("profile = \"compact\""));
        assert!(after.contains("future_transport = true"));
        assert!(read(&document(root.path())).is_ok());
    }

    #[test]
    fn invalid_pem_keeps_the_prior_document_and_ca() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        let before = fs::read(path).unwrap();
        let error = save(root.path(), standalone_input(Some("not a certificate"))).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(!root
            .path()
            .join("client/instances/standalone/ca.pem")
            .exists());

        save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let with_ca = fs::read(path).unwrap();
        let error = save(root.path(), standalone_input(Some("not a certificate"))).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert_eq!(fs::read(path).unwrap(), with_ca);
        assert!(root
            .path()
            .join("client/instances/standalone/ca.pem")
            .is_file());
    }

    #[test]
    fn validate_instance_checks_a_candidate_without_touching_the_document() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        let before = fs::read(path).unwrap();

        let view = validate_instance(path, &standalone_input(Some(VALID_PEM))).unwrap();
        assert!(view
            .instances
            .iter()
            .any(|instance| instance.id == "standalone"));
        // Validation never rewrites the document or the already prepared
        // instance TOML written by bootstrap.
        assert_eq!(fs::read(path).unwrap(), before);
        let materialized = root
            .path()
            .join("client/instances/standalone/instance.toml");
        let prepared = fs::read(&materialized).unwrap();
        assert!(!prepared.is_empty());

        let mut invalid = standalone_input(None);
        invalid.id = "../escape".into();
        assert_eq!(
            validate_instance(path, &invalid).unwrap_err().code,
            ErrorCode::InvalidInput
        );
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(fs::read(&materialized).unwrap(), prepared);
    }

    #[test]
    fn valid_pem_is_staged_materialized_and_removable() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let view = save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let standalone = view
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(standalone.has_standalone_ca);
        let ca_path = standalone.standalone_ca_path.as_deref().unwrap();
        assert!(Path::new(ca_path).ends_with("client/instances/standalone/ca.pem"));
        assert_eq!(fs::read_to_string(ca_path).unwrap(), VALID_PEM);
        let materialized = fs::read_to_string(
            root.path()
                .join("client/instances/standalone/instance.toml"),
        )
        .unwrap();
        assert!(materialized.contains("standalone_ca_certificate"));

        // The staged file is gone after commit.
        let leftovers = fs::read_dir(root.path().join("client/instances/standalone"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".ca-"))
            .count();
        assert_eq!(leftovers, 0);

        let removed = remove_ca(&document(root.path()), "standalone").unwrap();
        let standalone_after = removed
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(!standalone_after.has_standalone_ca);
        assert!(!Path::new(ca_path).exists());
        let materialized = fs::read_to_string(
            root.path()
                .join("client/instances/standalone/instance.toml"),
        )
        .unwrap();
        assert!(!materialized.contains("standalone_ca_certificate"));
    }

    #[test]
    fn activation_materializes_before_the_document_and_keeps_old_selection_on_write_failure() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);

        let log: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let writer = |target: &Path, bytes: &[u8]| -> AppResult<()> {
            if target == path {
                let materialized = root
                    .path()
                    .join("client/instances/standalone/instance.toml");
                if !materialized.is_file() {
                    return Err(internal());
                }
                log.borrow_mut().push("document".into());
            }
            Core::write_config_atomically(target, bytes).map_err(|_| internal())
        };
        let view = set_active_with(path, "standalone", &writer).unwrap();
        assert_eq!(view.app.active_instance_id, "standalone");
        assert_eq!(log.borrow().as_slice(), ["document"]);

        let before = fs::read(path).unwrap();
        let failing = |_target: &Path, _bytes: &[u8]| Err::<(), _>(internal());
        let error = set_active_with(path, "cloud-production", &failing).unwrap_err();
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(
            read(&document(root.path())).unwrap().app.active_instance_id,
            "standalone"
        );
    }

    #[test]
    fn activation_rejects_unknown_and_invalid_targets() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        assert_eq!(
            set_active(&document(root.path()), "missing")
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            set_active(&document(root.path()), "Bad Id")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
        assert_eq!(
            save_instance(
                &document(root.path()),
                InstanceInput {
                    id: "cloud-production".into(),
                    service: "whalerein_cloud".into(),
                    environment: None,
                    data_dir: "instances/cloud-production/data".into(),
                    standalone_ca_pem: None,
                    cloud_ca_pem: None,
                },
            )
            .unwrap_err()
            .code,
            ErrorCode::InvalidInput
        );
    }

    fn local_input(ca: Option<&str>, environment: &str) -> InstanceInput {
        InstanceInput {
            id: "cloud-local".into(),
            service: "whalerein_cloud".into(),
            environment: Some(environment.into()),
            data_dir: "instances/cloud-local/data".into(),
            standalone_ca_pem: None,
            cloud_ca_pem: ca.map(str::to_owned),
        }
    }

    #[test]
    fn local_cloud_ca_is_validated_materialized_and_removable() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());

        // A non-PEM bundle never becomes a local instance.
        let invalid = save(root.path(), local_input(Some("not a certificate"), "local"));
        assert_eq!(invalid.unwrap_err().code, ErrorCode::InvalidInput);

        let view = save(root.path(), local_input(Some(VALID_PEM), "local")).unwrap();
        let local = view
            .instances
            .iter()
            .find(|instance| instance.id == "cloud-local")
            .unwrap();
        assert!(local.has_cloud_ca);
        assert!(local
            .cloud_ca_path
            .as_deref()
            .is_some_and(|path| Path::new(path).is_file()));
        let materialized = fs::read_to_string(
            instance_directory(&root.path().join("client"), "cloud-local").join("instance.toml"),
        )
        .unwrap();
        assert!(materialized.contains("cloud_ca_certificate = \"cloud-ca.pem\""));

        // The override is restricted to the local environment and to Cloud.
        assert_eq!(
            save(root.path(), local_input(Some(VALID_PEM), "staging"))
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );

        let cleared = remove_cloud_ca(&document(root.path()), "cloud-local").unwrap();
        assert!(!cleared
            .instances
            .iter()
            .any(|instance| instance.id == "cloud-local"));
        assert!(!root
            .path()
            .join("client/instances/cloud-local/cloud-ca.pem")
            .exists());
    }

    #[test]
    fn legacy_state_is_never_read_or_mutated() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("preferences.json");
        fs::write(&legacy, br#"{"paired":true}"#).unwrap();
        fs::create_dir(root.path().join("core")).unwrap();
        fs::write(root.path().join("core/identity"), b"legacy").unwrap();

        bootstrap(root.path());
        save(root.path(), standalone_input(None)).unwrap();
        set_active(&document(root.path()), "standalone").unwrap();

        assert_eq!(fs::read(&legacy).unwrap(), br#"{"paired":true}"#);
        assert_eq!(
            fs::read(root.path().join("core/identity")).unwrap(),
            b"legacy"
        );
        assert!(!root.path().join("core/config.json").exists());
    }

    #[test]
    fn reasoning_visibility_edits_only_the_app_flag() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let path = Path::new(&document_path);
        save(root.path(), standalone_input(None)).unwrap();
        let before = fs::read_to_string(path).unwrap();
        let view = set_reasoning_visible(&document(root.path()), true).unwrap();
        assert!(view.app.reasoning_visible);
        let after = fs::read_to_string(path).unwrap();
        assert!(after.contains("reasoning_visible = true"));
        assert!(after.contains("instances/standalone/data"));
        assert_ne!(before, after);
        assert_eq!(
            remove_instance(&document(root.path()), "cloud-production")
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
    }

    #[test]
    fn running_delivery_defaults_to_queue_and_validates_values() {
        let root = tempfile::tempdir().unwrap();
        let view = bootstrap(root.path());
        assert_eq!(view.app.default_running_delivery, "queue");

        let path = document(root.path());
        let updated = set_default_running_delivery(&path, "steer").unwrap();
        assert_eq!(updated.app.default_running_delivery, "steer");
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("default_running_delivery = \"steer\""));
        assert_eq!(
            set_default_running_delivery(&path, "broadcast")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
        assert_eq!(read(&path).unwrap().app.default_running_delivery, "steer");
    }

    #[test]
    fn absolute_document_path_and_relative_references_resolve_consistently() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let view = read(&document(root.path())).unwrap();
        assert!(Path::new(&view.path).is_absolute());
        assert!(view
            .instances
            .iter()
            .all(|instance| Path::new(&instance.data_dir).is_absolute()));
    }

    #[test]
    fn missing_document_read_reports_not_found() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            read(&document(root.path())).unwrap_err().code,
            ErrorCode::NotFound
        );
    }

    #[test]
    fn bootstrap_preserves_control_plane_when_active_instance_data_dir_is_corrupt() {
        let root = tempfile::tempdir().unwrap();
        let initial = bootstrap(root.path());
        let active_data_dir = PathBuf::from(&initial.active_instance().unwrap().data_dir);
        fs::create_dir_all(&active_data_dir).unwrap();
        // Polluting Core's exclusive data_dir causes Instance::manifest() validation
        // to fail during materialize(), but bootstrap() must still return the valid
        // control-plane document so the user can switch to a healthy environment.
        fs::write(active_data_dir.join("preferences.json"), b"{}").unwrap();

        let recovered = super::bootstrap(&document(root.path())).unwrap();
        assert_eq!(recovered.app.active_instance_id, "cloud-production");
        assert_eq!(
            recovered
                .instances
                .iter()
                .map(|instance| instance.id.as_str())
                .collect::<Vec<_>>(),
            vec!["cloud-production", "standalone"]
        );

        // Switching away to a healthy instance still succeeds.
        let switched = set_active(&document(root.path()), "standalone").unwrap();
        assert_eq!(switched.app.active_instance_id, "standalone");

        // Switching back into the corrupt instance is still rejected.
        assert_eq!(
            set_active(&document(root.path()), "cloud-production")
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn prepare_instance_materializes_one_entry_without_activating_it() {
        let root = tempfile::tempdir().unwrap();
        let document_path = document(root.path());
        let initial = bootstrap(root.path());
        assert_eq!(initial.app.active_instance_id, "cloud-production");
        // Remove a materialized file to prove preparation writes it back.
        let standalone = initial
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        let path = Path::new(&standalone.config_path);
        fs::remove_file(path).unwrap();
        assert!(!path.exists());

        let before = fs::read(&document_path).unwrap();
        let view = prepare_instance(&document_path, "standalone").unwrap();
        assert_eq!(view.app.active_instance_id, "cloud-production");
        assert!(path.is_file());
        // Idempotent: a second call and the document itself stay unchanged.
        prepare_instance(&document_path, "standalone").unwrap();
        assert_eq!(fs::read(&document_path).unwrap(), before);
        assert_eq!(
            prepare_instance(&document_path, "missing")
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            prepare_instance(&document_path, "Bad Id").unwrap_err().code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn one_corrupt_instance_never_blocks_the_others_materialization() {
        let root = tempfile::tempdir().unwrap();
        let initial = bootstrap(root.path());
        // Pollute the active Cloud data directory so its materialization fails,
        // leaving the Standalone entry to materialize independently.
        let active_data_dir = PathBuf::from(&initial.active_instance().unwrap().data_dir);
        fs::create_dir_all(&active_data_dir).unwrap();
        fs::write(active_data_dir.join("preferences.json"), b"{}").unwrap();

        let recovered = super::bootstrap(&document(root.path())).unwrap();
        let standalone = recovered
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(Path::new(&standalone.config_path).is_file());
    }

    #[test]
    fn standalone_ca_rejects_garbage_and_oversized_bundles() {
        let root = tempfile::tempdir().unwrap();
        let document_path = document(root.path());
        bootstrap(root.path());
        let before = fs::read(&document_path).unwrap();
        for rejected in [
            // Not PEM at all.
            "not a certificate",
            // PEM framing with a payload that is not a certificate.
            "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n",
            // PEM framing with an empty payload.
            "-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n",
        ] {
            assert_eq!(
                save(root.path(), standalone_input(Some(rejected)))
                    .unwrap_err()
                    .code,
                ErrorCode::InvalidInput,
                "accepted invalid CA {rejected:?}"
            );
        }
        assert_eq!(fs::read(&document_path).unwrap(), before);
        assert!(!root
            .path()
            .join("client/instances/standalone/ca.pem")
            .exists());

        // A real certificate at the exact size bound is accepted; one byte more
        // is refused before any write.
        let mut boundary = VALID_PEM.to_owned();
        while boundary.len() + VALID_PEM.len() <= MAX_STANDALONE_CA_BYTES {
            boundary.push_str(VALID_PEM);
        }
        while boundary.len() < MAX_STANDALONE_CA_BYTES {
            boundary.push('\n');
        }
        assert_eq!(boundary.len(), MAX_STANDALONE_CA_BYTES);
        save(root.path(), standalone_input(Some(boundary.as_str()))).unwrap();
        let mut oversized = boundary;
        oversized.push('\n');
        assert_eq!(
            save(root.path(), standalone_input(Some(oversized.as_str())))
                .unwrap_err()
                .code,
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn standalone_ca_is_consumed_only_by_the_standalone_instance() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let view = save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let standalone = view
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(standalone.has_standalone_ca);
        let cloud = view
            .instances
            .iter()
            .find(|instance| instance.id == "cloud-production")
            .unwrap();
        assert!(!cloud.has_standalone_ca);
        assert!(cloud.standalone_ca_path.is_none());
        assert!(!cloud.has_cloud_ca);
        // Cloud's materialized Core TOML never references the Standalone bundle.
        let cloud_toml = fs::read_to_string(&cloud.config_path).unwrap();
        assert!(!cloud_toml.contains("ca.pem"));
        assert!(!cloud_toml.contains("standalone_ca_certificate"));
        // Removing the Standalone bundle leaves Cloud untouched.
        let removed = remove_ca(&document(root.path()), "standalone").unwrap();
        let cloud_after = removed
            .instances
            .iter()
            .find(|instance| instance.id == "cloud-production")
            .unwrap();
        assert_eq!(cloud_after.config_path, cloud.config_path);
        assert_eq!(
            fs::read_to_string(&cloud_after.config_path).unwrap(),
            cloud_toml
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_document_commit_keeps_the_previous_ca_and_materialized_toml() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let base = document_path.parent().unwrap().to_path_buf();
        let ca_path = base.join("instances/standalone/ca.pem");
        let instance_toml = base.join("instances/standalone/instance.toml");

        // A complete first generation: instance with the fixture CA.
        let first = save(
            root.path(),
            InstanceInput {
                id: "standalone".into(),
                service: "standalone".into(),
                environment: None,
                data_dir: "instances/standalone/data".into(),
                standalone_ca_pem: Some(VALID_PEM.to_owned()),
                cloud_ca_pem: None,
            },
        )
        .unwrap();
        assert!(first
            .instances
            .iter()
            .any(|i| i.id == "standalone" && i.has_standalone_ca));
        let previous_ca = fs::read(&ca_path).unwrap();
        let previous_toml = fs::read_to_string(&instance_toml).unwrap();
        let previous_document = fs::read_to_string(&document_path).unwrap();

        // A second generation changes the CA and data_dir, but the document
        // directory is read-only, so the final app-document commit fails.
        let second_pem = rcgen::generate_simple_self_signed(vec!["access.example.test".into()])
            .unwrap()
            .cert
            .pem();
        assert_ne!(second_pem.as_bytes(), previous_ca.as_slice());
        let _restore = RestorePerms(base.clone());
        fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();

        let error = save(
            root.path(),
            InstanceInput {
                id: "standalone".into(),
                service: "standalone".into(),
                environment: None,
                data_dir: "instances/standalone/data2".into(),
                standalone_ca_pem: Some(second_pem),
                cloud_ca_pem: None,
            },
        )
        .expect_err("the app-document commit must fail in a read-only directory");
        drop(_restore);
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            fs::read_to_string(&document_path).unwrap(),
            previous_document,
            "the app document is the commit point and must keep the previous generation"
        );
        assert_eq!(
            fs::read(&ca_path).unwrap(),
            previous_ca,
            "a failed commit must not leave a new trust bundle installed"
        );
        assert_eq!(
            fs::read_to_string(&instance_toml).unwrap(),
            previous_toml,
            "a failed commit must not leave a new materialized instance TOML installed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_remove_ca_commit_keeps_the_ca_bundle_and_instance_toml() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let base = document_path.parent().unwrap().to_path_buf();
        let instance_toml = base.join("instances/standalone/instance.toml");
        let ca_path = base.join("instances/standalone/ca.pem");
        save(
            root.path(),
            InstanceInput {
                id: "standalone".into(),
                service: "standalone".into(),
                environment: None,
                data_dir: "instances/standalone/data".into(),
                standalone_ca_pem: Some(VALID_PEM.to_owned()),
                cloud_ca_pem: None,
            },
        )
        .unwrap();
        let previous_document = fs::read_to_string(&document_path).unwrap();
        let previous_toml = fs::read_to_string(&instance_toml).unwrap();
        let previous_ca = fs::read(&ca_path).unwrap();
        assert!(previous_toml.contains("ca.pem"));

        let _restore = RestorePerms(base.clone());
        fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();
        let error = remove_ca(&document_path, "standalone")
            .expect_err("the app-document commit must fail in a read-only directory");
        drop(_restore);
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            fs::read_to_string(&document_path).unwrap(),
            previous_document,
            "the app document is the commit point and must keep the CA reference"
        );
        assert_eq!(
            fs::read_to_string(&instance_toml).unwrap(),
            previous_toml,
            "a failed remove-CA commit must keep the previous materialized TOML"
        );
        assert_eq!(
            fs::read(&ca_path).unwrap(),
            previous_ca,
            "a failed remove-CA commit must not delete or replace the bundle"
        );
    }

    #[test]
    fn malformed_or_duplicate_document_is_rejected_without_falling_back() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let path = document(root.path());
        let valid = fs::read_to_string(&path).unwrap();

        for (label, content) in [
            ("duplicate root key", format!("{valid}\nversion = 1\n")),
            (
                "duplicate instance table",
                format!("{valid}\n[instances.standalone]\nversion = 1\nservice = \"standalone\"\ndata_dir = \"instances/standalone/data\"\n"),
            ),
            ("empty file", String::new()),
            ("truncated document", format!("{valid}\n[[[")),
            ("wrong version", valid.replace("version = 1", "version = 2")),
        ] {
            fs::write(&path, &content).unwrap();
            let before = fs::read(&path).unwrap();
            let read_error = read(&path);
            assert_eq!(
                read_error.as_ref().err().map(|error| error.code),
                Some(ErrorCode::InvalidInput),
                "{label} must be an invalid-input error, not a default fallback"
            );
            let bootstrap_error = super::bootstrap(&path);
            assert_eq!(
                bootstrap_error.as_ref().err().map(|error| error.code),
                Some(ErrorCode::InvalidInput),
                "{label} must not be repaired into defaults"
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                before,
                "{label} must be left untouched by a failed load and bootstrap"
            );
        }

        // Restoring a valid document recovers without data loss.
        fs::write(&path, &valid).unwrap();
        assert_eq!(read(&path).unwrap().version, APP_DOCUMENT_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_document_is_an_error_and_never_a_default() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600));
            }
        }

        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let path = document(root.path());
        let valid = fs::read(&path).unwrap();
        let _restore = RestorePerms(path.clone());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        for error in [
            read(&path).unwrap_err(),
            super::bootstrap(&path).unwrap_err(),
        ] {
            assert_eq!(
                error.code,
                ErrorCode::Internal,
                "an unreadable document must not silently become defaults"
            );
        }
        assert_eq!(fs::read(&path).unwrap_or_default(), Vec::<u8>::new());
        drop(_restore);
        assert_eq!(fs::read(&path).unwrap(), valid);
        assert_eq!(read(&path).unwrap().version, APP_DOCUMENT_VERSION);
    }
    fn new_ca_pem(host: &str) -> String {
        rcgen::generate_simple_self_signed(vec![host.to_string()])
            .unwrap()
            .cert
            .pem()
    }

    fn standalone_ca_path(root: &Path) -> PathBuf {
        document(root)
            .parent()
            .unwrap()
            .join("instances/standalone/ca.pem")
    }

    fn standalone_toml_path(root: &Path) -> PathBuf {
        document(root)
            .parent()
            .unwrap()
            .join("instances/standalone/instance.toml")
    }

    #[test]
    fn post_rename_ca_write_error_restores_the_previous_bundle() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let document_path = document(root.path());
        let previous_document = fs::read_to_string(&document_path).unwrap();
        let previous_ca = fs::read(standalone_ca_path(root.path())).unwrap();
        let replacement = new_ca_pem("replacement.example.test");
        assert_ne!(replacement.as_bytes(), previous_ca.as_slice());

        // The CA atomic write reports a post-rename (directory-fsync) failure.
        crate::configuration::writer::FAULT.set(3);
        let error = save(root.path(), standalone_input(Some(&replacement)))
            .expect_err("the faulted CA write must surface an error");
        crate::configuration::writer::FAULT.set(0);

        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            fs::read_to_string(&document_path).unwrap(),
            previous_document,
            "the document commit never ran, so app.toml stays on the previous generation"
        );
        assert_eq!(
            fs::read(standalone_ca_path(root.path())).unwrap(),
            previous_ca,
            "a post-rename CA write failure must not leave the new trust bundle installed"
        );
    }

    #[test]
    fn post_rename_document_error_keeps_the_new_materialized_toml() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let toml_path = standalone_toml_path(root.path());
        let previous_toml = fs::read_to_string(&toml_path).unwrap();

        // The document record moves ahead of the materialized TOML (hand edit),
        // so a successful materialization is observable.
        let text = fs::read_to_string(&document_path).unwrap();
        fs::write(
            &document_path,
            text.replace(
                "data_dir = \"instances/standalone/data\"",
                "data_dir = \"instances/standalone/data2\"",
            ),
        )
        .unwrap();

        // Simulate the writer's post-rename failure: the intended bytes land and
        // the error is reported anyway.
        let writer = |target: &Path, bytes: &[u8]| -> AppResult<()> {
            fs::write(target, bytes).map_err(|_| internal())?;
            Err(internal())
        };
        let error = set_active_with(&document_path, "standalone", &writer)
            .expect_err("the post-rename error must surface");
        assert_eq!(error.code, ErrorCode::Internal);

        let committed = fs::read_to_string(&document_path).unwrap();
        assert!(committed.contains("active_instance = \"standalone\""));
        let materialized = fs::read_to_string(&toml_path).unwrap();
        assert_ne!(
            materialized, previous_toml,
            "materialization must not be rolled back over the committed document"
        );
        assert!(
            materialized.contains("data2"),
            "the materialized TOML must describe the committed record: {materialized}"
        );
    }

    #[test]
    fn post_rename_document_error_still_finishes_remove_cloud_ca() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        save(root.path(), local_input(Some(VALID_PEM), "local")).unwrap();
        let ca_path = document(root.path())
            .parent()
            .unwrap()
            .join("instances/cloud-local/cloud-ca.pem");
        assert!(ca_path.is_file());

        crate::configuration::writer::FAULT.set(3);
        let error = remove_cloud_ca(&document(root.path()), "cloud-local")
            .expect_err("the faulted commit must surface an error");
        crate::configuration::writer::FAULT.set(0);

        assert_eq!(error.code, ErrorCode::Internal);
        let view = read(&document(root.path())).unwrap();
        assert!(
            !view
                .instances
                .iter()
                .any(|instance| instance.id == "cloud-local"),
            "the document rename landed; the applied removal must stay visible"
        );
        assert!(
            !ca_path.exists(),
            "a post-commit bundle cleanup is best effort and still applied on a reported error"
        );
    }

    #[test]
    fn remove_ca_materialize_error_restores_the_previous_generation() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let document_path = document(root.path());
        let toml_path = standalone_toml_path(root.path());
        let ca_path = standalone_ca_path(root.path());
        let previous_document = fs::read_to_string(&document_path).unwrap();
        let previous_toml = fs::read_to_string(&toml_path).unwrap();
        let previous_ca = fs::read(&ca_path).unwrap();

        // The materialized TOML write reports a post-rename error before the
        // document commit is attempted.
        crate::configuration::writer::FAULT.set(3);
        let error = remove_ca(&document_path, "standalone")
            .expect_err("the faulted materialization must surface an error");
        crate::configuration::writer::FAULT.set(0);

        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            fs::read_to_string(&document_path).unwrap(),
            previous_document
        );
        assert_eq!(fs::read_to_string(&toml_path).unwrap(), previous_toml);
        assert_eq!(fs::read(&ca_path).unwrap(), previous_ca);
    }

    #[test]
    fn remove_ca_post_commit_cleanup_is_best_effort() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        save(root.path(), standalone_input(Some(VALID_PEM))).unwrap();
        let ca_path = standalone_ca_path(root.path());
        // Deterministically make the bundle deletion fail after the commit.
        fs::remove_file(&ca_path).unwrap();
        fs::create_dir(&ca_path).unwrap();
        fs::write(ca_path.join("occupied"), b"not a file").unwrap();

        let view = remove_ca(&document(root.path()), "standalone")
            .expect("a failed post-commit cleanup must not be reported as a failed removal");
        let standalone = view
            .instances
            .iter()
            .find(|instance| instance.id == "standalone")
            .unwrap();
        assert!(!standalone.has_standalone_ca);
    }

    #[cfg(unix)]
    #[test]
    fn failed_new_file_rollback_removes_files_that_did_not_exist() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let base = document_path.parent().unwrap().to_path_buf();
        let ca_path = standalone_ca_path(root.path());
        let toml_path = standalone_toml_path(root.path());
        assert!(!ca_path.exists());
        let previous_toml = fs::read_to_string(&toml_path).unwrap();
        let previous_document = fs::read_to_string(&document_path).unwrap();

        let _restore = RestorePerms(base.clone());
        fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();
        let error = save(root.path(), standalone_input(Some(VALID_PEM)))
            .expect_err("the app-document commit must fail in a read-only directory");
        drop(_restore);

        assert_eq!(error.code, ErrorCode::Internal);
        assert!(
            !ca_path.exists(),
            "a rollback must remove a bundle that did not exist before the save"
        );
        assert_eq!(
            fs::read_to_string(&toml_path).unwrap(),
            previous_toml,
            "a rollback must restore the previous materialized TOML"
        );
        assert_eq!(
            fs::read_to_string(&document_path).unwrap(),
            previous_document
        );
    }

    #[test]
    fn set_active_rollback_restores_the_previous_materialized_toml() {
        let root = tempfile::tempdir().unwrap();
        bootstrap(root.path());
        let document_path = document(root.path());
        let toml_path = standalone_toml_path(root.path());
        let previous_toml = fs::read_to_string(&toml_path).unwrap();
        let text = fs::read_to_string(&document_path).unwrap();
        fs::write(
            &document_path,
            text.replace(
                "data_dir = \"instances/standalone/data\"",
                "data_dir = \"instances/standalone/data2\"",
            ),
        )
        .unwrap();

        let failing = |_target: &Path, _bytes: &[u8]| -> AppResult<()> { Err(internal()) };
        let error = set_active_with(&document_path, "standalone", &failing)
            .expect_err("the document write failure must surface");
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(
            fs::read_to_string(&toml_path).unwrap(),
            previous_toml,
            "a failed (never-renamed) commit must restore the previous materialized TOML"
        );
    }
}
