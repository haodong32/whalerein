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

## Two update channels

- **Snapshot channel** (`StoreSnapshot`): one document per store, each with its
  own `revision`. A shell re-renders only the store whose revision changed.
- **Delta channel** (`LiveDelta`): streaming output addressed by
  `(attempt_id, block_id)`, plus tool, queue, approval and attachment updates.
  Deltas never retransmit a message list.

`AppEvent` carries both; `AppObserver` (foreign callback) and a Tokio broadcast
receiver expose the same stream to platforms and to Rust consumers such as the
CLI.

## Stores

| Store | Owns | Snapshot highlights |
| --- | --- | --- |
| `ShellStore` | Auth/pairing, Hosts, active Host, recovery signals, retained operations, Cloud account | `AuthState`, `HostRow[]`, `RecoverySignal[]`, retained/pending operations, `CloudSnapshot`, `PairingSnapshot` |
| `SessionListStore` | Host-scoped inventory, sort, filter, workspace grouping | sorted `SessionRow[]`, `WorkspaceGroupView[]`, cached/archived flags |
| `ConversationStore` | History + live merge, optimistic sends, queue, approvals, questions | `TimelineItem[]`, `LivePreview`, composer/delivery, `QueueView`, `ApprovalItem[]`, `QuestionsView` |
| `SessionManagementStore` | Catalog, effective model badge, details, Agents, create/fork/select | `ModelCatalogView`, `ModelPickerView`, `EffectiveModelView`, session detail/Agents, mutation states |
| `AttachmentStore` | Verified downloads, export outcome and described metadata | `AttachmentTransfer[]` with progress and verified result, attachment descriptors |
| `DiagnosticsStore` | Redacted capture and export | exact document text/bytes, Host report, capture id, sizes, export path |

`SessionManagementStore` recomputes the model picker from the catalog and the
passive session model, so the "default effort is really `high`" class of bug is
decided once.

## Policies

| Policy | Decision |
| --- | --- |
| Delivery | Queue first when advertised; start-if-idle only while idle; steer only when advertised; a legacy peer gets queue + idle send, never steer. |
| Effective effort | An explicit choice wins; otherwise the model's catalog `default_effort`. |
| Catalog fingerprint | Stable structural identity; a selection is rejected as `stale_catalog` when the loaded catalog no longer contains it. |
| Timeline merge | Committed items ordered by authored time; optimistic items stay last; reconciliation prefers the committed `delivery_id`, then identical user text. |
| History | `Replacement` swaps the committed range but keeps newer live items; `Continuous` prepends older pages and dedupes by message id. |
| Command lifecycle | Submitted → accepted → settled / uncertain / rejected, with optimistic bubble state kept in sync. |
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
local send and pending control/pairing journals, the cold-launch cache evidence
and the last exact-message read; the shared controller lists and recovers them
under their original identity without resubmitting.

`crates/core/src/ffi` (compiled only with the `ffi` feature) is the whole
UniFFI export shell. It owns `MobileAppController` (one constructor,
`open`, plus the deterministic `scenario`/`fixture` paths), the foreign
`SecretStore` and `CoreDiagnosticSink` interfaces with their bounded
dispatchers, the `app_config_*` document operations and `FfiError`, which wraps
`AppError` so the boundary has exactly one failure type. Nothing in that module
decides behavior; it translates FFI values and keeps the runtime alive.
`crates/mobile-bindings` keeps only the `WhaleReinMobile` UniFFI component
(build provenance, the pinned Android redirect URI and three stateless policy
wrappers) and re-exports the Core surface.

Every app domain crosses the boundary through `AppAction` and the snapshots
above:

- `BeginAttachmentDownload`, `AttachmentTransfer`, `CancelAttachment` and
  `RecordAttachmentExport`;
- `LoadDiagnostics`, `RefreshDiagnostics`, `ClearDiagnostics` and
  `ExportDiagnostics`;
