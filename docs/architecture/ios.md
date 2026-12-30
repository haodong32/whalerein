# iOS client architecture

The client is a SwiftUI app that talks to Core through the `WhaleReinMobile`
UniFFI binding. This document is the map an agent or reviewer reads before
changing it. Rules for day-to-day edits live in
[`apps/ios/AGENTS.md`](../../apps/ios/AGENTS.md).

## Layer map

```
App/            WhaleReinApp, AppEnvironment, AppRuntime, AppRouter, lifecycle and activation coordinators
Bridge/         AppStateBridge, Core-backed service methods, shell projections
Debug/          ScenarioCatalog, StateGallery and developer tools (Debug only)
Domain/         lightweight client values, activation/bootstrap errors, invitation parser, secret stores
Features/       transition notes only; legacy feature code is removed
Fixtures/       deterministic fixtures driven by a Scenario (#if DEBUG)
Platform/       logging, imaging, keyboard, background execution, notifications and Live Activity adapters
Presentation/   @Observable sheet models, presentation helpers, L10n and Markdown support
StreamMarkdown/ explicit-part Markdown renderer (see its README)
Views/          SwiftUI screens, sheets and reusable rows
Resources/      Localizable.xcstrings and Assets.xcassets
```

Core owns business state; the Swift tree renders projections and dispatches
`AppAction` values. The thin-shell contract is enforced by
`apps/ios/scripts/architecture_gate.py --thin-shell` in CI:

- No Swift code lives under `Features/`, and no Swift file declares delivery,
  effort, catalog-fingerprint or history-merge policy.
- A view must not reference a service protocol, call a service, or use `as?`.
- No Swift file uses `@Environment(AppModel.self)` or `-ui-*` launch flags other
  than `-ui-scenario`.
- Only `Platform/Imaging/` decodes image files.
- `Debug/` types are referenced only inside `#if DEBUG` or `Debug/`.
- File budgets and the `AppRuntime` group budget are enforced per the rules in
  [`apps/ios/AGENTS.md`](../../apps/ios/AGENTS.md).

## Generated records and errors

The shell consumes Core's UniFFI records directly: `CloudSignInModel` reads
`CloudSnapshot` (phase, account, directory freshness, landing action, devices
and removal retry) and drives `CloudAuthStart`/`CloudAuthComplete`/
`CloudAuthRecover`/`CloudAuthCancel`, offering Cancel only while the phase is
cancellable (`starting` or `authorizing`). `AccountSettingsModel` reads
`ShellSnapshot` (`serviceKind`, `accountPhase`, `deviceAccessState`,
`defaultHost`). There is no hand-written Cloud or instance-status mirror type
and no `CloudAccountService` / `InstanceStatusService` protocol.

Every error Core reports is the generated `ErrorCode`. Its one presentation
mapping is `ErrorCode.errorKey(surface:)` in
`Presentation/L10nKeys.swift`, which owns the Cloud sign-in/service wording
switch. Only failures that can happen before a controller exists keep a shell
type: the three-case `BootstrapError` (`keychainUnavailable`,
`configuration`, `bridgeUnavailable(code)`) in `Domain/BootstrapError.swift`.
Shell guards that raise the same vocabulary wrap the generated code in
`ShellError`; runtime and model properties carry `ErrorCode?`, never a Swift
copy of the Core enum.

Boundaries are enforced by `apps/ios/scripts/architecture_gate.py` in CI, not by
separate Swift modules. The project uses file-system synchronized groups, so a
new file under `WhaleRein/` is part of the app target automatically.

## State ownership

| State | Owner | Lifetime |
| --- | --- | --- |
| Activation, instance switching, generation fence | `AppRuntime` | process |
| Navigation, presented route | `AppRouter` | process |
| Injected OS seams (clock, background execution, notifications, Live Activity) | `AppEnvironment` | runtime |
| Page projections | `AppStateBridge`, applying Core snapshots and deltas | process |
| Platform-local sheet state | `Presentation/<X>Model` | screen model |
| Core truth (queue order, approvals, authorization) | Core | process |

Where a screen keeps platform-local state (sheet, alert, permission or export),
it is one `Equatable` value with enum dimensions, so illegal combinations cannot
be constructed. There is no second DomainState/ScreenState layer: Core is
authoritative and the screens are 1:1, so a second layer would add reconciliation
without a consumer.

Cross-platform business state lives in `crates/core/src/app_state`.
`AppStateBridge` applies controller snapshots and deltas directly to
`@Observable` properties, and SwiftUI views render those projections without a
parallel Swift state machine.

The shell is a pure consumer of that push. An action helper forwards the intent
and returns; it never re-reads a store to see the result, and no consumer polls
the projection. The snapshot Core publishes during a dispatch is applied before
that dispatch resumes, so a helper that returns a post-dispatch value reads the
snapshot directly. A caller that must wait for a projection published later
waits for that push through a one-shot continuation
(`waitForPushedProjection`) instead of spinning on
`Task.yield()`/`Task.sleep`. The only retained synchronous read is the
open-conversation generation a scoped action captures *before* it dispatches,
where no push is guaranteed to have landed yet.

