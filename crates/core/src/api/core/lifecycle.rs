//! Constructors, configuration, caches, diagnostics and local drafts.

use super::*;

impl Core {
    /// Open one platform-selected TOML configuration and validate existing state offline.
    pub fn open(config_path: &Path, secrets: Arc<dyn SecretStore>) -> CoreResult<Self> {
        Self::open_instance(config_path, secrets, Arc::default(), None)
    }

    /// Open one configuration with platform anchors supplied as data.
    ///
    /// A client that must extract its platform store (Android) passes the
    /// anchors here instead of mutating a process-global certificate path.
    pub fn open_with_platform_roots(
        config_path: &Path,
        secrets: Arc<dyn SecretStore>,
        platform_roots: Option<Vec<u8>>,
    ) -> CoreResult<Self> {
        Self::open_instance(config_path, secrets, Arc::default(), platform_roots)
    }

    /// Open a client with an instance-local receiver, including configuration diagnostics.
    pub fn open_with_diagnostic_sink(
        config_path: &Path,
        secrets: Arc<dyn SecretStore>,
        sink: Arc<dyn DiagnosticSink>,
    ) -> CoreResult<Self> {
        Self::open_with_diagnostics(config_path, secrets, DiagnosticContext::new(sink))
    }

    /// Open a client with a trace reserved before configuration is loaded.
    pub fn open_with_diagnostics(
        config_path: &Path,
        secrets: Arc<dyn SecretStore>,
        diagnostics: DiagnosticContext,
    ) -> CoreResult<Self> {
        Self::open_instance(config_path, secrets, diagnostics.0, None)
    }

    /// As [`Core::open_with_diagnostics`], with platform anchors as data.
    pub fn open_with_diagnostics_and_platform_roots(
        config_path: &Path,
        secrets: Arc<dyn SecretStore>,
        diagnostics: DiagnosticContext,
        platform_roots: Option<Vec<u8>>,
    ) -> CoreResult<Self> {
        Self::open_instance(config_path, secrets, diagnostics.0, platform_roots)
    }

    fn open_instance(
        config_path: &Path,
        secrets: Arc<dyn SecretStore>,
        diagnostics: Arc<Diagnostics>,
        platform_roots: Option<Vec<u8>>,
    ) -> CoreResult<Self> {
        let loaded = Instance::open(config_path).and_then(|instance| {
            let data_dir = instance.runtime_dir();
            let policy = crate::api::config::transport_policy_for(instance.configuration.service);
            let config = ConfigStore::for_instance_with_policy(&data_dir, policy)
                .load()
                .map_err(|error| {
                    CoreError::Config(format!(
                        "{}: {error}; choose a fresh data_dir",
                        instance.root.display()
                    ))
                })?;
            Ok((instance, data_dir, config))
        });
        diagnostics.record(match &loaded {
            Ok(_) => DiagnosticKind::ConfigurationLoaded,
            Err(error) => DiagnosticKind::ConfigurationFailed { code: error.code() },
        });
        let (instance, data_dir, config) = loaded?;
        let instance = Arc::new(instance);
        let secrets = Arc::new(InstanceSecrets {
            instance: instance.clone(),
            backend: secrets,
        });
        Ok(Self::from_parts(
            CoreOptions { data_dir, secrets },
            config,
            Some(instance),
            diagnostics,
            platform_roots,
        ))
    }

    /// Create or replace a validated configuration using the shared typed contract.
    pub fn write_config(config_path: &Path, config: &ClientConfig) -> CoreResult<()> {
        Instance::write(config_path, config)
    }

    /// Initialize a configuration without overwriting a concurrently created file.
    pub fn create_config(config_path: &Path, config: &ClientConfig) -> CoreResult<bool> {
        Instance::create(config_path, config)
    }

