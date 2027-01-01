# App state and cross-platform policy

`crates/core/src/app_state` (exported as `whalerein_core::app_state`) owns
everything a **client** decides on top of Core: which delivery mode is allowed,
which model and reasoning effort are effective, how history and live output
merge, how an optimistic send is reconciled, and how each screen's state is
laid out. Platform shells render its immutable snapshots and forward user
intents; they never re-derive these rules.

Core still owns transport, security, commands, history and durable cache. App
state is a module of Core rather than a separate crate, so the policy layer can
use `api`, `conversation` and `history` directly while shells depend only on
`whalerein_core`.

```mermaid
flowchart LR
    iOS["iOS (SwiftUI)"] --> Bridge["AppController binding"]
    CLI["CLI (headless)"] --> Controller
    Android["Android"] --> Bridge
    Bridge --> Controller["AppController"]
    Controller --> Stores["6 stores + policies"]
    Controller --> Core["Core api / conversation / history"]
```

## Public surface

Only four primitives cross the module boundary:

| Primitive | Purpose |
| --- | --- |
| `AppAction` | One user intent. It says *what*, never *how*. |
| `StoreSnapshot` | Immutable per-store view, tagged with a `revision`. |
| `LiveDelta` | High-frequency token/tool/queue/approval increment. |
| `AppController` | `dispatch`, `snapshot(scope)`, `subscribe(observer)`, `for_scenario(id)`. |

`AppError` is a flat, content-free code plus a retryability bit, so no Host
message, path or token reaches a shell.

Shells dispatch conversation content actions through a scoped entry
(`dispatch_scoped`). The shell passes both the target session and the open
generation from `ConversationSnapshot.generation`. The controller binds that
generation to the dispatch task and every conversation handler resolves its
scope through the binding, so closing, pausing, or reopening the same session
invalidates earlier actions with `not_open` instead of retargeting the new
opening. A session switch on another thread is likewise rejected when the
handler checks the generation. Lifecycle intents (`OpenConversation`, pause,
reconnect, close) stay unscoped because they describe the open conversation
itself.

## Two update channels

- **Snapshot channel** (`StoreSnapshot`): one document per store, each with its
  own `revision`. A shell re-renders only the store whose revision changed.
- **Delta channel** (`LiveDelta`): streaming output addressed by
  `(attempt_id, block_id)`, plus tool, queue, approval and attachment updates.
  Deltas never retransmit a message list.

`AppEvent` carries both; `AppObserver` (foreign callback) and a Tokio broadcast
receiver expose the same stream to platforms and to Rust consumers such as the
CLI.

Platform shells are pure consumers of that channel: after a dispatch they do
not re-read a store to observe the result, and they never poll the projection.
The snapshot Core publishes during a dispatch is applied before that dispatch
resumes, so a shell decision made right after it already sees the new state. A
shell that must wait for a projection published later, such as a fenced
background branch, waits for that push through a one-shot continuation instead
of spinning.

## Cold start and lifecycle

Three actions cover client startup, foreground re-entry and connectivity
recovery; both mobile shells dispatch them and the CLI can drive the same
controller.

- `Bootstrap` is the single cold-start entry point. It first reads only local
  state — configuration, the account store, the Host cache and the last or
  default Host's cached sessions — and publishes that projection in one
  transition. Only then does it start two fenced background branches. The
  dispatch returns once the local projection is visible; it never waits for a
  network read before the first snapshot.
  The control branch loads the authoritative shell and the Cloud directory in
  parallel. Its shell read uses `ShellLoadOptions::cache_first`: exactly one
  `/v1/hosts` probe and no `/client/me`, because on this path the Cloud
  directory read is the authoritative App-session revocation signal. The data
  branch clears the target Host's reconnect backoff, starts the Host monitor
  and loads the first session page without waiting for the control plane. A
  second `Bootstrap` advances the generation and supersedes both branches; a
  background outcome is committed through the account scope captured at
  publish time, so a stale result cannot end a newer account's session.
  Background failures still reach the shell: a revoked grant becomes
  `AccessState::Revoked`, `AuthenticationRequired` or `AuthorizationExpired`
  signs the shell out and drops non-local connections, and an incompatible peer
  becomes `AccessState::UpgradeRequired`.
- `Resume` is foreground re-entry. It publishes nothing and performs no
  network I/O before returning: it reads the current Host list, clears the
  selected Host's backoff, then restarts Host monitoring and reloads the
  current Host's sessions in the background. Once that background branch is
  current, it reattaches the paused open conversation when the conversation
  belongs to the resumed Host; the observation reopens under the normal
  generation fence, so the timeline, draft and queue projection stay intact. It
  is a no-op for a Cloud shell with no retained session and for a shell with no
  Hosts, and it never presents a blocking overlay.