Each page snapshot is self-sufficient: a view reads one store snapshot and never
joins another store for display data. `SessionListSnapshot` carries the pinned
row flag, the Multi-Agent chips, the project sections, the recent create-sheet
workspaces and the connection badge; `ConversationSnapshot` carries the resolved
title, workspace folder, Multi-Agent flag and fork affordance; and
`AppSessionInspection.display` carries the details sheet's title, Host, Agent,
folder, identity and status. Core reconciles the cross-store display fields once
per transition, so the shell has no defensive fallbacks or "last non-empty
value" rules of its own.

## Feature shape

```
Bridge/
  AppStateBridge.swift          MobileAppController snapshots/deltas -> @Observable
  AppStateBridge+Conversation.swift  conversation actions & timeline projection
  AppStateBridge+Sessions.swift session list, grouping & management actions
Views/
  ConversationView.swift        renders AppStateBridge snapshot state only
```

File budgets: `*View.swift` ≤ 300 lines, `*Model.swift` ≤ 500 lines,
`*Coordinator.swift` ≤ 800 lines, and the `AppRuntime` activation group
(`AppRuntime.swift` plus every `AppRuntime+Feature.swift` extension) ≤ 1,200
lines. Each budget covers the whole file group: a split into
`<Name>View+Feature.swift` or `<Name>Model+Feature.swift` extension files is
counted together with the base file, and the architecture gate reports one
grouped violation against the base path. Groups that predate the rule are frozen
in the gate allowlist and must shrink as each type is split into files that fit;
`AppRuntime` and coordinator budgets are not allowlistable, so they are enforced
only by decomposing the type into coordinator and helper types that take the
runtime as an explicit dependency.

## Conversation history and viewport

Opening a conversation starts a paged Core observation. The typed snapshot
supplies recent rows, their provenance and an optional older-page continuation.
The session service preserves the producer's watch scope through polling.
The conversation model applies snapshots and live updates and makes independent
older-page reads when the reader approaches the older edge. It fences those
requests by traversal so a replaced window cannot receive an old page.

The persistent transcript reports geometry and reader intent. It follows the
bottom while the reader is there and keeps the current offset while reading
earlier messages; history prepends, send receipts, question changes and
keyboard or composer changes share this viewport policy.

`Views/TranscriptScrollAnchor.swift` owns that intent as one explicit
four-state machine (`awaitingInitialLayout`, `pinnedToBottom`,
`jumpingToBottom`, `readingHistory`) plus the single bottom-convergence
primitive: lay out, align the last row's bottom, then force the exact bottom
offset. Only reader interaction leaves the bottom; once pinned, any viewport,
content-size, adjusted-inset, append or live-growth change converges back, for
idle and running sessions alike. The collection view funnels `bounds.size`,
`contentSize.height` (including `0 -> non-zero`) and
`adjustedContentInsetDidChange()` into one geometry hook, so a self-sizing row
or a mounting composer cannot strand the transcript above the bottom.

`Views/TranscriptDisplayBuilder.swift` is the pure projection — work-step
folding, time dividers, turn-end flags, row identity and fingerprint diffing —
with no UIKit dependency, so it is unit-testable without a render loop.
Command status has its own identity. A committed message settles a pending
presentation row only when the command has an authoritative association.
An accepted send keeps its local row while that association is absent.
A Source delivery ID can associate the receipt with a committed user row
whose canonical message ID differs. The association works with either
arrival order and is scoped to the selected session.

A user row's context menu copies the message, selects its text, or seeds the
Core-owned draft: the shell writes `AppStateBridge.draftText`, calls the
debounced save and focuses the composer, and never owns draft state itself.
The approval detail sheet gives the review action and target rows the same
one-tap copy through the shared `CopyFeedback` state that every other copy
control uses.

Core bounds the resident transcript window (1,000 items or 4 MiB of block
text). Older pages stop loading once the window is full; the snapshot reports
`window_capped` so the header explains the stop instead of offering an action
that would be refused. Live commits still enter the window, so the newest
content is never dropped.

## Images

`Platform/Imaging/ImagePipeline.swift` is the only code allowed to decode an
image file. It downsamples through ImageIO to the requested display size,
decodes off the main thread, shares one in-flight decode per file and size,
and bounds the cache by decoded bytes (48 MiB across thumbnails, inline images
and the viewer). `cachedImage(at:fitting:scale:)` is a memory-only synchronous
lookup with zero disk I/O, so a cached attachment paints its first frame
immediately instead of flashing a placeholder, and `fullImage(at:maxPixel:)`
feeds the viewer with a hard pixel cap under the same single-flight, purge
generation and memory-warning fencing. Views render `AttachmentThumbnail` or an
inline image; they never decode. The `image-io-boundary` architecture-gate
rule rejects direct `UIImage(contentsOfFile:)`, `UIImage(data:)`,
`CGImageSource*` or `AsyncImage` use anywhere else, so a full-resolution decode
cannot return to a cell body.

Attachment bytes themselves are Core's: the runtime computes
`Library/Caches/WhaleRein/<instance>/attachments` in
`Domain/AppStorageLocations`, creates it with `FileProtectionType.complete` and
hands that absolute, purgeable directory to `MobileAppController.open` once per
launch. Core owns every file in it, the `attachment_cache` metadata rows, the
200 MiB LRU and the self-heal of reclaimed files, and it hydrates the verified
local path into the attachment blocks of the conversation snapshot. The shell
also sweeps that directory on identity exit and prunes directories of instances
the configuration document no longer lists. `NetworkTierMonitor` maps
`NWPathMonitor` to the two Core tiers (Wi-Fi/unmetered and
cellular/low-data/expensive); Core alone owns the byte thresholds and the
queue.

