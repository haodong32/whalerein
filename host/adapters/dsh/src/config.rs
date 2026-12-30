//! DSH-specific adapter configuration and thin `DshAdapter` wrapper.

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use whalerein_hub::{AdapterError, AgentAdapter, AgentCandidate, AttachedInstance};
use whalerein_hub_app_server::{AppServerAdapter, AppServerConfig};

use crate::spec::DSH_SPEC_REF;

/// DSH adapter configuration.
///
/// Mirrors the pre-split `DshConfig` surface: `DshConfig::new(bundle_dir)`,
/// `.with_dsh_home(..)`, `.with_dsh_bin(..)` plus direct `bundle_cache` /
/// `bundle_dir` field access.
#[derive(Clone, Debug)]
pub struct DshConfig(AppServerConfig);

impl DshConfig {
    pub fn new(bundle_dir: impl Into<PathBuf>) -> Self {
        Self(AppServerConfig::new(DSH_SPEC_REF, bundle_dir))
    }

    pub fn with_dsh_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.0.product_home = Some(home.into());
        self
    }

    pub fn with_dsh_bin(mut self, bin: impl Into<String>) -> Self {
        self.0.product_bin = bin.into();
        self
    }

    /// Explicit DSH home override, if configured.
    pub fn dsh_home(&self) -> Option<&Path> {
        self.0.product_home.as_deref()
    }

    /// DSH CLI executable (or script path) used for plugin management.
    pub fn dsh_bin(&self) -> &str {
        &self.0.product_bin
    }
}

impl Deref for DshConfig {
    type Target = AppServerConfig;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for DshConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<DshConfig> for AppServerConfig {
    fn from(config: DshConfig) -> Self {
        config.0
    }
}

/// DSH adapter: the generic App Server engine bound to [`crate::spec::DSH_SPEC`].
pub struct DshAdapter(AppServerAdapter);

impl DshAdapter {
    pub fn new(config: DshConfig) -> Result<Self, AdapterError> {
        Ok(Self(AppServerAdapter::new(config.into())?))
    }

    pub fn with_runtime(config: DshConfig, runtime: Option<PathBuf>) -> Result<Self, AdapterError> {
        Ok(Self(AppServerAdapter::with_runtime(
            config.into(),
            runtime,
        )?))
    }

    /// Borrow the generic engine.
    pub fn inner(&self) -> &AppServerAdapter {
        &self.0
    }
}

impl Deref for DshAdapter {
    type Target = AppServerAdapter;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[async_trait]
impl AgentAdapter for DshAdapter {
    fn product_key(&self) -> &'static str {
        self.0.product_key()
    }

    fn display_name(&self) -> &'static str {
        self.0.display_name()
    }

    fn keep_unavailable_candidates(&self) -> bool {
        self.0.keep_unavailable_candidates()
    }

    fn endpoint_label(&self) -> Option<&'static str> {
        self.0.endpoint_label()
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        self.0.discover().await
    }

    fn can_start(&self, candidate: &AgentCandidate) -> bool {
        self.0.can_start(candidate)
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        self.0.attach(candidate).await
    }
}