- `RecoverRetainedSend` (Settings/reconnect paths without an open
  conversation) and `ReadHistoryMessage` (one exact scoped reference);
- `LoadCachedMessageCount` for cold-launch routing evidence;
- `LoadRetainedOperations`, `RecoverPendingCommand`, `DescribeAttachment` and
  every session-management read.

The stores never expose raw Core messages, paths or transport records; the
projections carry only the fields a shell renders.

## Cloud domain

Cloud is a section of the shell projection rather than a seventh store:
`ShellSnapshot.cloud` carries the pending native sign-in attempt, the verified
account, the local sign-out state, the current app session, the account app
sessions, the computer directory and a scoped `AppError`. Every Cloud intent is
an `AppAction` (`CloudAuthStart`, `CloudAuthStartAndroid`, `CloudAuthRecover`,
`CloudAuthComplete`, `CloudAuthCancel`, `RefreshCloudAccount`, `CloudSignOut`,
`CloudAccountSessions`, `CloudRevokeSession`, `CloudRevokeAllSessions`,
`CloudDirectory`, `ConnectCloud`, `RevokeCloudHost`). The Rust controller calls
`CoreBackend`, applies the transition and decides when a revoked or expired
session clears the local account, when a remote sign-out stays pending, and
when a confirmed connect refreshes the directory. Attempt identity, PKCE
material and credentials never leave Core.

## Pairing domain

Pairing is a section of the shell projection rather than a seventh store:
`ShellSnapshot.pairing` carries the pending prompt (`AppPairingPrompt` with the
normalized fingerprint, the advisory directory preview and the 120 s decision
deadline) and the terminal `AppPairingOutcome` (confirmed Host or stable
failure code). Three actions own the flow: `PairingStart`, `PairingDecide` and
`PairingCancel`.

Core's `connect_standalone` takes a synchronous decision callback, so dispatch
cannot run it inline. `PairingStart` starts a generation-fenced attempt task
that hands the confirmed prompt to the shell through a channel, and
`PairingDecide` answers that prompt through a second channel. Dispatch returns
before the callback runs, and the task applies the prompt and terminal outcome
to the projection. An unanswered prompt is rejected after 120 s with a
`timeout` outcome; an attempt that never reaches a prompt is fenced after 20 s
so a retry is not reported as a conflict. `PairingCancel` rejects the pending
callback, aborts the attempt and publishes `cancelled`. The same backend
contract is scripted by deterministic scenarios and fixtures, so prompt,
approve, reject, cancel and timeout run without a Host.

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

## UniFFI components

The exported records derive `uniffi::Record` / `uniffi::Enum` behind the `ffi`
feature; the Core crate declares its own `WhaleReinAppState` component through
its `ffi` feature, so both
clients consume the Rust values directly with no hand-written mirror.

- **iOS**: `crates/mobile-bindings` re-exports the controller and types, and
  `build-xcframework.sh` emits two static frameworks
  (`WhaleReinMobileFFI`, `WhaleReinAppStateFFI`) plus `WhaleReinAppState.swift`.
  Both generated Swift files compile into the `WhaleReinMobile` target, which is
  why the exported type names avoid the legacy `*View` names.
- **Android**: the same host library produces
  `com.whalerein.android.corebridge.WhaleReinMobile` and
  `uniffi.WhaleReinAppState.WhaleReinAppState`; generated Kotlin imports the
  second package directly, and `:core-bridge` adds
  `appstate/AppControllerBridge.kt` (StateFlow snapshot + SharedFlow deltas).
- **Tests**: `WhaleReinTests/AppStateBridgeTests` and
  `:core-bridge` `AppControllerBridgeTest` run the deterministic scenarios
  through the real native library.

## Testing

Unit tests cover every store transition, policy table, merge rule and the
controller journeys over deterministic scenarios. The module is measured as part of
`whalerein-core`, which targets ≥90% line coverage; run
`./repo test core --coverage`.