User messages keep the existing gray bubble with compact attachment cards
(`Views/AttachmentBlockView`, forwarding `cacheKey` so cached user attachments
also reuse verified local copies). Assistant rows render images in original
block order through `Presentation/MessageDisplaySegment` (consecutive bitmap
blocks become a gallery segment), `Views/InlineImageAttachmentView` (fixed frame
locked before decode, progress, manual-download capsule, retry and unavailable
placeholders) and `Views/InlineImageGalleryView` (2, 3 and 4+ grids with a `+N`
overlay). A tap opens the native `Views/ImageLightboxView` full-screen pager,
which supports pinch/double-tap zoom, drag-down dismissal, saving to Photos
through the add-only `NSPhotoLibraryAddUsageDescription` and sharing the
verified local file. Tool-result images stay folded inside the tool row and
render in `Views/ToolAttachmentStripView` when the row is expanded. Attachment
values are never captured as stale state: inline views read the current block
payload directly and file cards key view identity on the stable `cache_key`
while refreshing occurrence fields in place, so a refreshed history handle
cannot leave a stale `attachmentRef` behind or dismiss an open preview sheet. A rejected ensure (host gone, or a
client without a cache directory) falls back to a retry capsule instead of a
permanent loading ring. Inline Markdown image spans with an http(s) reference
stay tappable links even inside lists, quotes and headings; non-http references
are inert alt text. File (non-bitmap) attachments are explicit, manual Core
requests too: the compact card asks Core to cache the content key and opens the
verified local path in QuickLook/`AttachmentPreviewSheet` (no shell-side staging
directory). `WhaleReinUITests/AttachmentInteractionUITests` drives this path
against the Debug `conversation.inline-images` scenario, whose fixture downloads
materialize deterministic PNG bytes so the real ensure, hydrate and viewer
gestures run without a Host.

## Composer attachments and the picker surface

The composer is a thin renderer of two Core projections:
`ConversationSnapshot.completion` (the unified `/` and `@` popup) and
`ConversationSnapshot.draft_local_uploads` / `draft_remote_refs` (the draft tray
embedded inside the Liquid Glass input pill). The shell forwards the draft text
and the UTF-16 caret offset to Core with `UpdateComposerCursor`; Core decides
whether a trigger is open, what matches, and what a committed item does to the
draft (skills and parameterized commands insert inline `/<trigger> ` text).
Choosing a completion dispatches `ApplyComposerCompletion`, and a remote Host
path is opened through `RemoteBrowserSnapshot` / `OpenRemoteBrowser` (with
pull-to-refresh via `RemoteBrowserRefresh` and stateless pagination via
`RemoteBrowserLoadMore`) rather than a shell-owned file browser.