- `NetworkRestored` is the app-global platform network callback. It resets the
  reconnect backoff of every Host the shell knows and wakes a reconnect wait
  sleeping on that backoff, so recovery starts immediately. It performs no
  network I/O and is idempotent. It also wakes the same paused-conversation
  reattach, so a shell forwards the callback and does not reconnect the
  conversation itself.

### Shell landing state

`ShellSnapshot.landing` is Core's single business answer for the shell root:
`Restoring` (no local projection yet: no Hosts, no retained last session and a
first authoritative load is in flight), `Revoked` or
`UpgradeRequired { error }` (from `AccessState`), `Unpaired` (signed out or no
usable active Host), `SignedIn` (Cloud account without a paired Host) and
`Paired { active_host_id, landing_session }`. The shell renders one root surface
from it and keeps only overrides Core cannot observe: pre-bridge Keychain or
configuration failures, the UI restore gate, modal presentation, deep links and
the shell-owned "no sessions" presentation state.

`active_host_id` is Core's active Host. After a load it is chosen in this order:
the still-valid current active Host, then the retained last session's Host, then
the configured default Host, then the first online Host, then the first Host. A
user pick through `SetActiveHost` remains authoritative, and a refresh never
drops a still-valid active Host.

`landing_session` (Policy A) is the direct cold-launch session: Core projects it
only while the retained last session belongs to the active Host, its row is
present in the active Host's session list and the row is still running or
waiting for confirmation. It is reconciled once per state transition in
`AppState::reconcile_landing`, so no session-list rows are embedded in the shell
snapshot and no shell re-derives the policy.

A Host connection that enters a terminal authority-loss state schedules one
deduplicated background shell refresh inside Core, so session revocation or Host
removal lands without a shell callback.

The same backoff is also woken when a Host's transport reports itself usable
again. That wake only interrupts the sleep: it never resets the counter, so a
flapping Host keeps its escalating delay. Only a proven handshake or an explicit
connectivity reset — `NetworkRestored`, or the cold-start/foreground reset for
the selected Host — clears it. `Resume` and `NetworkRestored` are the platform
entry points for foreground re-entry and connectivity regain; a cold launch is
`Bootstrap`'s job, so a shell must not dispatch `Resume` for the launch's own
start transition.

Shell reads are explicit: `load_shell` persists the device-access probe's
`/v1/hosts` result through the single Host-directory writer instead of issuing
a second identical read, `ShellLoadOptions::cache_first` skips `/client/me`
while still probing the directory, and `ShellLoadOptions::local_only` performs
no network call. The default `load_shell`/`RefreshShell` path keeps the fully
authoritative read, including `/client/me`; only the cold-start reads skip the
account check. For the session list, `LoadSessionsFor { host_id, cwd }` sets the
workspace filter and requests page one in one transition, so a filtered cold
start issues a single page query instead of loading an unfiltered page and
reloading it.

The app-state list paints cached rows itself and then reads the authoritative
page through Core's strict one-page remote read. A reload, and a reload whose
page fails, keeps the displayed rows and `Content` while surfacing the error
beside them; only an authoritative successful page replaces the window. The
public `sessions_page` projection keeps its documented CLI offline-cache
fallback, which app-state deliberately does not use because a synthetic cache
success would leave `showing_cached` set without an error and could trap the
list in a permanent "connecting" state.

## Stores

