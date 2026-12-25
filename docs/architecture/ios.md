# iOS client architecture

The client is a SwiftUI app that talks to Core through the `WhaleReinMobile`
UniFFI binding. This document is the map an agent or reviewer reads before
changing it. Rules for day-to-day edits live in
[`apps/ios/AGENTS.md`](../../apps/ios/AGENTS.md).

## Layer map

```
App/            WhaleReinApp, AppEnvironment, AppRuntime, AppRouter
Bridge/         AppStateBridge, Core-backed service methods, shell projections
Domain/         shared values, activation errors, Scenario
Presentation/   observable screen models, localization, Markdown, viewport state
Platform/       storage locations, logging, image decoding and scroll adapters
DesignSystem/   stateless view primitives
Debug/          ScenarioCatalog, StateGallery (Debug only)
Fixtures/       deterministic services driven by a Scenario
```

Dependencies point down only:

```
App -> Features -> Domain -> Platform
```

- The app shell may import Bridge, Domain and Platform.
- A screen model may import Domain, DesignSystem and its own files.
- A screen model must not import another screen's model, view or state.
- A view must not reference a service protocol, call a service, or use `as?`.

## Generated records and errors

The shell consumes Core's UniFFI records directly: `CloudSignInModel` reads
`CloudSnapshot` (phase, account, directory freshness, landing action, devices
and removal retry), and `AccountSettingsModel` reads `ShellSnapshot`
(`serviceKind`, `accountPhase`, `deviceAccessState`, `defaultHost`). There is
no hand-written Cloud or instance-status mirror type and no
`CloudAccountService` / `InstanceStatusService` protocol.

Every error Core reports is the generated `ErrorCode`. Its one presentation
mapping is `ErrorCode.errorKey(surface:)` in
`Presentation/L10nKeys.swift`, which owns the Cloud sign-in/service wording
switch. Only failures that can happen before a controller exists keep a shell
type: the three-case `BootstrapError` (`keychainUnavailable`,
`configuration`, `bridgeUnavailable(code)`) in `Domain/BootstrapError.swift`.
Shell guards that raise the same vocabulary wrap the generated code in
`ShellError`; runtime and model properties carry `ErrorCode?`, never a Swift
copy of the Core enum.
- `as? any Service` exists only while `FeatureSet` is assembled.

Boundaries are enforced by `apps/ios/scripts/architecture_gate.py` in CI, not by
separate Swift modules. The project uses file-system synchronized groups, so a
new file under `WhaleRein/` is part of the app target automatically.

## State ownership

| State | Owner | Lifetime |
| --- | --- | --- |
| Activation, instance switching, generation fence | `AppRuntime` | process |
| Navigation, presented route | `AppRouter` | process |
| Capabilities | `FeatureSet`, built per runtime | runtime group |
| Business state per screen | `Bridge/<X>` / `Presentation/<X>Model` | screen model |
| Core truth (queue order, approvals, authorization) | Core | process |

One screen has exactly one `Equatable` state value. Every dimension is an enum,
so illegal combinations cannot be constructed. There is no second
DomainState/ScreenState layer: Core is authoritative and the screens are 1:1, so
a second layer would add reconciliation without a consumer.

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

Core bounds the resident transcript window (1,000 items or 4 MiB of block
text). Older pages stop loading once the window is full; the snapshot reports
`window_capped` so the header explains the stop instead of offering an action
that would be refused. Live commits still enter the window, so the newest
content is never dropped.

## Images