Presentation stays in `Views/ComposerAttachAnchorView`,
`ComposerDraftTrayView`, `ComposerCompletionPopupView`,
`RemoteFileBrowserView` and `RemoteFileBrowserHeaderView`, which consume the
display enums in `Views/ComposerPickerModels.swift`. `Bridge/AppStateBridge+Picker.swift`
maps the Core records into those enums, so a view never sees a UniFFI type
directly and no picker policy lives in Swift. The remote browser header renders
Core's projected breadcrumb trail, so a Windows Host's drive letter and `\`
separators need no shell-side path parsing.

Local bytes are staged by `Platform/Staging/LocalUploadStaging.swift`, which
copies a `PhotosPickerItem`, camera capture, a pasted `UIPasteboard` image or a
security-scoped `.fileImporter` URL into
`Application Support/UploadStaging/` with `completeFileProtection` and
`isExcludedFromBackup`. An oversized photo is re-encoded to the 4 MiB image
bound only through `ImagePipeline`; the shell never decodes the file itself.
Staged paths are handed to Core with `StageLocalUpload`, which owns the prompt
bounds, the draft projection and the eventual inline or encrypted-relay
delivery. An accepted send clears the Core draft and best-effort removes the
staged file; a startup sweep drops orphans that no Core draft references.
Remote drafts re-read a Host path instead of copying bytes.

## App shell

- `AppEnvironment` is the only assembly point: service factory, preferences
  factory, configuration store, clock, UUID source, app version, scenario.
  Feature models receive their dependencies explicitly.
- `AppRuntime` owns the current instance, the monotonic `activationGeneration`
  fence, scene transitions and the runtime group. A rebuild replaces the group
  and increments the fence, so a late result from the old group is dropped.
- The root surface is derived in one pure function from Core's
  `ShellSnapshot.landing` plus the overrides Core cannot observe: revoked or
  upgrade (including a terminal local transition), pre-bridge Keychain or
  configuration failures, the launch-restore spinner gate, deep-link intent,
  the shell-owned "no sessions" presentation state and the Standalone pairing
  container. iOS does not keep a second root state machine: the paired root, the
  active Host, the Policy A landing session and the paused-conversation resume
  all come from Core. `SetActiveHost` forwards a user Host change, and the
  transient UI Host selection is only presentation.
- `AppRouter` owns navigation only.
- Cross-feature coordination goes through `AppRuntime` events, never through
  feature-to-feature references or shared mutable singletons.

## Standalone pairing container

`AppRuntime+Standalone.swift` owns one optional `StandalonePairingFlowSession`.
On Cloud it prepares the Standalone instance config and opens a temporary bridge
without persisting `active_instance`; on Standalone it reuses the active bridge.
Only a confirmed Core pairing reaches `switchInstance`, which materializes
before opening the bridge and persists the selection only after a usable bridge
exists. The completed flow is held on screen for a brief confirmation before the
container is detached, so the scan ends on the "Paired" card rather than a bare
spinner; the hold precedes teardown and activation, and Core's pairing projection
is consumed exactly once so it cannot begin a second activation switch. Pairing
is projection-driven: the runtime reconciles `ShellSnapshot.pairing.outcome` (including the temporary bridge's own
projection) and only a confirmed `host_id` reaches that path.
`Presentation/StandalonePairingFlowModel.swift` owns the shell-only duties
(temporary bridge handoff, CA drawer, scanner session, local link queue) and
forwards `PairingSubmit`/`PairingDecide`/`PairingCancel`; its one intent surface
leaves the invitation grammar, the attempt and the typed failure in Core. The
scanner's AVFoundation session sits behind the `QRCodeCapturing` protocol and the
pure `QRPayloadRecognizer` so recognition and debouncing are testable without
camera hardware. Identity-loss transitions discard the session with the identity
that opened it.

## Scenario workflow

`Scenario` is the single definition of a debuggable state: launch overrides,
fixture behavior, presentation overrides and destination entry.

- UI tests launch with `-ui-scenario <id>`.
- The Debug state gallery (conversation toolbar → grid icon) lists the catalog,
  searches it, applies a scenario by rebuilding the runtime group, and opens its
  entry.
- SwiftUI previews build the same scenario through `TestSupport`.
- Ids are stable. Changing an id is a breaking test change.

Adding a scenario: add one entry to `Debug/Scenario/ScenarioCatalog.swift` with
a unique id, a category, notes that say what it verifies, and an owner. Do not
add a second list of states in a test.

Cleanup: scenarios without a referencing test or a human owner are removed each
quarter; the catalog is the only list to edit.

## Logging and diagnostics

One facade, `Platform/Logging/AppLog.swift`, wraps `os.Logger` per category and
the persistent `AppLogStore` (2 MB memory ring, 5 MB current + 5 MB rotated
JSONL, 7-day bound, complete file protection, backup exclusion). Records are
redacted before they are written: only allowlisted field names, identifiers
hashed or truncated, no message contents or payloads.

Core already owns a bounded redacted diagnostic journal. The binding exposes it
as a flat `DiagnosticEventView`; `CoreDiagnosticBridge` forwards it into the same
store with the Core trace id.

Export is explicit: Settings writes a redacted snapshot to an app-private staging
file and opens the system share sheet. Nothing is uploaded automatically.

## Test layers

| Layer | Scope | Does not depend on |
| --- | --- | --- |
| Core policy | cross-platform state transitions, invariants and projections (Rust tests) | Swift UI |
| State | platform model reducers and Core-facing projections | service, UI |
| Model | intent orchestration, error mapping, activation/fencing | UI, Core |
| Contract | same script against Live and Fixture projections | UI |
| UI | one flow per scenario through `-ui-scenario` | fixtures only, no network |
| Integration | real Core and the local Cloud stack | production |

`TestSupport` provides shared fakes so tests, previews and the gallery use one
construction path.

## Where does this belong?

| Change | Place |
| --- | --- |
| A new screen or a screen state | `Views/`, plus `Presentation/<Name>Model.swift` when the screen owns platform/sheet state |
| A rule two or more screens share | Core `crates/core/src/app_state` when it is cross-platform business policy; a `Bridge/` projection when it only shapes Core snapshots for display |
| A service contract | Core's UniFFI surface and an injected seam in `AppEnvironment`/`Platform/`; never a protocol consumed directly by a view |
| A Core/UniFFI adapter | `Bridge/` |
| A reusable button, row, empty state | `Views/` (there is no separate design-system module) |
| A debuggable state | `Debug/Scenario/ScenarioCatalog.swift` |
| A new log event | call `AppLog` with an allowlisted field set |

## Commands

```bash
./repo test ios-unit --only AppStateBridgeTests
./repo test ios-unit --only AppLogStoreTests
./repo test ios-ui --only ScenarioSmokeUITests
python3 apps/ios/scripts/architecture_gate.py --thin-shell
apps/ios/scripts/release-surface-scan.sh
```

Focused tests first; full plans only for acceptance.

## Review checklist

- [ ] Cross-platform business state and transitions stay in Core; Swift forwards
      `AppAction` values instead of mirroring or re-deriving the rule.
- [ ] Platform-local state (sheet, permission, export) is one `Equatable` value
      with enum dimensions, and its reducer is the only mutation path.
- [ ] The view renders projected state and forwards intents; it has no service
      reference and no `as?` probe.
- [ ] No `Features/` code or cross-feature import; a shared display rule lives
      in `Bridge/` or `Presentation/`, a shared policy lives in Core.
- [ ] A new scenario state is reachable from the Rust scenario catalog.
- [ ] Log records use allowlisted fields and carry a correlation id.
- [ ] Debug-only code is under `Debug/` or `#if DEBUG`.
- [ ] Focused tests cover the new transition and pass.