    /// Validate one configuration with the same rules as [`Core::open`].
    ///
    /// Shared by the CLI file-opening path and typed bindings that keep their
    /// own authoritative document. Nothing is written and no instance state is
    /// created.
    pub fn validate_client_config(config_path: &Path, config: &ClientConfig) -> CoreResult<()> {
        Instance::validate(config_path, config)
    }

    /// Durable atomic replacement for a configuration document.
    ///
    /// Uses Core's shared configuration writer (temporary file in the target
    /// directory, fsync, rename, directory fsync). The previous complete
    /// document survives any failure before the rename.
    pub fn write_config_atomically(path: &Path, bytes: &[u8]) -> CoreResult<()> {
        let selected = std::path::absolute(path)
            .map_err(|_| CoreError::Config("configuration path could not be resolved".into()))?;
        crate::configuration::writer::write_atomically(&selected, bytes).map_err(|_| {
            CoreError::Config(format!(
                "{}: could not write the configuration atomically",
                selected.display()
            ))
        })
    }

    pub fn client_config(&self) -> &ClientConfig {
        &self
            .instance
            .as_ref()
            .expect("selected client instance")
            .configuration
    }

    pub fn config_path(&self) -> &Path {
        &self
            .instance
            .as_ref()
            .expect("selected client instance")
            .config_path
    }

    pub fn configured_data_dir(&self) -> &Path {
        &self
            .instance
            .as_ref()
            .expect("selected client instance")
            .root
    }

    pub fn service_label(&self) -> &str {
        self.instance
            .as_ref()
            .and_then(|instance| instance.cloud.as_ref())
            .and_then(|cloud| cloud.definition.label.as_deref())
            .unwrap_or("Standalone")
    }

    pub fn instance_id(&self) -> CoreResult<Option<String>> {
        match &self.instance {
            Some(instance) => Ok(instance.manifest()?.map(|manifest| manifest.id)),
            None => Ok(None),
        }
    }

    pub(crate) fn ensure_instance_state(&self) -> CoreResult<()> {
        if let Some(instance) = &self.instance {
            instance.prepare_runtime()?;
        }
        Ok(())
    }

    /// Platform anchors supplied as data, when the client extracted them.
    pub(super) fn platform_roots(&self) -> Option<Vec<u8>> {
        self.platform_roots
            .as_ref()
            .map(|roots| roots.as_ref().clone())
    }

    pub(crate) fn ca_pem(&self) -> Option<Vec<u8>> {
        match &self.instance {
            Some(instance) => instance.ca_pem.clone(),
            #[cfg(test)]
            None => crate::api::config::ca_pem_from_env(),
            #[cfg(not(test))]
            None => None,
        }
    }

    pub(super) fn ws_override(&self) -> Option<String> {
        #[cfg(test)]
        {
            self.instance
                .is_none()
                .then(crate::api::config::ws_url_from_env)
                .flatten()
        }
        #[cfg(not(test))]
        None
    }