`Platform/Imaging/ImagePipeline.swift` is the only code allowed to decode an
image file. It downsamples through ImageIO to the requested display size,
decodes off the main thread, shares one in-flight decode per file and size,
and bounds the cache by decoded bytes. Views render `AttachmentThumbnail`,
which asks the pipeline for a bitmap and keeps a placeholder until it arrives.
The `image-io-boundary` architecture-gate rule rejects direct
`UIImage(contentsOfFile:)`, `UIImage(data:)`, `CGImageSource*` or `AsyncImage`
use anywhere else, so a full-resolution decode cannot return to a cell body.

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
exists. Pairing is projection-driven: the runtime reconciles
`ShellSnapshot.pairing.outcome` (including the temporary bridge's own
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
| State | every reducer transition and invariant | service, UI, Core |
| Model | intent orchestration, error mapping, activation/fencing | UI, Core |
| Contract | same script against Live and Fixture projections | UI |
| UI | one flow per scenario through `-ui-scenario` | fixtures only, no network |
| Integration | real Core and the local Cloud stack | production |

`TestSupport` provides shared fakes so tests, previews and the gallery use one
construction path.

## Where does this belong?

| Change | Place |
| --- | --- |
| A new screen or a screen state | `Features/<Name>/` |
| A rule two or more features share | `Domain/Values/` |
| A service contract | `Domain/Protocols/` |
| A Core/UniFFI adapter | `Platform/` |
| A reusable button, row, empty state | `DesignSystem/` |
| A debuggable state | `Debug/Scenario/ScenarioCatalog.swift` |
| A new log event | call `AppLog` with an allowlisted field set |

## Commands

```bash
./repo test ios-unit --only ConversationBridgeModelTests
./repo test ios-unit --only AppLogStoreTests
./repo test ios-ui --only StateGalleryUITests
python3 apps/ios/scripts/architecture_gate.py
apps/ios/scripts/release-surface-scan.sh
```

Focused tests first; full plans only for acceptance.

## Review checklist

- [ ] State is one value, `Equatable`, with enums instead of parallel booleans.
- [ ] Transitions go through `reduce`; the model has no direct state mutation.
- [ ] The view renders state and sends intents only.
- [ ] No feature-to-feature import; no service reference in a view.
- [ ] A new state is reachable from the scenario catalog.
- [ ] Log records use allowlisted fields and carry a correlation id.
- [ ] Debug-only code is under `Debug/` or `#if DEBUG`.
- [ ] Focused tests cover the new transition and pass.

## Thin-shell target contract (staged)

Cross-platform client policy moved to Core's `app_state` module: delivery choice,
effective model/effort, catalog fingerprint and staleness, history/live merge,
optimistic-send reconciliation, approval and question transitions, and recovery
signals. The target Swift layout keeps only four responsibilities:

1. **Platform injection** — Keychain `SecretStore`, OSLog `DiagnosticSink`,
   storage roots.
2. **System interaction** — pickers, share sheet, clipboard, notifications,
   scene lifecycle.
3. **Views and localization** — SwiftUI rendering, `Localizable.xcstrings`,
   Markdown layout.
4. **A thin bridge** — forward `AppController` snapshots/deltas to an
   `@Observable`, send `AppAction` values on user input.

After the cutover no Swift file may declare delivery/effort/fingerprint/merge
policy, and the legacy `Features/`, state-machine `Presentation/*Model.swift`
and hand-written DTO mappers are deleted. `architecture_gate.py --thin-shell`
enforces this contract; CI flips the flag with the cutover. Until then the
default gate keeps the current tree green and the strict report lists the
remaining work:

```bash
python3 apps/ios/scripts/architecture_gate.py --thin-shell --report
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
200-entry LRU) that Phase 2's Notification Service Extension will read, and the
`DeepLinkRoute` codec for `whalerein://session?host&session`.

`SessionLiveActivityContentViews.swift` renders from a resolved
`SessionActivityDisplayModel` value (localized labels, fixed `staticElapsedText`
for deterministic snapshots, privacy flag, stale hint) and covers lock screen,
expanded island, compact and minimal form factors with the repository brand
mark, SF Symbols, semantic colors and `monospacedDigit` timers. The widget
threads ActivityKit's `context.isStale` into the model, which adds a localized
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
  with `threadIdentifier = route_key`, keeps the badge at 0/1 for attention
  states, and mirrors display labels into the metadata index.
- `Platform/LiveActivity/` wraps ActivityKit behind `LiveActivityProviding`
  (unsupported stub elsewhere). `SessionLiveActivityCoordinator` tracks exactly
  one activity: it requests only while the scene is active, updates in place for
  one activation, ends with the system dismissal window on a terminal phase, ends
  everything immediately when the switch is turned off or the identity goes
  away, and reconciles activities the user dismissed in the system UI. The
  provider requests the activity with `pushType: .token` when the runtime proves
  remote pushes are eligible (Cloud instance, granted permission and a confirmed
  registration) and falls back to a tokenless request instead of losing the
  card. Every `ActivityContent` carries a caller-computed stale deadline (one
  hour while remote updates are active, five minutes for a local-only card);
  ending for any reason - terminal phase, session switch, privacy change,
  disable, identity reset or a system swipe-away found by reconciliation -
  cancels the push-token observation and forwards the Cloud unbind.
- `AppDelegate` installs the notification-center delegate and routes responses.
  `AppRuntime+Notifications` bridges pushed snapshots to both coordinators,
  acknowledges consumed alerts, wires scene phase, identity cleanup, session
  open/close badge handling and notification taps through the existing
  `pendingDeepLink` cold-start buffer. `AppEnvironment` injects the seams with
  inert defaults so previews and tests never touch the OS.
- Settings renders the value-driven `NotificationSettingsView` from
  `NotificationSettingsModel` state/actions; the permission prompt is only shown
  from an explicit user action, never on cold launch. The in-app page never
  mirrors iOS Settings (banners, sounds, badges, Focus, previews); it selects
  which events alert the user and re-reads the OS authorization and
  Live-Activity capability on appear/foreground, so "not asked yet", "denied"
  and "unsupported on this device" each get their own explanation instead of a
  switch that claims to work while the system would drop the notification.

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
- `SessionLiveActivityCoordinator` forwards `pushTokenUpdates` and the iOS 18
  `pushToStartTokenUpdates` through `AppAction::SetLiveActivityRegistration`;
  every token rotation replaces the previous Cloud binding, and ending,
  dismissing or resetting the activity forwards the unbind. Tokens are never
  logged: only the byte length, the outcome and the truncated route key are.
- Single delivery: when the registration is confirmed and the system permission
  is granted, `LocalNotificationCoordinator` mirrors the alert labels into the
  App Group index but does not post the local fallback, so the same alert never
  fires twice. Reverse sync clears the Cloud registration when the user denies or
  system-disables notifications, or turns the master switch off.
- Sign-out, revocation, forget and Host removal let Core send the Cloud DELETE
  and drop its durable journal; the runtime also clears identity-scoped
  notifications, activities and metadata.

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

`NotificationService` parses the `whalerein` dictionary
(`v`, `route_key`, `event_id`, `phase`), looks up the App Group
`NotificationMetadataStore` by `route_key` across instance buckets, and sets the
locally-known title unless `hidesTitleOnLockScreen` is on, falling back to its own
generic localized copy otherwise. It adds the local host/session routing ids so a
tap deep-links. A malformed or foreign payload is left untouched, the content
handler is called exactly once, and the time-expiry callback delivers the best
attempt so the system never drops the notification.

Privacy: titles and labels stay on the device; notification payloads carry only
Core's desensitized phase enum and the opaque `route_key`; tokens and titles are
never logged. See [security](../security.md#notifications-and-live-activity-metadata).

Tests: `./repo test ios-unit` covers the coordinators, preferences, metadata
store and deep-link codec with injected doubles; `./repo test ios-snapshot`
records the notification settings states, the permission prompt and every
Live Activity content state (light/dark/large font, plus the stale fallback) in
bucket `07-settings`.