## Thin-shell contract

Cross-platform client policy moved to Core's `app_state` module: delivery choice,
effective model/effort, catalog fingerprint and staleness, history/live merge,
optimistic-send reconciliation, approval and question transitions, and recovery
signals. The Swift layout keeps only four responsibilities:

1. **Platform injection** — Keychain `SecretStore`, OSLog `DiagnosticSink`,
   storage roots.
2. **System interaction** — pickers, share sheet, clipboard, notifications,
   scene lifecycle.
3. **Views and localization** — SwiftUI rendering, `Localizable.xcstrings`,
   Markdown layout.
4. **A thin bridge** — forward `AppController` snapshots/deltas to an
   `@Observable`, send `AppAction` values on user input.

No Swift file may declare delivery/effort/fingerprint/merge policy, and the
legacy `Features/` tree is removed. `Presentation/*Model.swift` and `Domain/`
may still hold platform-facing sheet state and generated-record helpers, but
they must not recreate Core business rules. `architecture_gate.py --thin-shell`
runs in CI and passes on the current tree:

```bash
python3 apps/ios/scripts/architecture_gate.py --thin-shell
```

The same Rust scenarios back iOS Debug, previews, UI tests and
`whalerein app --scenario`, so a screen can be reproduced without a simulator.

`AppRuntime` owns a shared `AppStateBridge`; opening a conversation
dispatches `OpenConversation`, which owns Core's single conversation
observation. `WhaleRein/Bridge/AppStateBridge.swift` is the typed seam: it
subscribes to `MobileAppController`, stores the immutable store snapshots,
applies `LiveDelta` values for the streaming reply, and dispatches `AppAction`
values. The generated `WhaleReinMobile.swift` and `WhaleReinMobile.xcframework`
(built directly from `crates/core` with `--features ffi`) provide the single
`WhaleReinMobile` Swift module.

## Session activity, Live Activity and notifications

Core derives one denormalized activity projection per open conversation and
publishes it on `ConversationSnapshot.activity`; it also publishes the pending,
de-duplicated reminder queue on `ShellSnapshot.sessionAlerts`. Swift never
re-derives a phase, a route key or an event id:

- `SessionActivityPhase` is derived in `crates/core/src/app_state` with a fixed
  priority (actionable approvals, answerable questions, running turn, failed
  turn, completed turn). A conversation that never ran a turn has no activity.
- `route_key` is the deterministic truncated SHA-256 of the pinned Host identity
  and the session id. Shells treat it as an opaque string.
- `SessionAlertEvent.event_id` is Core's dedupe identity. The shell dispatches
  `AppAction::AckSessionAlert` after it consumes an event so a replayed snapshot
  cannot post the same reminder twice.

### Shared Live Activity module

`apps/ios/SharedLiveActivity/` is plain Swift/SwiftUI compiled into both the app
and the `WhaleReinWidgets` extension; neither target links the extension to
`WhaleReinMobile`, so this directory must not import generated bindings. It owns
the `ActivityAttributes`/`ContentState` contract (field names match the APNs
`content-state` JSON), the pure content views reused by the WidgetKit
configuration and the golden snapshots, the App Group `NotificationMetadataStore`
(per-instance bucket, atomic writes, `completeUntilFirstUserAuthentication`,
200-entry LRU, schema-version check that recovers corrupt or foreign-version
files as empty; its cross-bucket lookup prefers the reader's own instance, then
the recorded `activeInstanceId`, then the most recently updated match) that the
Notification Service Extension reads, and
the `DeepLinkRoute` codec for
`whalerein://session?host=<id>&session=<id>[&focus=approval|question]` (ids are
bounded to 512 UTF-8 bytes; `liveActivityURL(hostId:sessionId:phase:)` adds
`focus` for the awaiting phases so a Live Activity tap lands on the pending
input), plus the pure Notification Service Extension decisions and exactly-once
delivery gate
(`NotificationPushPlan`, `NotificationPushRouting`,
`NotificationPushEnrichment.plan`, `NotificationPushUserInfo`,
`NotificationPushContent`, `resolvedContent` and `NotificationDeliveryGate`)
shared with the extension.

`SessionLiveActivityContentViews.swift` renders from a resolved
`SessionActivityDisplayModel` value (localized labels, fixed `staticElapsedText`
for deterministic snapshots, privacy flag, stale hint) and covers lock screen,
expanded island, compact and minimal form factors with the repository brand
mark, SF Symbols, semantic colors and `monospacedDigit` timers. The resolved
model also owns the form-factor-independent `accessibilityLabel`: privacy mode
replaces the title with the phase label, the phase is announced once, and empty
title/host/pending/stale parts are skipped; the widget and snapshot fixture
pass only resolved values so their spoken labels cannot drift from the visible
card. The compact island labels only its trailing status (the leading brand
mark is decorative and hidden); the shared expanded bottom content owns the
expanded island's label, button trait and `.accessibility1` clamp, and the
widget's expanded trailing region clamps too; every tappable lock-screen,
expanded, compact and minimal surface advertises a button trait. All
text-bearing form factors clamp Dynamic Type at `.accessibility1`.
`LiveActivityAccessibilityWiringTests` guards this source-level grouping, trait
and clamp wiring because a WidgetKit extension's VoiceOver tree is not
observable from the unit or snapshot targets. The widget threads ActivityKit's
`context.isStale` into the model, which adds a localized
refresh hint to the lock screen, expanded and compact presentations instead of
presenting an outdated phase as current. Every ActivityKit symbol is gated by
`#if canImport(ActivityKit) && !targetEnvironment(macCatalyst)`; the extension
target is iOS-only (`SUPPORTS_MACCATALYST: NO`) and embedded with
`platformFilter: iOS`, so the Mac Catalyst app never links it.

