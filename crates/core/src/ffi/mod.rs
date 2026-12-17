//! UniFFI export shell for the mobile clients.
//!
//! Everything this module exports is a projection of plain Rust in
//! [`crate::app_config`] and [`crate::app_state`]. It is compiled only with the
//! `ffi` feature and belongs to the unified `WhaleReinMobile` UniFFI component.

mod app_config;
mod controller;
mod diagnostics;
mod error;
mod markdown;
mod policy;
mod runtime;
mod secret;

pub use app_config::{
    app_config_bootstrap, app_config_read, app_config_remove_ca, app_config_remove_cloud_ca,
    app_config_remove_instance, app_config_save_instance, app_config_set_active,
    app_config_set_default_running_delivery, app_config_set_reasoning_visible,
    app_config_validate_instance,
};
pub use controller::{AppStateObserver, MobileAppController};
pub use diagnostics::{CoreDiagnosticSink, DiagnosticContext, DiagnosticEventView};
pub use error::FfiError;
pub use markdown::{
    default_markdown_parse_options, highlight_code, parse_markdown, render_math, warm_up_math,
    MarkdownAlertKind, MarkdownBlock, MarkdownBlockKind, MarkdownDocument, MarkdownHighlightKind,
    MarkdownHighlightSpan, MarkdownInlineKind, MarkdownInlineLink, MarkdownInlineSpan,
    MarkdownInlineStyle, MarkdownListItem, MarkdownMathRenderOptions, MarkdownParseOptions,
    MarkdownRenderedMath, MarkdownTableAlignment,
};
pub use policy::{
    android_redirect_uri, core_revision, delivery_modes, resolved_effort, resolved_effort_name,
};
pub use secret::{MemorySecretStore, SecretStore, SecretStoreError};
