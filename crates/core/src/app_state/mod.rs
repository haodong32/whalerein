//! Cross-platform application state machine and view projection for WhaleRein.
//!
//! The rest of `crates/core` owns the secure transport, commands and history.
//! This module owns everything a *client* decides on top of it: which model is effective,
//! which delivery mode is allowed, how history and live output merge, how an
//! optimistic send is reconciled, and how each screen's state is laid out.
//!
//! Platform shells (SwiftUI, Compose, the headless CLI) render
//! [`snapshot::StoreSnapshot`] values and patch them with
//! [`delta::LiveDelta`] values. They dispatch [`action::AppAction`] values and
//! never re-derive policy.
//!
//! ```no_run
//! use std::sync::Arc;
//! use whalerein_core::app_state::{AppAction, AppController, StoreScope};
//!
//! # async fn example() -> Result<(), whalerein_core::app_state::AppError> {
//! let controller = AppController::for_scenario("conversation.idle-ready")?;
//! controller.dispatch(AppAction::RefreshShell).await?;
//! let snapshot = controller.snapshot(StoreScope::All);
//! println!("{snapshot:?}");
//! # Ok(())
//! # }
//! ```

// The projection records are exported through their own UniFFI component so the
// bindings crate re-uses them directly instead of mirroring every record. The
// `WhaleReinMobile` scaffolding lives at the crate root so the derives can use
// `crate::UniFfiTag`; both components still share one archive and XCFramework.
mod action;
mod backend;
mod controller;
mod delta;
mod error;
mod fixture;
mod observer;
mod policy;
mod scope;

pub use policy::{catalog_fingerprint, delivery_modes, resolved_effort_id, resolved_effort_name};
mod scenario;
mod snapshot;
mod stores;
mod timeline;

pub use action::AppAction;
pub use backend::{
    live_backend, AttachmentRequest, CoreBackend, LiveCoreBackend, SessionSubscription, ShellStatus,
};
pub use controller::{AppController, Clock, FixedClock, SystemClock};
pub use delta::LiveDelta;
pub use error::{AppError, AppResult, ErrorCode};
pub use fixture::{FixtureMessage, FixtureSpec};
pub use observer::{AppEvent, AppEventReceiver, AppObserver, SubscriptionHandle};
pub use scenario::{
    scenario_attempt, scenario_by_id, scenario_summaries, Scenario, ScenarioBackend,
    ScenarioSummary,
};
pub use snapshot::{
    AllStoresSnapshot, AppCommandStatus, AppCommandView, AppDeliveryChoice, AppExportOutcome,
    AppModelCatalogView, AppModelChoiceView, AppModelEffortView, AppModelEntryView,
    AppModelProviderFailureView, AppModelProviderView, AppPairingOutcome, AppPairingPrompt,
    AppQuestionBatchView, AppQuestionFreshness, AppQuestionItemView, AppQuestionOptionView,
    AppQuestionsView, ApprovalItem, AttachmentSummary, AttachmentTransfer, AttachmentsSnapshot,
    AuthState, BlockPayload, CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo,
    CloudConnectOutcome, CloudDirectoryHostEntry, CloudSnapshot, ComposerCapabilities,
    ConversationAvailability, ConversationSnapshot, CreateSessionView, DeliverySelection,
    DiagnosticsSnapshot, EffectiveModelView, ForkSessionView, HistoryView, HostRow, ItemRole,
    ItemState, LastSessionRef, LivePreview, LoadStatus, ModelPickerChoice, ModelPickerView,
    ModelSelectionView, MutationStatus, PairingSnapshot, PreviewBlock, PreviewKind,
    QuestionAnswerInput, QueueItemAction, QueueItemView, QueueView, RecoverySignal,
    SessionCreateRequest, SessionListSnapshot, SessionManagementSnapshot, SessionRef, SessionRow,
    SessionStatus, ShellSnapshot, StoreScope, StoreSnapshot, TimelineBlock, TimelineItem,
    ToolRunState, ToolView, TransferDirection, TransferState, WatchView, WorkspaceGroupView,
};