### Shell integration

- `Platform/Notifications/NotificationCenterProviding` is the only seam over
  `UNUserNotificationCenter`; unit tests inject spies. `NotificationPreferencesStore`
  is the device-local switch state (master alerts, approvals/questions,
  completion/failures, Live Activity, lock-screen title).
- `Platform/Notifications/LocalNotificationCoordinator` transports Core's alert
  events only: it applies the switches, suppresses a foreground notification for
  the session already on screen, posts a generic body (never transcript content)
  with `threadIdentifier = route_key`, keeps the badge aligned with the count of
  distinct unviewed attention routes, skips local badge writes while remote
  delivery is active, mirrors display labels into the metadata index, and clears delivered
  notifications by route or identity. Remote APNs copies never enter its local
  identifier map, so clearing also matches the system's delivered inventory and
  a whole-identity reset removes every delivered notification the app owns.
- `Platform/LiveActivity/` wraps ActivityKit behind `LiveActivityProviding`
  (unsupported stub elsewhere). `SessionLiveActivityCoordinator` tracks exactly
  one activity: it requests only while the scene is active, updates in place for
  one activation (apart from the two restarts that immutable attributes force: a
  non-terminal lock-screen privacy change and a local-only activity upgraded to
  remote updates), ends with the system dismissal window on a terminal phase,
  adopts an on-screen OS activity after relaunch or push-to-start, and
  ends everything immediately when the switch is turned off or the identity goes
  away, and reconciles activities the user dismissed in the system UI. A session
  whose projection is already terminal when focused starts no card; an existing
  on-screen card (tracked or adopted from the OS inventory) ends with the
  dismissal window only when its attributes already match the desired privacy. A
  user's system swipe-away is remembered per route and activation across later
  focus switches, so returning to that session does not resurrect the card until
  a new turn starts. A lock-screen privacy change ends the old-attributes card
  immediately; it re-requests under the new attributes only while the projection
  is non-terminal, and a terminal or cleared projection ends every old-attributes
  OS-known card (including untracked/relaunch/push-to-start cards still in their
  dismissal window) without a replacement card. Every mutating entry point (`apply`, scene activation,
  system-dismissal reconciliation, disable and identity reset) is serialized by
  a FIFO MainActor gate held across provider awaits, so an in-flight start
  cannot race a foreground replay, disable, identity reset or a stale dismissal
  check; the later entry observes the state the previous entry left. The
  provider requests the activity with `pushType: .token` when the runtime proves
  remote pushes are eligible (Cloud instance, granted permission and a confirmed
  registration) and falls back to a tokenless request instead of losing the
  card. A tokenless activity requested before the registration is confirmed is
  replaced by a `.token` activity once the registration becomes ready (deferred
  while backgrounded); a tokenless fallback after an eligible request stays
  local for that activation so it cannot restart-loop. Every `ActivityContent`
  carries a caller-computed stale deadline (one hour while remote updates are
  active, five minutes for a local-only card);
  ending for any reason - terminal phase, session switch, privacy change,
  disable, identity reset or a system swipe-away found by reconciliation -
  cancels the push-token observation and forwards the Cloud unbind.
- `AppDelegate` installs the notification-center delegate and routes responses.
  `App/NotificationRuntimeCoordinator.swift` bridges pushed snapshots to both
  coordinators, acknowledges consumed alerts, wires scene phase, identity
  cleanup, session open/close badge handling and notification taps through the
  existing `pendingDeepLink` cold-start buffer. `AppEnvironment` injects the seams with
  inert defaults so previews and tests never touch the OS.