| Store | Owns | Snapshot highlights |
| --- | --- | --- |
| `ShellStore` | Auth/pairing, Hosts, active Host, landing state, recovery signals, retained operations, Cloud account, remote push journal projection, pending activity reminders | `AuthState`, `ShellLandingState` (including Core's active Host and the Policy A landing session), `HostRow[]`, `RecoverySignal[]`, retained/pending operations, `CloudSnapshot`, `PairingSnapshot`, `PushSnapshot`, `SessionAlertEvent[]` |
| `SessionListStore` | Host-scoped inventory, sort, filter, workspace grouping | sorted `SessionRow[]`, `WorkspaceGroupView[]`, cached/archived flags |
| `ConversationStore` | History + live merge, optimistic sends, queue, approvals, questions, the instance-level running-delivery preference, the page's cross-store display fields, the open session's activity phase | `generation` for the open lifecycle, `TimelineItem[]`, `LivePreview`, composer/delivery (including the effective running/idle modes), resolved `title`/`workspace_name`/`is_multi_agent`/`can_fork`, `next_attention_session: AttentionSessionTarget?`, `QueueView`, `ApprovalItem[]`, `QuestionsView`, `activity: ActivityProjection?` |
| `SessionManagementStore` | Active catalog/model, session-keyed inspection (display/details/model), Agents, create/fork/select, retained mutation outcome | `ModelCatalogView`, `ModelPickerView`, `EffectiveModelView`, `inspection` display/details/model projection, session detail/Agents, mutation states, `retained_mutation` |
| `AttachmentStore` | Verified downloads, export outcome, described metadata, the viewport prefetch queue and the verified local copy index | `AttachmentTransfer[]` with progress, verified result, stable `cache_key` and origin, attachment descriptors |
| `DiagnosticsStore` | Redacted capture and export | exact document text/bytes, the structured summary projected from the same captured facts, Host report, capture id, sizes, export path |
| `RemoteBrowserStore` | Host filesystem picker session: mode (multi-select reference or single directory), anchor (workspace/home/recent), current directory, entries, stateless pagination (`has_more`/`loading_more`), cross-directory selection, search query, filter, capability gate | `RemoteBrowserSnapshot`: `current_path`, `home_path`/`workspace_path`, Core-derived `breadcrumbs` (POSIX and Windows roots), `AppRemoteBrowserEntry[]`, `selected_paths`, `load_state` (idle/loading/loaded with truncation total/offline/permission-denied/failed), `can_create_folder`, `has_more`, `loading_more` |

`RemoteBrowserStore` is opened by the shell for one Host
(`OpenRemoteBrowser`) and owns every path rule: the Host lists (with stateless
offset pagination via `RemoteBrowserLoadMore` and explicit `RemoteBrowserRefresh`)
and searches, Core projects breadcrumbs for both `/` and `\` roots, derives the
offline and permission-denied states from typed failures, and fences a
superseded directory read or search with the shared operation fence. Multi-select
completion appends deduplicated remote references to the conversation draft;
single-directory completion projects the chosen path into `selected_paths`, which
the create sheet reads as the new session's working directory.

`SessionListStore` also owns the instance-scoped create-sheet seed. A confirmed
create records the request's `(agent_id, cwd)` for that Host in the instance's
own SQLite cache (`session_create_preferences`), and the snapshot projects
`create_agent_id`, `create_cwd` and `create_cwd_explicit_default`. The
remembered Agent is projected only while the Host still lists it, the directory
falls back to the recent-workspace suggestion, and an explicit "Use Agent
default" stays distinct from having no memory. Shells render this projection
instead of keeping a global preference of their own.

The same snapshot carries the whole session-list display projection, so a shell
never re-groups or re-orders rows: `SessionRow.pinned` marks the pinned active
section (rows are already sorted active-first), `agent_chips` is the
Multi-Agent filter row (the synthetic All chip keeps the stable
`sessions.filter.all` id and leaves its label to shell localization),
`project_sections` is the Projects-mode section list (`projects.all` for one
flat section, one section per checked Agent, `projects.other` for workspaces
whose Agent is not in the catalog), `recent_workspaces` is one deduplicated and
capped ordering per checked Agent for the create sheet, and
`connection_presentation` is the single connection badge. The badge is the one
display field that joins the shell store (Host monitor state), so Core
reconciles it once per transition after every store applied its change and
bumps the session-list revision only when the projected badge changes.

`SessionManagementStore` recomputes the model picker from the catalog and the
passive session model, so the "default effort is really `high`" class of bug is
decided once.

Remote push and session alerts are projections of Core-owned state, not shell
state. The durable push journal lives in the Cloud account secret document
(see [Core](core.md#device-push-and-session-activity)); the `ShellStore` watches
its content-free projection. `registration_ready` is true only while the
alert-registration leg is confirmed, and shells use it to suppress the local
fallback notification, so one alert is delivered once. The `ConversationStore`
derives the open session's `ActivityProjection` (phase, route key, start/update
times, pending count and labels), and `activity` reconciliation turns each
phase transition into one durable `SessionAlertEvent` on `ShellSnapshot` until
the shell acknowledges it. The event id and route key are deterministic
truncated SHA-256 values; pending events are bounded and trimmed oldest-first.
Shells render these values and never re-derive a phase or hash a route key.

One cross-slice limit remains visible here: Core derives the route key from the
Host fingerprint with a Host-id fallback while Hub always hashes the fingerprint,
so a cached Host row without a fingerprint can produce a different key on each
side. `pending_count` is now aligned across Core and Hub for question-batch
adapters (both count answerable batches whose content fits within the wire
budget).

A confirmed create/fork result is retained in `retained_mutation` independently
of the inspected management scope. A result that arrives after the user moved on
is therefore never reported as a failure: shells may open it, show a one-shot
notice, or ignore it, while the scoped `create`/`fork` display keeps its own
operation fence.

Fork and create do not rebind the inspected management scope: each mutates its
target and reports through its own fence and the retained result. Details and
model inspection for a session are projected into a session-keyed `inspection`
slot, independent of the active open conversation's scope, so inspecting
another session never displaces the composer's model or selection and no
shell-side restoration is needed.

Page snapshots are self-sufficient. The timeline screen used to join the open
conversation with the session list (`is_multi_agent`, the row's workspace
folder and Agent name), the management snapshot (the detail read's title) and
the shell (the persisted last-session title, Host status). Core now resolves
those fields on every transition and folds them into `ConversationSnapshot`:
`title`, `workspace_name`, `is_multi_agent` and `can_fork`, with the same
precedence the shell applied (visible switcher row, then the detail read, then
the persisted last session). The details sheet likewise used to join
`sessionRows` + `inspection` + `hosts` + `agents`; `AppSessionInspection.display`
now carries the resolved title, Host name, Agent name/origin, working
directory, instance/parent identity, status and timestamps. Both projections
are reconciled once per transition like the connection badge, and the store
granularity is unchanged: each page store still publishes only its own
snapshot.

The timeline snapshot also names the next session that needs the user.
`ConversationSnapshot.next_attention_session` is
`Some(AttentionSessionTarget { session, title })` while another session of the
active Host sits in `NeedsConfirmation` (its turn waits on a pending approval or
question batch), and `None` when the open session is the only one waiting.
Core selects it from the Host-scoped unfiltered `SessionListStore` inventory, so
the switcher's search, Agent/workspace and archived filters can never hide the
session that needs attention, and the result is deterministic: the most
recently updated row wins and ties break on ascending `session_id`. The
projection rides the same once-per-transition `ConversationDisplay` choke
point as the other display joins, and `set_display` bumps the conversation
revision only when the value actually changes, so unrelated transitions do not
republish the timeline. Known boundary, stated honestly: this reflects only the
current Host's already-loaded inventory. Core does not poll in the background
while the conversation page stays open, so a session that starts waiting after
the inventory was loaded appears once a later transition refreshes it.

`ConversationSnapshot` also carries the composer picker projection:
`completion: ComposerCompletionSnapshot?` (trigger, query, UTF-16 replacement
range, `Ready`/`Loading`/`HostOffline` status, items and `can_browse_host`),
`draft_local_uploads: AppDraftLocalUpload[]` (staging path, media type, size,
kind, thumbnail path and per-item upload state) and `draft_remote_refs:
AppDraftRemoteRef[]`. The unified trigger parser is Core-owned: `/` opens only
at the start of the draft with no whitespace or path separator before the caret,
so `/Users/...` never opens a command popup, while `@` opens after start-of-text
or whitespace. Committing a remote reference replaces the `@query` token with
the Host's workspace-relative display path (falling back to the entry's leaf
name when the Host cannot express one) and appends one deduplicated draft
reference; committing a skill
or parameterized command inserts `/<trigger> ` inline into the draft text for
further input; an instant command dispatches through the normal send pipeline.
`HostOffline` is projected only for a confirmed offline state, never during the
transient `Syncing` window.

Core owns the attachment bounds: five images of at most 4 MiB each and 8 MiB
total, five local files of at most 15 MiB each on the encrypted relay path (or
4 MiB total inlined on a deployment without a relay object store), and twenty
remote references. A Cloud send seals each local file with a fresh symmetric
key and publishes it as one Access relay object before `SendMessage`; the Host
downloads, decrypts, verifies `plaintext_sha256`/`plaintext_bytes` and stages
the bytes under its own session directory. A Direct/Standalone deployment sends
`inline_files` instead. `ResendMessage` and queued delivery retain the exact
payload metadata, and a reloaded draft reconciles each staged path against disk
and silently drops a file the OS reclaimed.

## Timeline display markers

`ConversationSnapshot.timeline` stays the raw merged history/live/optimistic
sequence: Core never folds work steps or reorders rows for a shell, so the CLI
JSON contract keeps the source order and toggling reasoning visibility needs no
Core round trip. Core projects the one pure semantic marker the transcript
needs: `TimelineItem.is_work_only` is true for a tool row, or for an assistant
message whose blocks are all reasoning/tool steps. That keeps iOS, Android and
the CLI on one classification rule; iOS folds a run of those items into a
single work-step disclosure and reads the marker instead of re-deriving it.

`turn_end` is deliberately not projected. It is a property of the folded
display sequence (a committed assistant row followed by a visible user row) and
of the live tail (`running` and an empty live preview), and the 5-minute time
divider baseline is the previous *visible* entry, which depends on the UI-only
`reasoningVisible` state. Those decisions stay in the shell display builder so
Core never stores a prefolding that would go stale when reasoning visibility
changes.

## Typed classifications

A shell never reconstructs a business classification from a string. The
projection carries typed enums for the classifications shells used to derive
themselves: `InstanceServiceKind`, `InstanceAccountState`,
`InstanceDeviceAccess`, `HostConnectionState`, `CloudHostAccess`,
`CloudClientDeviceState`, `AgentAvailability`, `RetainedMutationKind` and
`RetainedOperationKind`. The Cloud directory's access rule is one Core
function, `CloudHostAccess::classify`; the store projection applies it to every
row, so iOS, Android and the CLI cannot drift.

This is the Expand phase of Expand & Contract. Both mobile shells now read the
typed projection only (iOS since ARCH-09, Android's bridge in the same change),
so no permission or connection decision parses a legacy string. The legacy
string fields (`ShellSnapshot.service`/`account_state`/`device_access`,
`HostRow.connection_state`, `CloudDirectoryHostEntry.enrollment_state`/
`device_access`, and the retained-operation `kind`) stay in the snapshot
because `whalerein app --json` exposes them as the versioned CLI contract
(`whalerein/app-state/v1`); removing them would break that contract. They are
deprecated for shell reads and may only be dropped together with a CLI schema
version bump.

## Policies

| Policy | Decision |
| --- | --- |
| Delivery | Queue first when advertised; start-if-idle only while idle; steer only when advertised; a legacy peer gets queue + idle send, never steer. The effective running mode is the instance's configured running preference when the source advertises it, else the source's projected default, else queue; the effective idle mode is start-if-idle when advertised, else the projected default, else queue. Both rules live in `policy` and are read by the projection and `ResendMessage`. |
| Effective effort | An explicit choice wins; otherwise the model's catalog `default_effort`. |
| Catalog fingerprint | Stable structural identity; a selection is rejected as `stale_catalog` when the loaded catalog no longer contains it. |
| Timeline merge | Committed items ordered by authored time; optimistic items stay last; reconciliation prefers the committed `delivery_id`, then identical user text. A send-receipt promotion clamps to the newest committed timestamp and re-sorts; an authoritative committed echo re-sorts a replaced row to its authored position. |
| History | `Replacement` swaps the committed range but keeps optimistic items plus committed items that are absent from the page and authored at or after the page's newest timestamp (equal timestamps included); the empty-page authority rule is below. `Continuous` prepends older pages and dedupes by message id. |
| History authority | Only an online, complete empty replacement clears the committed window; cache, partial and suppressed-only empty pages preserve it. |
| Attachment commit | The staging commit is the linearization point. A cancel observed before it aborts without a file; a cancel that arrives after it is ignored and the transfer finishes `Completed`. A cancelled transfer keeps its generation fence so a restart fences the old task. A verified commit is also recorded in Core's persistent attachment index, and the next snapshot hydrates its local path into the matching attachment blocks. Because the commit enforces the 200 MiB LRU budget, the same transition re-reads the persistent index and forgets any copy whose row was just evicted, so no hydrated block keeps a local path to a deleted file. |
| Command lifecycle | Submitted → accepted → settled / uncertain / rejected, with optimistic bubble state kept in sync. |
| Deferred stop | A stop requested while a turn-starting send is queued, or while its command receipt is still outstanding, is deferred to that send's proof (accepted or recovered receipt, live commit, or an RPC failure whose send already committed). The proof claims the armed stop in the same transition (`claim_deferred_interrupt`: set `interrupting` and clear every deferred flag) and dispatches one interrupt RPC to the captured session and generation, so a second proof path cannot dispatch a duplicate stop. If the user switches conversations while the send is in flight, the arming is carried (bounded at 8, keyed by the submitting session, client/operation identity and origin generation) and the later accepted or recovered proof dispatches the stop to the submitting session, not the newly open one; a non-accepted, failed or non-converged send discards the carried arming, and closing the conversation drops carried stops. A committed message observed while another conversation is current, or a lost live event recovered from a history/cached baseline, is reconciled against carried stops by session-scoped proof; reopening the submitting conversation dispatches the proved stop once, and the proof is retained until the command lane settles so a later failure or non-proving recovery converges. A stop proved while its conversation was already open still waits for the command lane unless that conversation is reopened. A tap with no in-flight turn-starting send dispatches immediately; a tap while an interrupt is in flight is ignored. |
| Recovery | Pending commands, cache rebuild, authorization and revocation flags become shell signals. |

The effective-effort and effective-choice primitives are exposed by
`whalerein-core` so the rule exists once; the `app_state` module adds the name resolution
and the badge the picker renders.

## Raw mobile surface

`SessionManagementSnapshot` carries the Host-qualified session detail
(including its Source capabilities and `can_fork` flag), the visible/create Agent
rows, the create-support probe, the passive session model, and child details for a
confirmed fork. `AttachmentsSnapshot` carries descriptors, transfer progress and
the verified commit result, so an attachment reference outside the loaded
history window is described without a second cache. `ShellSnapshot` carries the
local send and pending control/pairing journals, the cold-launch cache evidence,
the last exact-message read, the remote push projection and pending session
alerts; the shared controller lists and recovers them under their original
identity without resubmitting.

`crates/core/src/ffi` (compiled only with the `ffi` feature) is the sole
UniFFI export shell (`WhaleReinMobile`). It owns `MobileAppController` (one
constructor, `open`, plus the deterministic `scenario`/`fixture` paths), the
foreign `SecretStore` and `CoreDiagnosticSink` interfaces with their bounded
dispatchers, the `app_config_*` document operations, `FfiError`, build
provenance (`core_revision`), `android_redirect_uri`, and the three stateless
policy wrappers (`delivery_modes`, `resolved_effort`, `resolved_effort_name`).
Nothing in that module decides behavior; it translates FFI values and keeps the
runtime alive.

Every app domain crosses the boundary through `AppAction` and the snapshots
above:

- `BeginAttachmentDownload`, `AttachmentTransfer`, `CancelAttachment`,
  `RecordAttachmentExport`, `EnsureAttachmentCached` (the idempotent
  automatic-download policy entry point) and `CancelQueuedAutoAttachment`;
- `LoadDiagnostics`, `RefreshDiagnostics`, `ClearDiagnostics` and
  `ExportDiagnostics`;
- `RecoverRetainedSend` (Settings/reconnect paths without an open
  conversation) and `ReadHistoryMessage` (one exact scoped reference);
- `SetDefaultRunningDelivery` (the shell forwards the preference it read from
  its own configuration; unscoped, so it applies with no open conversation) and
  `ResendMessage` (Core picks the delivery mode, submits the failed row's exact
  text including leading/trailing whitespace so the row match stays exact, and
  replaces the failed row only after a queued send is accepted, restoring a lost
  draft);
- `LoadCachedMessageCount` for cold-launch routing evidence;
- `SetPushRegistration`, `ClearPushRegistration`, `SetLiveActivityRegistration`
  and `AckSessionAlert` for the device push journal and activity reminders;
- `LoadRetainedOperations`, `RecoverPendingCommand`, `DescribeAttachment` and
  every session-management read.

The stores never expose raw Core messages, paths or transport records; the
projections carry only the fields a shell renders.

Host and Cloud-account reconciliation is part of the commit pipeline rather than
individual store updates: the mutation wrapper captures the Host set and Cloud
account generation before a change, derives removed Hosts once (including a Host
that stayed in the Shell but changed Cloud account), clears sibling projections
through one call, cancels removed-Host downloads after the state lock is
released, and publishes once. A store never clears another store's projections.

## Cloud domain

Cloud is a section of the shell projection rather than a seventh store:
`ShellSnapshot.cloud` carries the pending native sign-in attempt, the verified
account, the local sign-out state, the current app session, the account app
sessions, the computer directory and a scoped `AppError`. Every Cloud intent is
an `AppAction` (`CloudAuthStartFromInstance`, `CloudAuthStart`,
`CloudAuthStartAndroid`, `CloudAuthRecover`, `CloudAuthComplete`,
`CloudAuthCancel`, `RefreshCloudAccount`, `CloudSignOut`, `CloudAccountSessions`,
`CloudRevokeSession`, `CloudRevokeAllSessions`, `CloudDirectory`,
`CloudRevokeDevice`, `CloudRemoveHost`, `ConnectCloud`, `RevokeCloudHost`). The Rust controller
calls `CoreBackend`, applies the transition and decides when an expired session
clears the local account, when a remote sign-out stays pending, and when a
confirmed connect refreshes the directory. Attempt identity, PKCE material and
credentials never leave Core.

`CloudAuthStartFromInstance` carries no environment: Core reads the opened
instance's configured Cloud environment, validates it and projects it into
`CloudSnapshot.environment`, so an iOS shell never hard-codes `"production"`.
`CloudAuthStart { environment }` and `CloudAuthStartAndroid { environment }`
stay for clients that still pass one explicitly, and Core's
`cloud_auth_complete` remains the only OAuth `state` validator.

Beyond the records themselves, `CloudSnapshot` projects the Cloud *decisions*
a shell would otherwise re-derive:

- `phase` (`CloudPhase`: `signed_out`, `starting`, `signed_in`, `ending`) is
  the typed lifecycle state of the store identity; `logout_pending`
  distinguishes an `ending` account whose remote sign-out still needs
  confirmation.
- `directory_fresh` is set only by a directory read that belonged to the
  current account and was the newest read when it settled. A stale or failed
  read leaves the retained rows visible but clears the flag, so shells gate
  Host actions on it instead of tracking their own freshness.
- `landing` (`CloudLandingAction`) is the one rule
  `CloudLandingAction::classify_projected` over a projected directory: exactly
  one displayed-online computer with a confirmed grant opens directly, one
  displayed-online pairing-eligible computer connects through Core, and every
  other shape (zero or several displayed-online computers, or a sole
  displayed-online computer that is unavailable — including an unrecognized
  wire value) shows the picker. Shells perform the projected action only while
  `directory_fresh` is set. `ShellStore` recomputes `landing` after the Host
  connection overlay, so a locally offline/errored/connecting/reconnecting host
  is not treated as online by landing; `CloudStore`'s pre-overlay
  `classify` over raw presence remains only for the standalone Cloud projection.
- `removal_retry` (`CloudDeviceRemovalRetry` with `waiting`/`connecting`) is
  the device-quota connect retry Core owns end to end: a `ConnectCloud` failure
  on the workspace device quota remembers the computer, and a confirmed
  `CloudRevokeDevice` retries that connect once under an account-generation
  fence. The shell renders the block and issues only the removal.
- `directory[].display_state`, `directory[].displayed_online`, and
  `directory[].can_remove` are resolved once, where the Cloud directory and
  this device's Host projection are both available: cloud presence is
  authoritative only until the device has a connection snapshot for the
  computer, and from then on the connection (including `Connecting`,
  `Reconnecting`, and `ConnectionError`) wins. Shells render these projected
  fields directly instead of joining `ShellSnapshot.hosts`, and the removal
  affordance is offered exactly while the row is not displayed online.
- `CloudSnapshot.error_scope` is a typed `Option<CloudErrorScope>` enum
  (`auth`, `account`, `signout`, `sessions`, `revoke`, `directory`, `devices`,
  `connect`) so shells never match magic strings.

Cloud reads are ordered per screen. The directory, account-session list and
device list each begin an `OpFence` token in the same transition that starts the
read, and a success or failure applies only while that token is still current,
so an older same-account response cannot overwrite a newer result. A successful
session or device revocation advances the matching fence (a revocation
invalidates an in-flight session listing; a device revoke advances the device
fence before its post-revoke refresh), so a slow pre-revoke read cannot restore
a revoked row.

These fields are additive to the mobile contract; Android and the headless CLI
keep rendering the same actions and records.

## Pairing domain

Pairing is a section of the shell projection rather than a seventh store:
`ShellSnapshot.pairing` carries the pending prompt (`AppPairingPrompt` with the
normalized fingerprint, the advisory directory preview and the 120 s decision
deadline) and the terminal `AppPairingOutcome` (confirmed Host or stable
failure code). `AppPairingOutcome.failure` is the typed `PairingFailure`
classification shells render; `code` stays as the legacy stable token for
clients that still classify it. Four actions own the flow: `PairingSubmit`
(shell-facing; Core owns the invitation grammar), `PairingStart` (retained for
Android's invitation entry point), `PairingDecide` and `PairingCancel`.

`PairingSubmit { uri }` parses the invitation grammar — `whalerein:` links,
`https`/`http` links whose path names the pairing route, the `access`/`token`
query parameters, the token charset and length, and the optional `exp`
deadline — and publishes a parse failure as a terminal outcome with a typed
failure instead of returning a dispatch error. A valid URI starts the same
generation-fenced attempt as `PairingStart`; a submission while an attempt is
open reports `conflict`. Parsing is side-effect free and does not replace the
strict versioned wire parser inside the pairing facade.

Core's `connect_standalone` takes a synchronous decision callback, so dispatch
cannot run it inline. `PairingStart`/`PairingSubmit` start a generation-fenced attempt task
that hands the confirmed prompt to the shell through a channel, and
`PairingDecide` answers that prompt through a second channel. Dispatch returns
before the callback runs, and the task applies the prompt and terminal outcome
to the projection. An unanswered prompt is rejected after 120 s with a
`timeout` outcome; an attempt that never reaches a prompt is fenced after 20 s
so a retry is not reported as a conflict. `PairingCancel` rejects the pending
callback, aborts the attempt and publishes `cancelled` while the decision is
still pending. Once an approval has been handed to Core, the backend may already
be committing the device grant; `PairingCancel` is then refused with `conflict`
(leaving the attempt and prompt intact) so the commit publishes its real
success/failure outcome instead of a false `cancelled`. The same backend
contract is scripted by deterministic scenarios and fixtures, so prompt,
approve, reject, cancel and timeout run without a Host.

## Standalone hosts and mode isolation

`HostRow` projects a Host's identity, not just its connection: alongside
`display_name` and `online` it carries the `fingerprint` and, for a Standalone
Host, the `access_origin` of the self-hosted server it was paired through. Cloud
rows leave `access_origin` empty, and no store ever merges the two origins.

`AppAction::RemoveStandaloneHost { host_id }` is the single-host counterpart of
the Cloud domain's `CloudRemoveHost`. It removes one Host's pin, grant, live
observation and host-scoped cache rows, promotes another paired Host into the
primary slot, and leaves the instance installed. Removing the last Host returns
the instance to the unpaired state so the shell can offer Cloud or a fresh
self-hosted enrollment.

## Deterministic scenarios

`AppController::for_scenario(id)` builds a controller over an in-memory backend
with fixed data and a `FixedClock`. `scenario_by_id` / `scenario_summaries` are
the single scenario source for iOS Debug, previews, UI tests, the headless CLI
and Android bridge tests. Unknown ids fail with `unknown_scenario`.

## Headless CLI

`whalerein app …` drives this module directly. `--scenario <id>` needs no
profile, network or secret store:

```bash
whalerein app scenarios --scenario conversation.idle-ready
whalerein app snapshot --scenario conversation.idle-ready --json
whalerein app open session-idle --scenario conversation.idle-ready --json
whalerein app send "hello" --scenario conversation.idle-ready --json
whalerein app watch --scenario conversation.idle-ready --json
```

`--json` prints `{"schema":"whalerein/app-state/v1","snapshot":…}` where
`snapshot` is the exact `StoreSnapshot` document the mobile projection exposes.
Without `--scenario`, the controller drives the selected profile's Core through
`LiveCoreBackend`.

## Attaching without observing

`AppAction.AttachSession` binds a session to the conversation store for
auxiliary reads (queue, model catalog, wait) without loading history or opening
a conversation observation. Both mobile clients now drive conversations through
`OpenConversation`; `AttachSession` remains for headless and test callers that
only need the around-the-conversation stores. It never opens an observation.

## Exported policy helpers

Three stateless helpers are exported through the mobile binding so a shell can
resolve a display value before a session exists:

- `delivery_modes(supports_queue, supports_start_if_idle, supports_steer,
  running)` — the same delivery rule the projection uses;
- `resolved_effort(default_effort, choice_effort)` — explicit choice wins over
  the model's catalog default;
- `resolved_effort_name(effort_ids, effort_names, default_effort, choice_effort)`
  — the same rule projected to a display name.

iOS `ModelEntry` uses them instead of re-deriving the rule; the architecture
gate's session-management policy violations are gone.

## UniFFI component

The exported records derive `uniffi::Record` / `uniffi::Enum` behind the `ffi`
feature; `crates/core` declares the single `WhaleReinMobile` UniFFI component
at the crate root, so both mobile clients consume the Rust values directly with
no hand-written mirror and no separate bindings crate.

- **iOS**: `crates/core/scripts/build-xcframework.sh` emits one static
  XCFramework (`WhaleReinMobile.xcframework`, C module `WhaleReinMobileFFI`)
  and one generated Swift source (`WhaleReinMobile.swift`), compiled into the
  `WhaleReinMobile` target.
- **Android**: `apps/android/core-bridge/build.gradle.kts` compiles
  `whalerein-core` (`libwhalerein_core.so`) and generates one Kotlin package
  (`com.whalerein.android.corebridge`) via `crates/core/uniffi.toml`;
  `:core-bridge` adds `appstate/AppControllerBridge.kt` (StateFlow snapshot +
  SharedFlow deltas).
- **Tests**: `WhaleReinTests/AppStateBridgeTests` and
  `:core-bridge` `AppControllerBridgeTest` run the deterministic scenarios
  through the real native library.

## Testing

Unit tests cover every store transition, policy table, merge rule and the
controller journeys over deterministic scenarios. The module is measured as part of
`whalerein-core`, which targets ≥90% line coverage; run
`./repo test core --coverage`.
