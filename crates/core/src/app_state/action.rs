//! User intents dispatched to the controller.
//!
//! One action describes what the user asked for, never how to do it. The
//! controller resolves scope, validates policy, calls the backend and applies
//! the resulting state transition.

use serde::{Deserialize, Serialize};

use crate::app_state::snapshot::{
    AppDeliveryChoice, AppDraftLocalUploadKind, AppExportOutcome, AppMessageReference,
    AppRemoteBrowserAnchor, AppRemoteBrowserFilter, AppRemoteBrowserMode, PushEnvironment,
    PushPlatform, PushPreferences, QuestionAnswerInput, QueueItemAction, SessionCreateRequest,
    SessionRef,
};

/// Network budget Core applies to automatic attachment downloads.
///
/// The shell derives it from the OS path monitor (Wi-Fi/unmetered versus
/// cellular, low-data mode or expensive) and Core owns the byte thresholds, so
/// every client applies the same policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum NetworkTier {
    /// Wi-Fi or an unmetered path: images up to 10 MiB download automatically.
    #[default]
    Unconstrained,
    /// Cellular, low-data mode or an expensive path: images up to 2 MiB
    /// download automatically, larger ones wait for an explicit tap.
    Constrained,
}

impl NetworkTier {
    /// Largest attachment this tier downloads without an explicit request.
    pub(crate) fn automatic_download_limit(self) -> u64 {
        match self {
            Self::Unconstrained => 10 * 1024 * 1024,
            Self::Constrained => 2 * 1024 * 1024,
        }
    }

    /// Whether an occurrence of `size` bytes is inside the tier's budget.
    ///
    /// An unknown size (`0`) is never prefetched: the shell has not reported a
    /// byte count, so Core would otherwise be guessing at the reader's cost.
    pub(crate) fn allows_automatic_download(self, size: u64) -> bool {
        size > 0 && size <= self.automatic_download_limit()
    }
}

/// User intent targeting the remote Host filesystem browser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum RemoteBrowserAction {
    /// Open the remote Host filesystem picker.
    Open {
        host_id: String,
        mode: AppRemoteBrowserMode,
        #[serde(default)]
        initial_path: Option<String>,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        initial_selected_paths: Vec<String>,
    },
    /// Read one directory in the open remote browser.
    Navigate { path: String },
    /// Switch the browser to one anchor root.
    SelectAnchor { anchor: AppRemoteBrowserAnchor },
    /// Search the workspace (or the current directory) from the browser.
    Search { query: String },
    /// Change the local entry filter.
    SetFilter { filter: AppRemoteBrowserFilter },
    /// Toggle one path in the cross-directory selection.
    ToggleSelect { path: String },
    /// Clear the whole browser selection.
    ClearSelection,
    /// Create one directory below the current path.
    CreateFolder { name: String },
    /// Apply the picker selection to the composer draft and close the browser.
    ApplySelection,
    /// Reload the current directory or search from page one.
    Refresh,
    /// Fetch the next page of entries for the current directory.
    LoadMore,
    /// Close the remote browser.
    Close,
}