- Notification taps and session links share one route. `NotificationRoute`
  carries the route key, optional Host/session ids and a desensitized `phase`
  (the top-level `phase` written by the local coordinator, or the nested remote
  payload's phase). A tap with a Host and session deep-links to that session; an
  `awaiting_approval`/`awaiting_question` phase is mapped to a one-shot
  `PendingSessionFocus` (`.approval()`/`.question()` wildcard) carried by
  `AppStateBridge.setPendingSessionFocus`. Once the conversation is open,
  `PendingInputSlotView` selects the first matching actionable approval or
  answerable non-unavailable question batch and auto-presents its sheet, then
  clears the focus; if the conversation settles without a match,
  `clearStalePendingFocusIfSettled` drops it. `whalerein://session?...&focus=`
  URLs (from a Live Activity `widgetURL` or an external link) use the same
  `handleDeepLink`/`openConversation(focus:)` path. A route that carries only a
  route key (metadata missing on this device) or names a Host outside the
  current instance closes any open conversation to the session list instead of
  opening a foreign session.
  The conversation navigation bar reuses that focus channel: while Core
  projects `ConversationSnapshot.next_attention_session` (another session of
  the active Host waiting on the user), a `bell.badge.fill` capsule opens the
  target session and queues `PendingSessionFocus.Target.anyPending`, so the same
  slot opens the first actionable approval, or the first answerable question
  when no approval is pending. The capsule label collapses to the badge alone
  when the compact navigation bar has no room beside the create button; the
  accessibility label keeps the action readable and the target title becomes
  the hint.
- The runtime keeps the App Group metadata index warm for the Notification
  Service Extension: when `(sessionList?.revision, shell?.revision)` changes,
  `syncSessionMetadata` mirrors every row of the current session-list projection
  (title, Host/session ids and labels, with a blank title or Host label falling
  back to its id; filtered-out sessions keep their existing entries) under
  Core's `route_key` in the current instance's bucket. It evicts the
  host-id-only fallback key when a fingerprint-backed key replaces it, and, when
  the shell has Hosts, prunes entries whose Host is no longer in that list; the
  store merges batches, keeps the newer `updatedAt` and an existing
  `workspaceLabel`, and records the writing `activeInstanceId` for the
  extension's cross-bucket lookup. The revision watermark skips unchanged ticks
  and resets on identity reconfigure/cleanup; an identity reset removes the
  instance bucket.
- Settings renders the value-driven `NotificationSettingsView` from
  `NotificationSettingsModel` state/actions; the permission prompt is only shown
  from an explicit user action, never on cold launch. The in-app page never
  mirrors iOS Settings (banners, sounds, badges, Focus, previews); it selects
  which events alert the user and re-reads the OS authorization and
  Live-Activity capability on appear/foreground, so "not asked yet", "denied"
  and "unsupported on this device" each get their own explanation instead of a
  switch that claims to work while the system would drop the notification. The
  lock-screen title privacy control is enabled while alerts or a supported Live
  Activity can show a title (a preference kept on while iOS Settings disables
  Live Activities still counts; a platform that cannot render them does not).
  The prompt is presented as a medium sheet at standard text sizes; at
  accessibility Dynamic Type sizes `NotificationPermissionPromptView` uses a
  large, scrollable sheet (`usesLargeSheet(for:)` checks
  `dynamicTypeSize.isAccessibilitySize`) so its title, body and primary action
  label wrap instead of being compressed.

### Remote APNs registration

Remote alert delivery is projected by Core, not decided by Swift.
`ShellSnapshot.push` is the content-free registration view: platform, bundle id,
APNs environment, presence booleans for the device/push-to-start tokens, a
truncated token fingerprint, the per-event preferences, `sync_pending`,
`last_error_code` and `registration_ready`. The shell never sees a token.

- `AppDelegate` only forwards: it asks APNs for a token when the runtime has
  proven the system permission is granted (after an explicit in-app
  authorization and on every activation), forwards the lowercase-hex token to
  Core through `AppAction::SetPushRegistration`, and logs only an outcome, the
  byte count and a truncated prefix.
- `apnsEnv` comes from `BuildInfo.current.channel` (`dev` → sandbox,
  `preview`/`prod` → production), never `#if DEBUG`. The app target carries
  per-channel `aps-environment` entitlements (`Config/WhaleRein-Debug.entitlements`
  for dev, production for Preview/Release).
- Remote alerts request the time-sensitive interruption level: the local
  coordinator uses `.timeSensitive` for attention phases and Cloud sends
  `interruption-level: time-sensitive`. The checked-in app entitlements do not
  yet contain `com.apple.developer.usernotifications.time-sensitive` and the
  App IDs (`com.whalerein.ios`, `com.whalerein.ios.preview`) have not been
  verified with the Time Sensitive Notifications capability, so the system
  currently treats these as active. Enabling the capability and refreshing
  profiles requires a signed-device build; see
  [`apps/ios/README.md`](../../apps/ios/README.md#device-signing). Cloud also
  sends `time-sensitive` for terminal phases while the local fallback uses
  `.active`, so terminal severity should be aligned on both sides.
- `SessionLiveActivityCoordinator` forwards each activity's `pushTokenUpdates`
  through `AppAction::SetLiveActivityRegistration`; every token rotation
  replaces the previous Cloud binding, and ending, dismissing or resetting the
  activity forwards the unbind. The APNs device token (from `AppDelegate`) and
  the app-wide iOS 18 `pushToStartTokenUpdates` (observed by the coordinator and
  forwarded by `NotificationRuntimeCoordinator`) instead travel together
  through `AppAction::SetPushRegistration`. Tokens are never logged: only the
  byte length, the outcome and the truncated route key are.
- The iOS 18 push-to-start token is included only while a device token is also
  present: a push-to-start token alone does not register a delivery channel.
  The token is stored and forwarded with the device registration; Cloud
  currently has no push-to-start consumer.
- Single delivery: when the registration is confirmed and the system permission
  is granted, `LocalNotificationCoordinator` mirrors the alert labels into the
  App Group index but does not post the local fallback, so the same alert never
  fires twice. Reverse sync clears the Cloud registration when the user denies or
  system-disables notifications, or turns the master switch off.
- Sign-out, revocation, forget and Host removal let Core send the Cloud DELETE
  and drop its durable journal; the runtime also clears identity-scoped
  notifications, activities and metadata. Clearing delivered notifications
  covers remote APNs copies as well: a session visit removes its own delivered
  copy by route (leaving other sessions' deliveries alone), while turning alerts
  off or ending an identity removes every delivered notification the app owns.
- A 401-detected session loss (expiry or an external sign-out) retains the
  durable push journal instead of dropping it. The next sign-in drops a
  foreign-scope journal, marks retained same-scope legs pending and re-syncs
  them, so `registration_ready` is re-confirmed by Cloud rather than inherited
  from the previous session.

### Notification Service Extension

`WhaleReinNotificationService` is an iOS-only app-extension target
(`type: app-extension`, `SUPPORTED_PLATFORMS: iphoneos iphonesimulator`,
`SUPPORTS_MACCATALYST: NO`) embedded into the app with `platformFilter: iOS`.
It compiles `SharedLiveActivity` plus its own sources and deliberately does not
link `WhaleReinMobile`. It has its own `Info.plist`
(`com.apple.usernotifications.service`), its own channel-scoped App Group
entitlement and bundle id (`com.whalerein.ios.notification-service`,
`com.whalerein.ios.preview.notification-service`), and its own en/zh-Hans
`Localizable.xcstrings`.

The pure routing/content decisions, the shared `userInfo` keys and the
exactly-once delivery gate live in `SharedLiveActivity/NotificationPushPlan.swift`.
`NotificationPushUserInfo` is the single definition of the `route_key`,
`host_id` and `session_id` delivery keys that the app's `NotificationRoute`
reads; `NotificationPushRouting.userInfo` produces those entries, and
`NotificationPushContent.applying(to:)` merges them into a delivery's existing
`userInfo` while preserving unrelated keys. `NotificationPushEnrichment.plan`
resolves the locally-known title (the privacy switch wins over metadata), the
generic body localization key and the routing ids (attached only when the App
Group index has an entry, including in privacy mode so a tap still deep-links);
a missing entry or blank title falls back to the generic localized title.
`NotificationPushPlan.resolvedContent(fallbackTitle:localize:)` is the
bundle-free final title/body/routing resolution. `NotificationDeliveryGate`
invokes the content handler at most once across `didReceive` and the
time-expiry callback; the time-expiry path delivers the remembered best attempt,
so the system never drops the notification. `NotificationService` keeps only OS
glue: it parses the `whalerein` dictionary (`v`, `route_key`, `event_id`,
`phase`), looks up the App Group `NotificationMetadataStore` by `route_key`
across instance buckets (preferring its own bucket, then the app's recorded
`activeInstanceId`, then the most recently updated match), starts the gate,
makes a mutable copy, resolves the content and assigns `title`/`body`, merges
routing entries into `userInfo`, and delivers the best attempt from
`serviceExtensionTimeWillExpire`. A malformed or foreign payload is delivered
untouched. A valid alert whose route key has no local metadata keeps only the
route key. The app keeps the index warm from the session list
(`syncSessionMetadata`), so sessions that never opened a Live Activity or
raised an alert are still enrichable. Current route-less policy:
the app still presents a foreground banner for it, but it has no session to
deep-link to; a tap closes any open conversation to show the session list (a
cold-start tap then continues with the normal landing) and never opens a
foreign session.

Privacy: titles and labels stay on the device; notification payloads carry only
Core's desensitized phase enum and the opaque `route_key`; tokens and titles are
never logged. See [security](../security.md#notifications-and-live-activity-metadata).

Tests: `./repo test ios-unit` covers the coordinators, preferences, metadata
store, notification routing (including route-key-only remote alerts), the NSE
routing/content seam and exactly-once decisions (`NotificationPushPlanTests`,
13 tests, including routing-key resolution and the app-router round-trip), the
notification runtime wiring (`NotificationRuntimeWiringTests`: an enriched
approval tap opens the session and queues approval focus; a snapshot mirrors
session rows into the metadata index), the Live Activity lifecycle
(`SessionLiveActivityCoordinatorTests`: terminal focus, per-route dismissal and
privacy-priority end, FIFO serialization of overlapping start/disable/reset/
foreground replay and stale dismissal reconciliation), the Cloud sign-in
attempt fence (`CloudSignInRecoveryTests`: lost-exchange recovery, cancellable
phases, a cancelled sheet's late completion and ignoring a foreign-state app
callback), the
Live Activity VoiceOver label (`SessionActivityDisplayModelTests`), the Live
Activity accessibility wiring guardrail
(`LiveActivityAccessibilityWiringTests`), the adaptive permission-prompt sheet
policy (`NotificationPermissionPromptTests`) and the deep-link codec with
injected doubles; `./repo test ios-snapshot` records the notification settings
states (including the largefont `system-permission-denied` golden), the
permission prompt (including the AX3 largefont and AX5 override goldens) and
every Live Activity content state (light/dark/large font, the expanded-content
largefont golden, plus the stale fallback) in bucket `07-settings`. The
Notification Service Extension's own sources are not compiled into a unit
target, so the remaining shell glue (mutable-copy fallback,
`UNMutableNotificationContent` property assignment, `Bundle.main` App Group
store/localization lookups and the system callbacks) remains untested and needs
the extension bundle/OS.