    pub(super) fn from_parts(
        options: CoreOptions,
        config: Option<PersistedConfig>,
        instance: Option<Arc<Instance>>,
        diagnostics: Arc<Diagnostics>,
        platform_roots: Option<Vec<u8>>,
    ) -> Self {
        let runtime = Arc::new(Runtime::new());
        if let Some(instance) = &instance {
            runtime.set_transport_budget(instance.transport);
        }
        Self {
            options,
            config: Arc::new(RwLock::new(config)),
            runtime,
            diagnostics,
            diagnostic_capture: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            fail_diagnostic_capture: Arc::new(AtomicBool::new(false)),
            identity: Arc::new(Mutex::new(None)),
            identity_init: Arc::new(Mutex::new(())),
            cache: Arc::new(Mutex::new(None)),
            attachment_cache_dir: None,
            watch_active: Arc::new(AtomicBool::new(false)),
            connections: Arc::new(crate::connection::HostConnections::new()),
            attachments: Arc::new(crate::attachments::Downloads::new()),
            source_catalogs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            authority_deliveries: Arc::new(Mutex::new(std::collections::HashMap::new())),
            authority_renewals: Arc::new(Mutex::new(std::collections::HashSet::new())),
            #[cfg(test)]
            authority_renewal_spawns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            authority_delivery_locks: Arc::new(Mutex::new(std::collections::HashMap::new())),
            instance,
            platform_roots: platform_roots.map(Arc::new),
            http_pool: Arc::new(Mutex::new(None)),
            tls_configs: Arc::new(Mutex::new(std::collections::HashMap::new())),
            #[cfg(test)]
            http_pool_builds: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            regional_renewal_lock: Arc::new(tokio::sync::Mutex::new(())),
            regional_renewal_in_flight: Arc::new(AtomicBool::new(false)),
            node_probe: Arc::new(super::NodeProbeState::new()),
            #[cfg(all(test, unix))]
            fail_waiting_marker: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            legacy_http_queries: Arc::new(AtomicBool::new(true)),
            #[cfg(test)]
            directory_timeout: Arc::new(Mutex::new(None)),
        }
    }

    /// Allocate a non-secret command identity before starting a control.
    pub fn new_command_id() -> String {
        crate::util::random_id(16)
    }

    #[cfg(test)]
    pub(crate) fn set_directory_timeout(&self, timeout: Duration) {
        *self.directory_timeout.lock().unwrap() = Some(timeout);
    }

    /// Ephemeral operation ID shared with Access and host logs.
    pub fn diagnostic_id(&self) -> &str {
        self.diagnostics.trace_id()
    }