/// One cross-platform user intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppAction {
    /// One cold-start entry point.
    ///
    /// Core publishes the local cache projection first (Hosts, the last or
    /// default Host's cached sessions, auth and connection state) and only then
    /// refreshes the shell, the Cloud directory and the Host sessions in the
    /// background. The dispatch returns once the cache projection is visible;
    /// it never waits for a network read before the first snapshot.
    Bootstrap,
    /// Foreground re-entry.
    ///
    /// Restarts Host monitoring and refreshes the current Host's sessions in
    /// the background without a spinner or a blocking network read. A revoked
    /// device grant or a signed-out Cloud session detected while doing so is
    /// pushed to the shell immediately.
    Resume,
    /// The platform network path came back.
    ///
    /// Resets the reconnect backoff for every monitored Host and wakes any
    /// reconnect wait that is sleeping on that backoff, so recovery starts
    /// immediately instead of after the remaining delay.
    NetworkRestored,
    /// Reload Hosts, auth and recovery signals.
    RefreshShell,
    /// Connect one Host and refresh the shell.
    ConnectHost { host_id: String },
    /// Disconnect one Host.
    DisconnectHost { host_id: String },
    /// Select the active Host.
    SetActiveHost { host_id: Option<String> },
    /// Persist one authorized Host as this instance's default.
    SelectDefaultHost { host_id: String },
    /// Start the app-level Host connection probe.
    StartHostMonitor { host_ids: Vec<String> },
    /// Stop the Host connection probe and close those connections.
    StopHostMonitor,
    /// Forget the local device identity and pairing material.
    ForgetDevice,
    /// Forget the local identity while leaving remote grants intact.
    ForgetLocalDevice,
    /// Revoke this device's grants while keeping the profile identity.
    RevokeDevice,
    /// Revoke this device's grant for exactly one Cloud Host.
    RevokeCloudHost { host_id: String },
    /// Remove exactly one Standalone Host from this device.
    ///
    /// Only the target Host's pin, grant and Host-scoped local cache are
    /// cleared; the other paired Hosts, the instance and its CA stay. Removing
    /// the last Host leaves the instance unpaired but kept.
    RemoveStandaloneHost { host_id: String },

    /// Start a Standalone pairing from one invitation URI.
    ///
    /// Retained for Android's invitation entry point. Core parses the versioned
    /// wire format inside the pairing facade; an invalid URI is a dispatch
    /// error. New shells should submit through [`AppAction::PairingSubmit`],
    /// which owns the invitation grammar and projects a typed parse failure.
    PairingStart { invitation: String },
    /// Submit one raw invitation URI to the Standalone pairing flow.
    ///
    /// This is the shell-facing entry point. Core owns the invitation grammar
    /// (application links, web links, token and expiry rules): a parse failure
    /// is published as a terminal [`PairingSnapshot`](crate::app_state::PairingSnapshot)
    /// outcome with a typed
    /// [`PairingFailure`](crate::app_state::PairingFailure), so the shell
    /// renders one projection instead of localizing a dispatch error. A valid
    /// URI starts the same fenced attempt as [`AppAction::PairingStart`]; the
    /// confirmed prompt and the terminal result arrive in the shell projection.
    PairingSubmit { uri: String },
    /// Answer the pending pairing prompt.
    ///
    /// `expected_fingerprint` is checked by Core against the confirmed Host
    /// fingerprint; a mismatch aborts the attempt without sending the final
    /// pairing step.
    PairingDecide {
        approved: bool,
        expected_fingerprint: Option<String>,
    },
    /// Reject the pending prompt and abort the attempt.
    PairingCancel,

    /// Begin the native iOS Cloud sign-in for one environment.
    ///
    /// Retained for clients that still pass an environment explicitly. iOS
    /// dispatches [`AppAction::CloudAuthStartFromInstance`] instead, which lets
    /// Core derive the environment from the opened instance.
    CloudAuthStart { environment: String },
    /// Begin the native Android Cloud sign-in for one environment.
    CloudAuthStartAndroid { environment: String },
    /// Begin the native iOS Cloud sign-in for the opened instance.
    ///
    /// Core reads the instance's configured Cloud environment, validates it
    /// and projects it into the `environment` field of
    /// [`CloudSnapshot`](crate::app_state::CloudSnapshot); the payload-free
    /// action keeps every shell from hard-coding `"production"`. An opened
    /// instance without a Cloud environment rejects the action with
    /// `unsupported` before any attempt state exists.
    CloudAuthStartFromInstance,
    /// Recover a lost Cloud exchange from the pending attempt.
    CloudAuthRecover,
    /// Complete the pending Cloud attempt from its callback URL.
    CloudAuthComplete { callback_url: String },
    /// Drop the pending Cloud attempt.
    CloudAuthCancel,
    /// Verify the retained Cloud session against Cloud.
    RefreshCloudAccount,
    /// End this Cloud app session.
    CloudSignOut,
    /// List the account's Cloud app sessions.
    CloudAccountSessions,
    /// Revoke one account app session.
    CloudRevokeSession { session_id: String },
    /// Revoke every account app session.
    CloudRevokeAllSessions,
    /// Read the account's Cloud computer directory.
    CloudDirectory,
    /// List registered client devices in the signed-in Cloud workspace.
    CloudDevices,
    /// Revoke one registered client device in the signed-in Cloud workspace.
    CloudRevokeDevice { client_id: String },
    /// Request removal of a computer from the signed-in Cloud workspace.
    CloudRemoveHost { host_id: String },
    /// Connect one explicitly selected eligible Cloud computer.
    ConnectCloud { host_id: String },

    /// Reload one Host's session inventory.
    LoadSessions { host_id: String },
    /// Reload one Host's session inventory scoped to one workspace.
    ///
    /// Sets the workspace filter and requests page one in the same transition,
    /// so a filtered cold start issues exactly one page query instead of
    /// loading an unfiltered page and immediately reloading it.
    LoadSessionsFor {
        host_id: String,
        #[serde(default)]
        cwd: Option<String>,
    },
    /// Load the next page of the current filtered session list.
    LoadMoreSessions { host_id: String },
    /// Filter the session list to one Agent, or every Agent when absent.
    SetSessionAgentFilter {
        host_id: String,
        agent_id: Option<String>,
    },
    /// Filter the session list to one exact workspace, or every workspace when
    /// absent.
    SetSessionWorkspaceFilter {
        host_id: String,
        cwd: Option<String>,
    },
    /// Filter the switcher rows.
    SearchSessions { query: String },
    /// Show or hide archived sessions.
    SetShowsArchived { shows_archived: bool },

    /// Open one conversation and start its observation.
    OpenConversation { session: SessionRef },
    /// Pause observation when backgrounding while preserving visible timeline and draft.
    PauseConversation,
    /// Re-establish observation for the open conversation without clearing timeline or draft.
    ReconnectConversation,
    /// Close the open conversation and stop its observation.
    CloseConversation,
    /// Load one older committed history page.
    LoadOlderHistory,
    /// Replace the visible window with the Host-scoped cached transcript.
    LoadCachedHistory,
    /// Wait until the session is idle, needs input or the timeout elapses.
    WaitForQuiescence { timeout_ms: u64 },
    /// Cancel the active quiescence wait without touching Agent work.
    CancelWait,
    /// Change the composer delivery mode.
    SetDelivery { delivery: AppDeliveryChoice },
    /// Persist the instance's default delivery mode while the Agent is running.
    ///
    /// The shell reads this preference from its own configuration and forwards
    /// it on activation and whenever the user changes it; Core never reads the
    /// shell's config file. Unscoped: it applies with no open conversation.
    SetDefaultRunningDelivery { delivery: AppDeliveryChoice },
    /// Load the persisted composer draft for one session.
    LoadDraft { session: SessionRef },
    /// Persist the composer draft for one session. Empty text clears it.
    SaveDraft { session: SessionRef, text: String },
    /// Clear the persisted composer draft for one session.
    ClearDraft { session: SessionRef },

    /// Dispatch one remote Host filesystem browser intent.
    RemoteBrowser { action: RemoteBrowserAction },

    /// Project the composer text and caret so Core can open `/` or `@`.
    UpdateComposerCursor { text: String, cursor_utf16: u32 },
    /// Commit one completion row.
    ApplyComposerCompletion { item_id: String },
    /// Dismiss the completion popup.
    DismissComposerCompletion,
    /// Load the owning Agent's `/` command and skill catalog.
    LoadComposerCommands { session: SessionRef },

    /// Stage one shell-copied local attachment on the composer draft.
    StageLocalUpload {
        staging_path: String,
        name: String,
        media_type: String,
        size_bytes: u64,
        kind: AppDraftLocalUploadKind,
    },
    /// Remove one draft attachment or remote reference.
    RemoveDraftItem { id: String },

    /// Send text through the composer.
    SendMessage {
        text: String,
        delivery: AppDeliveryChoice,
    },
    /// Resend one failed submission through Core's own delivery and draft policy.
    ///
    /// `item_id` is the failed optimistic row the user is retrying, when the
    /// shell knows it. Core decides the delivery mode, discards the stale row
    /// only after a queued send is proven accepted, and restores the text as the
    /// persisted draft when the resend fails and no local bubble owns the text.
    ResendMessage {
        text: String,
        #[serde(default)]
        item_id: Option<String>,
    },
    /// Interrupt the running turn.
    Interrupt,
    /// Re-read the current command receipt after an uncertain send.
    RefreshCommand,
    /// Remove one failed or interrupted optimistic message from Core's
    /// projection. Committed source messages are never affected. When
    /// `restore_to_draft` is true (e.g. "Edit"), any attachments carried by
    /// that failed send are restored back into the composer tray.
    DiscardLocalItem {
        item_id: String,
        #[serde(default)]
        restore_to_draft: bool,
    },
    /// Recover an ambiguous send by its original operation identity.
    RecoverSend,
    /// Retry only the exact reply-content read for a settled send.
    RetryContentRead,
    /// Recover one retained send under its original identity.
    ///
    /// Used by Settings and recovery paths that cannot rely on an open
    /// conversation. `follow` reads the proof-backed reply and its exact
    /// content; without it only the status lookup runs.
    RecoverRetainedSend { operation_id: String, follow: bool },
    /// Read one exact committed message by its scoped reference.
    ReadHistoryMessage { reference: AppMessageReference },
    /// Reload the source queue.
    RefreshQueue,
    /// Apply one queue item action.
    QueueAction {
        item_id: String,
        action: QueueItemAction,
        text: Option<String>,
    },
    /// Allow one pending approval.
    Approve { approval_id: String },
    /// Reject one pending approval.
    Reject { approval_id: String },
    /// Answer one question batch.
    AnswerQuestions {
        batch_id: String,
        answers: Vec<QuestionAnswerInput>,
    },
    /// Cancel/skip one open pending question batch on the Host.
    CancelQuestion { batch_id: String },

    /// Publish the device's remote push registration.
    ///
    /// Core persists the desired state and reconciles it with the Cloud push
    /// gateway through one durable outbox; a transport failure is retried on
    /// foreground re-entry, connectivity recovery and the next authoritative
    /// shell read. Without a Cloud App session this is a safe no-op.
    ///
    /// `device_token` must carry the APNs token: `None` is rejected as invalid
    /// input before anything is stored or sent. Use [`AppAction::ClearPushRegistration`]
    /// to drop the registration.
    SetPushRegistration {
        platform: PushPlatform,
        bundle_id: String,
        environment: PushEnvironment,
        device_token: Option<String>,
        push_to_start_token: Option<String>,
        preferences: PushPreferences,
    },
    /// Drop the remote push registration.
    ///
    /// Used when the user turns notifications off or the system permission is
    /// denied/disabled; Core sends the Cloud DELETE and drops local state.
    ClearPushRegistration,
    /// Bind the device's single focused Live Activity.
    ///
    /// `activity_token: None` unbinds the Cloud row.
    SetLiveActivityRegistration {
        session: SessionRef,
        route_key: String,
        activity_token: Option<String>,
        started_at_unix_ms: i64,
    },

    /// Acknowledge one pending session activity reminder.
    ///
    /// Removes the matching [`crate::app_state::SessionAlertEvent`] from the
    /// shell projection so a shell that already delivered the reminder does not
    /// deliver it again. Unknown and empty ids are a safe no-op.
    AckSessionAlert { event_id: String },

    /// Load the model catalog and session model for the open conversation.
    LoadModelCatalog,
    /// Read one Host-qualified session summary for management.
    LoadSessionDetails { session: SessionRef },
    /// List every visible Agent for one Host.
    LoadSessionAgents { host_id: String },
    /// List the Agents eligible for session creation on one Host.
    LoadSessionCreateAgents { host_id: String },
    /// Probe whether one Host advertises native session creation.
    LoadSessionCreateSupport { host_id: String },
    /// Read the model catalog for one Host (not a session).
    LoadHostModelCatalog {
        host_id: String,
        instance_id: Option<String>,
    },
    /// Read the model catalog for the Agent that owns one session.
    LoadSessionModelCatalog { session: SessionRef },
    /// Read the passive session model for one session.
    LoadSessionModel { session: SessionRef },
    /// Re-read the passive session model observation.
    ReadSessionModel,
    /// Select a model for the open conversation.
    SelectModel {
        provider: String,
        model: String,
        effort: Option<String>,
    },
    /// Select a model for one explicit session without opening it.
    SelectModelAt {
        session: SessionRef,
        provider: String,
        model: String,
        effort: Option<String>,
    },
    /// Clear a stale catalog marker.
    ClearStaleCatalog,
    /// Create a session on one Host.
    CreateSession {
        host_id: String,
        request: SessionCreateRequest,
    },
    /// Fork the open conversation.
    ForkSession,
    /// Fork one explicit session without changing the open conversation.
    ForkSessionAt { session: SessionRef },

    /// Read display metadata for one committed attachment occurrence.
    DescribeAttachment {
        session: SessionRef,
        attachment_ref: String,
    },
    /// Start one verified attachment download into an app-owned directory.
    BeginAttachmentDownload {
        session: SessionRef,
        attachment_ref: String,
        destination: String,
        file_name: Option<String>,
        overwrite: bool,
        media_type: String,
        name: String,
    },
    /// Wait for one transfer to reach its terminal state.
    ///
    /// A timeout leaves the transfer in its current state; callers keep
    /// rendering progress from the attachment snapshot.
    AttachmentTransfer {
        session: SessionRef,
        attachment_ref: String,
        timeout_ms: u64,
    },
    /// Cancel one in-flight attachment download.
    CancelAttachment {
        session: SessionRef,
        attachment_ref: String,
    },
    /// Record the platform share-sheet outcome.
    RecordAttachmentExport {
        session: SessionRef,
        attachment_ref: String,
        outcome: AppExportOutcome,
        #[serde(default)]
        generation: u64,
    },
    /// Ask Core to keep one attachment in its own persistent cache.
    ///
    /// This is the single entry point for the automatic-download policy: Core
    /// decides from the size, the network tier and `manual` whether to fetch now,
    /// queue the content, or surface a manual-download capsule. It is
    /// idempotent: repeated calls for the same content key only refresh the
    /// occurrence reference.
    EnsureAttachmentCached {
        session: SessionRef,
        /// Stable Host content key. Empty falls back to the occurrence
        /// reference for an old Host.
        #[serde(default)]
        cache_key: String,
        /// The freshest occurrence reference the caller holds.
        attachment_ref: String,
        media_type: String,
        name: String,
        size: u64,
        network_tier: NetworkTier,
        /// True for an explicit user tap: bypasses the tier budget but never
        /// the Host policy.
        #[serde(default)]
        manual: bool,
    },
    /// Drop a queued automatic prefetch that scrolled out of the viewport.
    ///
    /// Only a not-yet-started automatic request is cancelled; a running
    /// transfer and an explicit user request are left alone.
    CancelQueuedAutoAttachment {
        session: SessionRef,
        cache_key: String,
    },

    /// List retained sends and pending control/pairing operations.
    LoadRetainedOperations,
    /// Recover one pending control or Standalone pairing operation.
    RecoverPendingCommand { operation_id: String },

    /// Read the retained redacted diagnostics capture without replacing it.
    LoadDiagnostics,
    /// Capture a fresh redacted diagnostics document.
    RefreshDiagnostics,
    /// Clear Core's bounded diagnostic journal for this instance.
    ClearDiagnostics,
    /// Export the captured diagnostics document.
    ExportDiagnostics { path: String },
    /// Probe the local transcript cache for cold-launch evidence.
    LoadCachedMessageCount { session: SessionRef },
}