    /// Persist only bounded diagnostic metadata, never the error message.
    pub fn save_failure(&self, code: &str) -> CoreResult<()> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Ok(());
        }
        self.diagnostics
            .save_failure(&self.options.data_dir, code)
            .inspect_err(|_| {
                self.diagnostics
                    .record(DiagnosticKind::DiagnosticSaveFailed)
            })
    }

    /// Remove the previous failure record without contacting Access or DSH.
    pub fn clear_diagnostics(&self) -> CoreResult<()> {
        match std::fs::remove_file(
            self.options
                .data_dir
                .join(diagnostics::journal::FAILURE_FILE),
        ) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(CoreError::Internal(
                    "diagnostic file could not be removed".into(),
                ))
            }
        }
        // Clearing retained failure history is an explicit state change: the
        // next preview captures fresh facts instead of showing removed data.
        *self
            .diagnostic_capture
            .lock()
            .expect("diagnostic capture lock") = None;
        Ok(())
    }

    pub fn data_dir(&self) -> &Path {
        &self.options.data_dir
    }

    #[cfg(test)]
    pub(crate) fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub fn is_paired(&self) -> bool {
        self.config.read().expect("config lock").is_some()
    }

    /// Local enforcement evidence. This check does not contact Cloud or Access.
    ///
    /// A `pending:` marker is a durable observation that service admission was
    /// denied or that an explicit revoke has begun; it is surfaced as
    /// `revocation_pending` and never as a completed local revocation.
    pub fn local_revocation_state(&self) -> CoreResult<Option<&'static str>> {
        if !self.options.data_dir.is_dir() {
            return Ok(None);
        }
        if let Some(state) = self.local_cloud_revocation_state()? {
            return Ok(Some(state));
        }
        match revoked_commands::marker(&self.options.data_dir)? {
            Some(marker) if marker.starts_with("confirmed:") => Ok(Some("revoked")),
            Some(marker) if marker.starts_with("pending:") => Ok(Some("revocation_pending")),
            _ => Ok(None),
        }
    }

    pub fn access_address(&self) -> Option<String> {
        self.config
            .read()
            .expect("config lock")
            .as_ref()
            .map(|config| config.access_url.clone())
    }

    pub fn metrics(&self) -> Vec<crate::diagnostics::MetricSample> {
        self.runtime.metrics()
    }

    pub(crate) fn transport_budget(&self) -> crate::access::transport::TransportBudget {
        self.runtime.transport_budget()
    }

    /// Resolve one live event to its complete verified ciphertext. A reference
    /// is fetched from the Access HTTPS directory with the current Device
    /// bearer; inline events pass through unchanged.
    pub(crate) async fn resolve_event_envelope(
        &self,
        envelope: &whalerein_proto::EventEnvelope,
        class: crate::access::DeliveryClass,
    ) -> CoreResult<whalerein_proto::EventEnvelope> {
        // Standalone live frames carry their ciphertext inline. Cloud delivery
        // still resolves the active regional authorization.
        if matches!(class, crate::access::DeliveryClass::Live)
            && self
                .instance
                .as_ref()
                .is_some_and(|instance| instance.cloud.is_none())
        {
            crate::access::transport::validate_live_event_representation(envelope)?;
            return Ok(envelope.clone());
        }
        let access = self.access_client().await?;
        // A referenced control event must fit the local control-envelope
        // budget; refuse a larger declaration before any fetch.
        let max_ciphertext_bytes = self.transport_budget().envelope_bytes;
        crate::access::transport::resolve_event_envelope(&access, envelope, max_ciphertext_bytes)
            .await
            .map_err(CoreError::from)
    }

    pub(crate) fn current_config(&self) -> Option<PersistedConfig> {
        self.config.read().expect("config lock").clone()
    }

    /// The configured Cloud environment this instance was opened for.
    ///
    /// Read by the projection layer so the shell dispatches the payload-free
    /// Cloud sign-in action instead of hard-coding `"production"`. A
    /// Standalone or headless instance reports `None`.
    pub(crate) fn cloud_environment(&self) -> Option<String> {
        self.instance
            .as_ref()?
            .cloud
            .as_ref()
            .map(|cloud| cloud.environment.clone())
    }

    /// The transport-security policy selected by this instance authority.
    ///
    /// Every URL entry point (persisted profile, invitation, WebSocket
    /// derivation) reads it from here so a Standalone instance cannot be
    /// validated with the Cloud rule and vice versa.
    pub(crate) fn transport_policy(&self) -> whalerein_endpoint::TransportSecurityPolicy {
        self.instance
            .as_ref()
            .map(|instance| {
                crate::api::config::transport_policy_for(instance.configuration.service)
            })
            .unwrap_or(whalerein_endpoint::TransportSecurityPolicy::StrictHttps)
    }

    /// Validate one profile with the policy of this instance authority.
    pub(crate) fn validate_transport_profile(&self, config: &PersistedConfig) -> CoreResult<()> {
        config.validate_with_policy(self.transport_policy())
    }

    pub(crate) fn require_config(&self) -> CoreResult<PersistedConfig> {
        self.current_config().ok_or(CoreError::NotPaired)
    }

    pub(super) fn config_store(&self) -> ConfigStore {
        #[cfg(test)]
        if self.instance.is_none() {
            return ConfigStore::new_with_policy(&self.options.data_dir, self.transport_policy());
        }
        ConfigStore::for_instance_with_policy(&self.options.data_dir, self.transport_policy())
    }

    pub(crate) fn cache(&self) -> CoreResult<Arc<Cache>> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Err(CoreError::NotPaired);
        }
        #[cfg(any(unix, windows))]
        {
            let (state, warning) =
                revoked_commands::marker_with_retention_warning(&self.options.data_dir)?;
            if let Some(error) = Self::admission_revocation_error(state.as_deref(), warning) {
                #[cfg(windows)]
                if let Some(cache) = self.cache.lock().expect("cache lock").take() {
                    cache.release_for_revocation()?;
                }
                return Err(error);
            }
        }
        let config = self.require_config()?;
        let mut slot = self.cache.lock().expect("cache lock");
        if let Some(cache) = slot.as_ref() {
            #[cfg(any(unix, windows))]
            if !cache.is_revocation_only() {
                return Ok(cache.clone());
            }
            #[cfg(not(any(unix, windows)))]
            return Ok(cache.clone());
        }
        #[cfg(all(unix, feature = "protocol-testing"))]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_CACHE_INIT_BARRIER") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        #[cfg(unix)]
        let admission = {
            let guard = crate::security::device::ProfileLock::acquire_admission_shared_waiting(
                &self.options.data_dir,
            )
            .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
            if let Some(error) = Self::admission_revocation_error(
                revoked_commands::marker_in(guard.directory())?.as_deref(),
                revoked_commands::retention_warning_in(guard.directory()),
            ) {
                return Err(error);
            }
            guard
        };
        #[cfg(any(unix, windows))]
        {
            slot.take();
        }
        let key_name = keys::cache_key(&config.device_id);
        let key = match self.options.secrets.load(&key_name)? {
            Some(bytes) => match <[u8; 32]>::try_from(bytes) {
                Ok(key) => key,
                Err(_) => {
                    // A malformed cache key cannot decrypt anything. Replace
                    // it under the identity lock; the cache is rebuilt below
                    // while pairing configuration and credentials stay intact.
                    let _guard = self.identity_lock()?;
                    self.options.secrets.delete(&key_name)?;
                    load_or_create_cache_key(&self.options.secrets, &config.device_id)?
                }
            },
            None => {
                let _guard = self.identity_lock()?;
                load_or_create_cache_key(&self.options.secrets, &config.device_id)?
            }
        };
        let (cache, rebuilt) =
            Cache::open_recovering(&self.options.data_dir.join("cache.sqlite3"), key)?;
        if let Some(reason) = rebuilt {
            self.write_cache_rebuild_marker(reason);
        }
        let cache = Arc::new(cache);
        *slot = Some(cache.clone());
        #[cfg(unix)]
        drop(admission);
        drop(slot);
        if let Some(reason) = rebuilt {
            self.diagnostics
                .record_stage("storage", "cache_rebuild", "succeeded", reason.reason());
        }
        Ok(cache)
    }

    /// Leave a bounded, secret-free marker when a cache is quarantined and
    /// rebuilt. `doctor` and diagnostics can report the storage state without
    /// opening the cache, and the pairing identity is explicitly preserved.
    fn write_cache_rebuild_marker(&self, reason: crate::cache::CacheRebuild) {
        let marker = serde_json::json!({
            "reason": reason.reason(),
            "quarantine": "cache.sqlite3.quarantine",
            "pairing_preserved": true,
            "at_unix_ms": crate::util::now_unix_ms(),
        });
        if let Ok(bytes) = serde_json::to_vec(&marker) {
            let _ = std::fs::write(self.options.data_dir.join("cache-recovery.json"), bytes);
        }
    }

    /// Why the local cache was last rebuilt, if it ever was. Plain local state;
    /// it never contains message content or credentials.
    pub fn cache_recovery_reason(&self) -> CoreResult<Option<String>> {
        let path = self.options.data_dir.join("cache-recovery.json");
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(CoreError::Cache("cache recovery marker unreadable".into())),
        };
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| CoreError::Cache("cache recovery marker corrupt".into()))?;
        Ok(value
            .get("reason")
            .and_then(|reason| reason.as_str())
            .map(str::to_owned))
    }

    /// Path of the quarantined database, whether or not it exists.
    pub fn cache_quarantine_path(&self) -> std::path::PathBuf {
        self.options.data_dir.join("cache.sqlite3.quarantine")
    }

    pub(crate) fn sync_service(&self) -> CoreResult<SyncService> {
        Ok(SyncService::new(self.cache()?))
    }

    pub(super) fn cache_or_empty(&self) -> CoreResult<Arc<Cache>> {
        if self.is_paired() {
            self.cache()
        } else {
            Ok(Arc::new(Cache::open_in_memory([0u8; 32])?))
        }
    }

    pub(crate) fn ws_settings(&self, config: &PersistedConfig) -> CoreResult<WsSettings> {
        let policy = self.transport_policy();
        let override_url = self.ws_override().or_else(|| config.ws_url.clone());
        let settings = match override_url {
            Some(url) => WsSettings::parse_with_policy(&url, policy)?,
            None => WsSettings::from_access_url_with_policy(&config.access_url, policy)?,
        };
        let settings = settings
            .with_ca(self.ca_pem())
            .with_platform_roots(self.platform_roots())
            .with_transport_budget(self.transport_budget());
        if settings.secure() {
            return Ok(settings.with_client_config(self.tls_client_config(false)?));
        }
        Ok(settings)
    }

    /// Load the cache key that encrypts the local draft store. Reads never
    /// create a missing key unless the profile lock is held.
    fn profile_cache_key(&self) -> CoreResult<[u8; 32]> {
        let config = self.require_config()?;
        match self
            .options
            .secrets
            .load(&keys::cache_key(&config.device_id))?
        {
            Some(bytes) => bytes
                .try_into()
                .map_err(|_| CoreError::Security("cache key is invalid".into())),
            None => {
                let _guard = self.identity_lock()?;
                Ok(load_or_create_cache_key(
                    &self.options.secrets,
                    &config.device_id,
                )?)
            }
        }
    }

    /// Persist an encrypted draft for one explicit Host and session scope.
    /// Empty text deletes the draft, matching an emptied editor.
    pub fn save_draft(&self, host_id: &str, session_id: &str, text: &str) -> CoreResult<()> {
        let cache = self.cache()?;
        let key = self.profile_cache_key()?;
        crate::drafts::save(&cache, &key, host_id, session_id, text)
    }

    /// Load a draft for one explicit Host and session scope.
    pub fn load_draft(&self, host_id: &str, session_id: &str) -> CoreResult<Option<String>> {
        let cache = self.cache()?;
        let key = self.profile_cache_key()?;
        crate::drafts::load(&cache, &key, host_id, session_id)
    }

    /// Remove the draft for one explicit Host and session scope.
    pub fn clear_draft(&self, host_id: &str, session_id: &str) -> CoreResult<()> {
        let cache = self.cache()?;
        crate::drafts::clear(&cache, host_id, session_id)
    }

    /// Remove every local draft for one Host, for example when the app
    /// discards a paired Host.
    pub fn clear_host_drafts(&self, host_id: &str) -> CoreResult<()> {
        let cache = self.cache()?;
        crate::drafts::clear_host(&cache, host_id)
    }

    /// Persist one encrypted outbox entry payload in the local cache.
    pub(crate) fn save_outbox_payload(
        &self,
        client_id: &str,
        host_id: &str,
        session_id: &str,
        payload: &[u8],
        created_at_unix_ms: i64,
    ) -> CoreResult<()> {
        let cache = self.cache()?;
        let key = self.profile_cache_key()?;
        crate::drafts::save_outbox(
            &cache,
            &key,
            client_id,
            host_id,
            session_id,
            payload,
            created_at_unix_ms,
        )
    }

    /// Delete one persisted outbox entry by its `client_id`.
    pub(crate) fn delete_outbox_payload(&self, client_id: &str) -> CoreResult<()> {
        let cache = self.cache()?;
        crate::drafts::delete_outbox(&cache, client_id)
    }

    /// Load all decrypted outbox payloads in creation order.
    pub(crate) fn load_outbox_payloads(&self) -> CoreResult<Vec<crate::cache::RawOutboxRow>> {
        let cache = self.cache()?;
        let key = self.profile_cache_key()?;
        crate::drafts::load_outbox(&cache, &key)
    }

    /// True when a durable `SendRecord` exists on disk for `operation_id`.
    pub(crate) fn has_send_record(&self, operation_id: &str) -> bool {
        self.send_record_path(operation_id)
            .map(|path| path.is_file())
            .unwrap_or(false)
    }

    /// Persist the confirmed create-sheet choice for one Host.
    ///
    /// Only the confirmed-create transition writes this preference, and the row
    /// lives in this instance's cache database, so another instance can never
    /// read it and identity cleanup removes it with the other cached rows.
    /// Empty strings mean "not chosen": an empty Agent keeps only the directory
    /// choice, and an empty cwd marks an explicit "Use Agent default".
    pub(crate) fn save_create_preference(
        &self,
        host_id: &str,
        agent_id: &str,
        cwd: &str,
    ) -> CoreResult<()> {
        if host_id.trim().is_empty() {
            return Err(CoreError::InvalidInput("Host identity missing".into()));
        }
        let cache = self.cache()?;
        cache
            .put_create_preference(host_id, agent_id, cwd)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Read one Host's remembered create-sheet choice from the local cache.
    pub(crate) fn create_preference(&self, host_id: &str) -> CoreResult<Option<(String, String)>> {
        if host_id.trim().is_empty() {
            return Ok(None);
        }
        let cache = self.cache()?;
        cache
            .create_preference(host_id)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Load a persisted per-Agent model catalog from the local encrypted cache.
    pub fn cached_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> CoreResult<Option<crate::api::ModelCatalog>> {
        if host_id.is_empty() || agent_id.is_empty() {
            return Ok(None);
        }
        let cache = self.cache()?;
        cache
            .get_model_catalog(host_id, agent_id)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Persist one per-Agent model catalog in the local encrypted cache.
    pub fn save_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> CoreResult<()> {
        if host_id.is_empty() || agent_id.is_empty() {
            return Ok(());
        }
        let cache = self.cache()?;
        cache
            .put_model_catalog(host_id, agent_id, catalog)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Persist one per-Agent model catalog only if the cached session row still
    /// maps to that Agent. Returns `false` when the mapping has moved or is
    /// unknown, which lets an in-flight reassignment skip a stale write.
    pub fn save_model_catalog_for_session(
        &self,
        host_id: &str,
        session_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> CoreResult<bool> {
        if host_id.is_empty() || session_id.is_empty() || agent_id.is_empty() {
            return Ok(false);
        }
        let cache = self.cache()?;
        cache
            .put_model_catalog_for_session(host_id, session_id, agent_id, catalog)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Load a persisted last-known session model from the local encrypted cache.
    pub fn cached_session_model(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> CoreResult<Option<crate::api::SessionModel>> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(None);
        }
        let cache = self.cache()?;
        cache
            .get_session_model(host_id, session_id)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }

    /// Persist a session's last-known model in the local encrypted cache.
    pub fn save_session_model(
        &self,
        host_id: &str,
        session_id: &str,
        model: &crate::api::SessionModel,
    ) -> CoreResult<()> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(());
        }
        let cache = self.cache()?;
        cache
            .put_session_model(host_id, session_id, model)
            .map_err(|error| CoreError::Cache(error.to_string()))
    }
}

#[cfg(test)]
impl Core {
    pub fn new(options: CoreOptions) -> CoreResult<Self> {
        let root = options.data_dir.clone();
        let existed = root.exists();
        std::fs::create_dir_all(&root)
            .map_err(|_| CoreError::Config("data directory could not be created".into()))?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut open = std::fs::OpenOptions::new();
            open.read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            let directory = open.open(&root).map_err(|_| {
                CoreError::Config("data directory could not be opened safely".into())
            })?;
            if !directory
                .metadata()
                .map_err(|_| CoreError::Config("data directory could not be inspected".into()))?
                .is_dir()
            {
                return Err(CoreError::Config(
                    "data directory is not a directory".into(),
                ));
            }
            directory
                .set_permissions(std::fs::Permissions::from_mode(0o700))
                .map_err(|_| {
                    CoreError::Config("data directory permissions could not be set".into())
                })?;
        }
        #[cfg(not(unix))]
        let _ = existed;
        let store = ConfigStore::new(&options.data_dir);
        let startup_marker = revoked_commands::marker(&options.data_dir)?;
        let config = match store.load() {
            Ok(config) => config,
            Err(error)
                if startup_marker
                    .as_ref()
                    .is_some_and(|value| value.starts_with("confirmed:")) =>
            {
                if let Some(device_id) = crate::security::device::existing_device_id(
                    &options.secrets,
                    &options.data_dir,
                )? {
                    let guard = crate::security::device::ProfileLock::acquire_admission_waiting(
                        &options.data_dir,
                    )
                    .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                    if revoked_commands::marker_in(guard.directory())? == startup_marker {
                        Self::clear_pairing_secrets_with(&options.secrets, &device_id)?;
                    }
                }
                return Err(CoreError::Internal(format!(
                    "revocation cleanup requires manual inspection; configuration could not be read ({})",
                    error.code()
                )));
            }
            Err(error) => return Err(error),
        };
        let core = Self::from_parts(options, config, None, Arc::default(), None);
        if startup_marker
            .as_deref()
            .and_then(revoked_commands::confirmed_phase)
            == Some("conflict")
        {
            let configured_device = core.current_config().map(|config| config.device_id);
            if let Some(device_id) = crate::security::device::existing_device_id(
                &core.options.secrets,
                &core.options.data_dir,
            )?
            .or_else(|| configured_device.clone())
            {
                let guard = crate::security::device::ProfileLock::acquire_admission_waiting(
                    &core.options.data_dir,
                )
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                if revoked_commands::marker_in(guard.directory())? == startup_marker {
                    let pending =
                        core.redact_pending_pairing_after_revocation(&device_id, guard.directory());
                    let secrets = core.clear_local_pairing_secrets(&device_id);
                    pending?;
                    secrets?;
                    if configured_device.is_some() {
                        return Err(CoreError::Internal("revocation cleanup requires manual inspection; command retention is unverified".into()));
                    }
                }
            }
        } else if startup_marker
            .as_ref()
            .is_some_and(|v| v.starts_with("confirmed"))
        {
            if let Some(config) = core.current_config() {
                core.clear_local_pairing_inner(&config.device_id, true, startup_marker.as_deref())?;
            } else if let Some(device_id) = crate::security::device::existing_device_id(
                &core.options.secrets,
                &core.options.data_dir,
            )? {
                #[cfg(feature = "protocol-testing")]
                if let Some(path) = std::env::var_os("WHALEREIN_TEST_STARTUP_FENCE_BARRIER") {
                    let path = std::path::PathBuf::from(path);
                    std::fs::write(&path, b"paused")
                        .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
                    while path.exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                core.resume_unconfigured_revocation(
                    &device_id,
                    startup_marker.as_deref().expect("confirmed marker"),
                )?;
            }
        }
        Ok(core)
    }

    pub(super) fn resume_unconfigured_revocation(
        &self,
        device_id: &str,
        expected: &str,
    ) -> CoreResult<()> {
        let _admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
        if revoked_commands::marker_in(_admission.directory())?.as_deref() == Some(expected)
            && self.config_store().load()?.is_none()
        {
            revoked_commands::ensure_pairing_epoch_in(_admission.directory())?;
            if self
                .redact_pending_pairing_after_revocation(device_id, _admission.directory())
                .is_err()
            {
                revoked_commands::write_marker_in(_admission.directory(), "confirmed-lost")?;
            }
            self.clear_local_pairing_credentials(device_id, _admission.directory(), None)?;
        } else {
            *self.config.write().expect("config lock") = self.config_store().load()?;
        }
        Ok(())
    }
}
