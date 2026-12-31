# WhaleRein iOS client

Thin native SwiftUI client using `AppStateBridge` to access Rust Core
(`MobileAppController`) through the unified UniFFI `WhaleReinMobile` module.
Debug builds use Rust's built-in deterministic scenarios for the State Gallery,
previews, and UI/unit tests.

- Product/app target: `WhaleRein`
- Bundle identifier: `com.whalerein.ios` (Preview `com.whalerein.ios.preview`,
  staging is a Cloud service environment exposed with developer tools in Debug
  and Preview, not a build channel or a separate bundle id)
- Deployment target: iOS 18.0, Swift 5 language mode
- Device family: iPhone and iPad (`TARGETED_DEVICE_FAMILY = "1,2"`); Mac
  Catalyst is enabled for the app and test targets
- One third-party Swift package: SwiftMath for math typesetting (the app target
  trims its unused fonts at build time; see the packaging note below)

## Math fonts

SwiftMath ships twelve math fonts and the app renders only with the package's
default (`MathImage` uses `MathFont.latinModernFont`, i.e. `latinmodern-math`).
The `WhaleRein` target's post-build script in `project.yml` deletes the other
eleven font/plist pairs from `SwiftMath_SwiftMath.bundle` (and the package's
now-stale nested signature) before the app is signed, which keeps the installed
app about 6.5 MB smaller. `WhaleReinTests/MathFontSourceScanTests.swift` fails if app sources ever
reference another SwiftMath font, so selecting one requires updating the
keep-list, the test and this note together.

## Requirements and environment

- macOS with Xcode 27.3 at `/Applications/Xcode.app` (CI pins its own Xcode
  lanes; see [docs/ios.md](../../docs/ios.md)).
- Rust targets `aarch64-apple-ios`, `aarch64-apple-ios-sim` and
  `aarch64-apple-ios-macabi` (the last only for Mac Catalyst builds).
- `xcode-select` points at CommandLineTools on the reference host, so every
  Xcode command must run with:

  ```sh
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
  ```

  `scripts/build.sh` uses the default installation when available.
- Simulator runtime installed on the reference host: iOS 27.2 (`iPhone 17`,
  `iPad Pro 13-inch (M5)`). There is no iOS 18 or iOS 26.4.1 runtime installed.
- Mac Catalyst builds use the same project and bundle identifier with signing
  disabled for verification; no Mac App Store signing identity is required.
- `scripts/build.sh` and the build commands below omit `OS` so the destination
  resolves to an installed runtime; pass an explicit `OS`/`DESTINATION` only to
  pin one. The deployment target remains 18.0; this is an environment
  difference, not a project setting.
- No physical iPhone or iPad is attached; all device evidence is Simulator
  evidence.
- Mac Catalyst is built with signing disabled. There is no signed Catalyst app
  or Mac App Store package.

## Build and test

Generate the Xcode project before opening it:

```sh
./repo generate ios
open apps/ios/WhaleRein.xcodeproj
```

Edit `project.yml` for target, scheme, and build setting changes, then rerun
`./repo generate ios`. The generator downloads and verifies the pinned
XcodeGen release on first use.

Build or run the `WhaleRein` scheme (or a channel scheme from
[Build channels](#build-channels)) in Xcode. The scheme's Build pre-action
prepares the Rust XCFramework and Swift bindings for the selected destination.
It reuses current bindings and rebuilds them when Rust or UniFFI inputs change.
Simulator builds need only the Simulator Rust target. Mac Catalyst builds
also add the Catalyst slice. Build scripts and native `./repo test` targets
generate the project as needed and use the same Xcode hook.

### Device signing

Simulator and Mac Catalyst builds need no signing identity. A physical device
does, so the development team lives in a git-ignored `Config/Local.xcconfig`
that the generated `Config/BuildMetadata.xcconfig` includes for every
configuration:

```sh
cp apps/ios/Config/Local.xcconfig.example apps/ios/Config/Local.xcconfig
# set DEVELOPMENT_TEAM = <team identifier>
./repo generate ios
```

`./repo generate ios` creates `Config/Local.xcconfig` from its example on first
use, and the team survives regeneration; a team selected in Xcode's Signing &
Capabilities editor does not. `com.whalerein.ios` must be unique for the team,
so set `PRODUCT_BUNDLE_IDENTIFIER` in the same file when it is already taken.
`CODE_SIGN_STYLE` stays `Automatic`, and a free personal team produces
seven-day profiles.

Remote alert delivery requests the Time Sensitive interruption level: the local
coordinator uses `.timeSensitive` for attention phases and Cloud sends
`interruption-level: time-sensitive`. That requires the Time Sensitive
Notifications capability on the App IDs (`com.whalerein.ios` and
`com.whalerein.ios.preview`) and
`com.apple.developer.usernotifications.time-sensitive` in
`WhaleRein.entitlements`, `WhaleRein-Debug.entitlements` and
`WhaleRein-Preview.entitlements`. The checked-in entitlements do not carry the
key yet, so until the capability is enabled the system treats these
notifications as active (no Focus break-through and no Time Sensitive toggle).
This cannot be validated on the Simulator; enable the capability and refresh
the provisioning profiles before treating signed-device delivery as verified.
Cloud also sends `time-sensitive` for terminal phases while the local fallback
uses `.active`; terminal severity should be aligned on both sides.

The project has a `WhaleReinMobile` framework target that compiles the generated
`WhaleReinMobile.swift` and links `Vendor/WhaleReinMobile.xcframework`.
The app and integration test targets link that framework and
`import WhaleReinMobile`. A dedicated module is required
because the generated binding also defines `HostSummary` and `DeliveryChoice`,
which would collide with the app's domain models in the same module. The generated
project and `apps/ios/Vendor/` are Git-ignored.

```sh
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer

# Build for iPhone
xcodebuild -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=iOS Simulator,name=iPhone 17' build

# Build for iPad
xcodebuild -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=iOS Simulator,name=iPad Pro 13-inch (M5)' \
  -derivedDataPath .data/ios-derived/ipad CODE_SIGNING_ALLOWED=NO build

# Build for Mac Catalyst (compile/link verification, no signing identity)
xcodebuild -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=macOS,variant=Mac Catalyst' \
  -derivedDataPath .data/ios-derived/catalyst CODE_SIGNING_ALLOWED=NO build

# Run a specific local plan. Native iOS plans select a simulator explicitly;
# identify one with `xcrun simctl list devices available`.
UDID=<simulator-udid>
./repo test ios-unit --simulator "$UDID"
./repo test ios-integration --simulator "$UDID"
./repo test ios-ui --simulator "$UDID"   # five fixture smoke tests
```

Run the commands from the repository root. Results and native result bundles
are scoped to each run under `.data/runs/`. Identify devices with
`xcrun simctl list devices available`.

### Schemes and test plans

| Scheme | Test plan | Target | Purpose |
| --- | --- | --- | --- |
| `WhaleRein` | `Unit` (default), `Integration`, `UI` | app + all test targets | Build and `-testPlan` selection |
| `WhaleReinTests` | `Unit` | `WhaleReinTests` | Focused unit runs (XCTest + Swift Testing) |
| `WhaleReinUITests` | `UI` | `WhaleReinUITests` | Focused XCTest/XCUIAutomation runs |
| `WhaleReinSnapshot` | `Snapshot` | `WhaleReinSnapshotTests` | Golden-image record/verify |

The `WhaleRein` scheme includes the `WhaleReinIntegrationTests` target in the
`Integration` test plan.

The channel schemes `WhaleRein-Dev`, `WhaleRein-Preview` and `WhaleRein-Prod`
build only the app target for the corresponding configuration; see
[Build channels](#build-channels).

Test plans live in `apps/ios/TestPlans/`. The Integration plan requires the
stack environment; when it is absent every case skips with a message naming
`python3 tools/ios-stack/ios_stack.py up`. A skip is not a pass.

## Build channels

The app has three build configurations, and they are the channel axis:
`Debug` is the `dev` channel, `Preview` the Release-optimized `preview`
channel, and `Release` the `prod` channel.

| Configuration | Channel | Dev tools | Optimization | Bundle identifier | App icon | Purpose |
| --- | --- | --- | --- | --- | --- | --- |
| `Debug` | `dev` | on | `-Onone` | `com.whalerein.ios` | `AppIconDev` | Local development |
| `Preview` | `preview` | on | `-O` | `com.whalerein.ios.preview` | `AppIconPreview` | Local on-device and release-path validation |
| `Release` | `prod` | off | `-O` | `com.whalerein.ios` | `AppIcon` | App Store and GitHub Releases |

Each channel has its own icon so the three installs are distinguishable on the
home screen. All three keep the exact same mark, geometry and clear space; only
the field and mark colors change: product is near-black on white, `dev` is
brand gold (`#F2CC7B`) on near-black, and `preview` is lime
(`#C6E86B`) on near-black. The icons live in `AppIconDev.appiconset` /
`AppIconPreview.appiconset` and are selected by
`ASSETCATALOG_COMPILER_APPICON_NAME`; only the selected icon is compiled into
that configuration's product. Masters and generation live in
[`assets/brand`](../../assets/brand/README.md); `verify-build-channels.sh` asserts
the selection per configuration.

Developer tools and developer-only behavior are compiled with
`#if ENABLE_DEV_TOOLS`, which only `Debug` and `Preview` define; the switch is
fail-closed because `Release` does not define it. This covers Developer Tools,
the bootstrap developer sheet, the shake gesture, the Settings Developer entry,
the environment watermark, the developer-status toggle and the Staging/Local
service shortcuts. `DEBUG` remains only for fixtures, the State Gallery,
`-ui-scenario`, `ScenarioBuilder.swift` and other test-only material.

The channel schemes `WhaleRein-Dev` (Debug), `WhaleRein-Preview` (Preview) and
`WhaleRein-Prod` (Release) build only the app target with the shared binding
pre-action. The existing `WhaleRein` scheme is the tests and CI entry point.

```sh
./repo generate ios
apps/ios/scripts/build.sh                          # Debug / dev
CONFIGURATION=Preview apps/ios/scripts/build.sh    # Preview / preview
xcodebuild -project apps/ios/WhaleRein.xcodeproj \
  -scheme WhaleRein-Preview -configuration Preview \
  -destination 'platform=iOS Simulator,name=iPhone 17' build
apps/ios/scripts/verify-build-channels.sh
```

`verify-build-channels.sh` runs `xcodebuild -showBuildSettings` for each
configuration and channel scheme without building, and asserts the channel,
optimization level, bundle identifier, product name and `ENABLE_DEV_TOOLS`
condition. It also checks that Debug and Release share a bundle identifier and
that Preview has its own.

Build metadata comes from the generated, git-ignored
`Config/BuildMetadata.xcconfig`, which includes `Local.xcconfig` and supplies
the `WhaleReinGitCommit`, `WhaleReinGitBranch` and `WhaleReinBuildTime`
Info.plist keys (falling back to `unknown` when git is unavailable). The
generated Info.plist carries `WHALEREIN_BUILD_CHANNEL` as the
`WhaleReinBuildChannel` key, and the display names are `WhaleRein Dev` (Debug),
`WhaleRein Preview` (Preview) and `WhaleRein` (Release). `BuildInfo` reads
these values for the Developer Tools panel and fails closed to the prod channel
when the channel value is missing or unknown.

Preview has its own bundle identifier, so it can be installed next to the prod
app on one device. Debug and prod share `com.whalerein.ios`, so they replace
each other. Every channel keeps the `whalerein` URL scheme: Core only accepts
`whalerein://auth/callback`, and `ASWebAuthenticationSession` captures the
callback in-process, so a channel-suffixed scheme would be rejected. Deep
links are therefore not separated per channel.

Preview is a local validation artifact only. Never upload it to GitHub Releases
or an app store; only the prod `Release` build is publishable.
`release-surface-scan.sh` scans only that prod build for developer surface
markers, and `verify-build-channels.sh` asserts the channel contract in CI.
Signing is not channel-specific: the team comes from `Local.xcconfig` with
automatic signing, and only the prod `Release` configuration is archived for
distribution.

## Architecture

```
WhaleRein/
  App/            App entry, composition root, launch options, preferences, configuration, coordinators
  Bridge/         AppStateBridge (+Conversation, +Sessions, +Pairing, +Services)
  Debug/          Scenario catalog and State Gallery (Debug only)
  Domain/         lightweight client values, UniFFI extensions, errors, Keychain/File secret stores
  Features/       transition notes only; legacy feature code is removed
  Fixtures/       ScenarioBuilder preview helper (#if DEBUG)
  Platform/       logging, imaging, keyboard, background execution, notifications, Live Activity
  Presentation/   @Observable platform sheet models, Markdown parser, L10n
  StreamMarkdown/ explicit-part Markdown renderer (see its README)
  Views/          SwiftUI screens and reusable rows
  Resources/      Localizable.xcstrings, Assets.xcassets
WhaleReinTests/         XCTest + Swift Testing unit tests
WhaleReinSnapshotTests/ Golden-image suites (Suites/) + harness/fixtures (Support/)
                        and committed baselines (__Snapshots__/)
WhaleReinUITests/       XCTest UI tests
WhaleReinIntegrationTests/ Stack-backed Integration suite
Config/WhaleRein-Info.plist
Config/WhaleRein-Debug-Info.plist
Config/BuildMetadata.xcconfig (generated, git-ignored)
TestPlans/{Unit,Integration,UI,Snapshot}.xctestplan
scripts/{build,generate-project,release-surface-scan,verify-build-channels}.sh
```

The project uses `PBXFileSystemSynchronizedRootGroup` (Xcode 16+) so files added
to the source folders join their target automatically.

Controls use native `.glass`/`.glassProminent` styles and the composer and
approval card use `glassEffect` on iOS 26, with material fallbacks on iOS 18.
Message content and code blocks stay on content surfaces. The navigation bar is transparent and uses the iOS 26 soft scroll-edge blur so
the conversation scrolls beneath the title and glass toolbar controls.
Connection, running and watch-ended state sit with the composer instead of a
header row under the title bar.

### Core bridge boundary

`AppStateBridge` (`Bridge/AppStateBridge.swift`) is the single seam between
SwiftUI and Rust Core (`MobileAppController`). It opens the controller off the
main thread, surfaces Core's generated `ErrorCode` (wrapping it as
`ShellError`) without forwarding raw Core text, stores immutable
`StoreSnapshot` projections, applies streaming
`LiveDelta` updates, and dispatches `AppAction` intents. Pairing, the
conversation transcript, history, queue, approvals, questions, session
management, attachments, diagnostics and Host connection rows all come from
Rust Core. Debug scenarios use `MobileAppController.scenario(scenarioId:)`
instead of a separate Swift fixture implementation. Capabilities come from
Core's `AppSessionCapabilities`: Source `deliveryModes` (`start_if_idle`,
`steer`, `enqueue_after_run`) and `interrupt`; missing capabilities are never
defaulted. A conversation store ready state marks the screen online, while
Host connection rows still report degraded, reconnecting and offline.
`AppStateBridge` applies controller snapshots and deltas under the active watch
generation, so a late result from a previous session cannot enter a new
conversation.

Domain types mirror the plan's binding contract: `HostSummary`,
`SessionSummary`, `PairingPrompt`, `Approval`, `ConversationMessage` /
`ConversationBlock`, `DeliveryChoice`, `ConnectionStatus`, `DiagnosticsReport`,
and `CommandReceipt`.

### Scene lifecycle

`AppSceneLifecycle` is the one ordered owner of `active`/`inactive`/`background`
notifications. `RootView` hands each `scenePhase` change to
`AppRuntime.scenePhaseDidChange` synchronously, so the phase is recorded and the
ordered work is serialized before any asynchronous work starts. For an accepted
`background` transition the runtime also requests a UIKit background task
assertion synchronously, before the first await, through the injected
`BackgroundExecutionProviding` seam (`UIKitBackgroundExecutionProvider` in
production, a deterministic fake in unit tests).

- `inactive` pauses the approval clock and scroll animation, and keeps the
  healthy watch, its sequence cursor, the Host probe and the event subscription.
  It performs no network call and never shows an artificial offline state.
- `background` additionally persists the draft, stops the Core watch exactly
  once and stops the Host monitor before the ordered work returns. The app-level
  event consumer stays alive so no second subscription is created. The assertion
  is ended exactly once on completion or by the OS expiration handler, which
  ends it before the process can be terminated and records
  `scene.background.expired` in the redacted app log.
- The assertion is the production lifetime guarantee, and it is bounded: iOS
  grants roughly 30 seconds. Ordered work runs inside it, but a 60-second Core
  dispatch can still outlive the window; if expiration fires, the process may
  suspend before a wedged call settles. The runtime does not claim draft or
  watch durability beyond the assertion window.
- `active` after a brief interruption keeps the current authorized view without
  a resubscription. After a real background entry the scene is marked resumed
  immediately and Core's `Resume` action restarts Host monitoring and reloads the
  current Host's sessions in the background; the open conversation's watch is
  reattached by its own fenced task. This is a silent background reconnect: the
  last authorized frame stays on screen, there is no blocking surface and no
  transition waits for a network read.
- Notifications are coalesced per phase and carry a monotonic generation. A
  completion from an older transition cannot resume a watch, settle the
  suspended observation or refresh a surface after a newer phase arrived. Real
  transport loss and grant revocation still surface through their existing
  paths.
- The shell's `NWPathMonitor` observer dispatches Core's `NetworkRestored` action
  on a real connectivity change (never on the initial baseline) so a reconnect
  sleeping on its backoff starts immediately. The monitor is created once per
  runtime and cancelled on deinit.

### Launch arguments

A Debug build accepts `-ui-scenario <id>` to launch a scenario from
`Debug/Scenario/ScenarioCatalog.swift` using a fresh isolated fixture root. A
normal launch and `-integration-fixtures` use the live Core service. The system
handles options such as `-AppleLanguages (zh-Hans)` and `-AppleInterfaceStyle Dark`.

Developer Tools is compiled into the Debug and Preview channels and is
available before pairing and under Developer in Settings; Release has none. It
shows the build channel and metadata, the Staging/Local service options, the
developer-status toggle and Diagnostics. State Gallery, fixture scenario
selection and fixture exit remain Debug-only and use the same scenario catalog
as previews and UI tests. Fixture data and logs use a separate app-owned
temporary directory.

### Storage

- Authoritative configuration: `Application Support/WhaleRein/client/app.toml`
  with `[app] active_instance`/`reasoning_visible` and typed
  `[instances.<id>]` tables. It is created only when absent and contains Cloud
  production and Standalone; legacy root `preferences.json`/`core/` are never
  read, migrated or deleted.
- Per-instance state: materialized Core config at
  `client/instances/<id>/instance.toml`, Core data at
  `client/instances/<id>/data`, imported CA at
  `client/instances/<id>/ca.pem`, and last-selection UI state beside them.
- Secrets use `KeychainSecretStore` with per-instance service
  `com.whalerein.ios.secrets.<instanceId>` (staging
  `com.whalerein.ios.staging.secrets.<instanceId>`) and
  `kSecAttrAccessibleWhenUnlockedThisDeviceOnly`. No secrets are written to
  UserDefaults or logs. Integration tests use a disposable service name per case.
- Drafts and cached history are owned by Core, scoped to profile, Host and
  session, and cleared by a confirmed revocation.

### Screens

1. Welcome and invitation: the Cloud welcome screen offers hosted sign-in and
   a self-hosted action that switches to Standalone; a Standalone invitation
   accepts `whalerein://pair?...` via `onOpenURL` or a paste field, validates
   locally, and shows the explicit Host fingerprint prompt with confirm/decline,
   expiry and lost-result copy. A Cloud sign-in whose exchange response is lost
   is recovered through Core (`CloudAuthRecover`) before a retry starts a new
   attempt, and Cancel is shown only while the sign-in attempt is cancellable
   (`starting`/`authorizing`). Pairing success goes straight to the
   conversation. Service selection lives in Settings (Cloud production or
   Standalone) and, in Debug and Preview builds, Developer Tools (Staging and
   Local) with explicit switch confirmation.
2. Conversation root: launch restore sets the initial root with **one** Core
   `Bootstrap` dispatch. Core publishes the local cache projection (paired auth,
   authorized Hosts and the last/default Host's cached sessions) before that
   dispatch returns, so the shell leaves the full-screen restoring state on that
   projection and lets the fenced background branches refresh the authoritative
   shell, Cloud directory and session page in place. The full-screen restoring
   state remains only when there is no local projection at all (first launch or
   a signed-out Cloud install); a paired workbench instead shows a lightweight
   connecting indicator while the authoritative shell lands. The shell selects
   the remembered last-session Host when it is still authorized, otherwise the
   default Host, first online Host or first Host. Cold-start **Policy A**
   resumes the remembered `lastSessionId` only
   when that Host and session are still present and the session is running or
   waiting for confirmation; otherwise it lands on the Main Workbench instead
   of opening a session. Fixture scenarios open the remembered session or the
   first session. A missing remembered session does not fall back to the most
   recent session; deep links and sessions opened during bootstrap win over the
   default landing. Restoring, no-Host, no-session and error states are explicit
   and offer a retry or a "Choose session" action.
3. Adaptive Host/session switcher: compact widths keep the bottom sheet opened
   from the conversation toolbar (`sessions.hostSwitcher`) with medium/large
   detents. At 720 pt and wider (iPhone landscape, iPad, wide Mac Catalyst
   windows) the switcher becomes a persistent 300 pt left sidebar beside the
   conversation, separated by a `Divider`, and the toolbar button is hidden to
   avoid duplicate controls. Both presentations use the same
   `SessionSwitcherContent`: every authorized Host with text online state and a
   selected checkmark, then the selected Host's sessions sorted by recent
   activity with cached/loading/empty/error states and a checkmark on the open
   conversation. Tapping a Host loads its sessions in place; tapping a session
   replaces the root conversation (and dismisses the sheet when it is open).
   There is no separate Host or session page and no back button to one.
4. Conversation: stable transcripts with lazy rows for long histories and eager
   rows for short or accessibility-size transcripts, plain-text streaming
   preview, native Markdown for committed assistant text (AttributedString inline + fenced code parser),
   typed tool/notice/question/approval rows, copy confirmation, approval card
   with Allow Once/Reject bound to version+digest, user-message context actions
   (copy, Edit in Composer, select text), approval detail rows with one-tap copy
   of the review action and target, a next-review capsule in the toolbar while
   another session of the Host waits on the user, composer with draft,
   capability-aware Send/Steer/Queue, Stop and uncertain/pending status,
   jump-to-latest while scrolled up, and a cached/offline banner when the open
   session came from cached sessions.
5. Diagnostics: HTTPS/WebSocket stages per Host, versions, correlation IDs,
   redacted preview, explicit New capture and Share actions. Share stages one
   app-private protected copy and opens the system share sheet once with no
   intervening in-app confirmation; the copy is removed on completion or
   dismissal. Reachable from Settings.
6. Settings: account email/status, a service-mode row opening the Cloud
   production/Standalone selector with explicit switch confirmation, computer
   and default-Host selection, preferences (reasoning visibility and Running
   delivery), Diagnostics and app version support entries, Standalone-only
   forget/revoke with confirmation, and Cloud sign-out with confirmation and
   pending notice. Reachable in one tap from the conversation toolbar
   (`sessions.settings`). Debug and Preview builds add a Developer entry
   labelled with the build channel that opens build metadata, the Staging/Local
   service options, the developer-status toggle, Diagnostics, Core revision and
   data location; Debug also exposes State Gallery, the Markdown showcase and
   fixture reset. Forget and revoke return to the invitation flow and clear
   identity-scoped switcher state (selected Host, pending routes and remembered
   create choice); starred workspace pins
   (`@AppStorage("sessions.pinnedWorkspaces.v1")`) are a device-level UI
   preference that is intentionally kept.

### Fixtures and determinism

`FixtureCatalog` generates a 320-row transcript with Markdown, fenced code,
tool results, notices, questions, an approval, and a final code block. Content
is derived from a SplitMix64 seed, never the wall clock or system RNG. Multiple
Hosts and sessions are included, `travel-laptop` is offline and exercises the
cached path. A scripted stream emits deterministic `LIVE-STREAM-CHUNK` previews
and a final message. Clock and random generator are injected into the fixture
service for tests.

### Localization and accessibility

- `WhaleRein/Resources/Localizable.xcstrings` is a String Catalog with `en` and
  `zh-Hans` entries for all `L10nKey` cases (plus format strings and legacy
  entries outside `L10nKey`). The two Info.plist usage strings live in
  `Resources/InfoPlist.xcstrings`, not this catalog. Views use `L10nKey` /
  `Text(LocalizedStringKey)`; no user-facing English is hardcoded in views.
  `LocalizationTests` and `LocalizationSourceScanTests` fail when a catalog
  entry misses either language; format-placeholder checks cover the plural,
  `%lld` and `%@` keys.
- Stable accessibility identifiers are grouped by surface below. Every listed
  name exists in Swift source (`Views`, `Debug` and `StreamMarkdown`):
  - Welcome, pairing and service selection: `cloud.signIn`,
    `cloud.selfHosted`, `cloud.signingIn`, `cloud.signIn.cancel`,
    `cloud.signOut`, `cloud.directory.*`,
    `cloud.host.<hostId>`, `cloud.host.connect.<hostId>`,
    `cloud.host.open.<hostId>`, `invitation.field`, `invitation.paste`,
    `invitation.continue`, `invitation.resume`, `pairing.confirm`,
    `pairing.decline`, `pairing.fingerprint`, `pairing.serverOrigin`,
    `pairing.insecureHttpWarning`, `pairing.cancel`, `service.option.<id>`,
    `service.confirm`, `keychain.locked.*`, `revoked.pair`, `revoked.forget`.
  - Standalone pairing container: `standalone.back`, `standalone.scanner`,
    `standalone.scanner.requesting`, `standalone.scanner.denied`,
    `standalone.scanner.unavailable`, `standalone.scanner.error`,
    `standalone.clipboardPill`, `standalone.actionBar.link`,
    `standalone.actionBar.ca`, `standalone.drawer`, `standalone.drawer.close`,
    `standalone.linkField`, `standalone.continue`, `standalone.paste`,
    `standalone.ca.status`, `standalone.ca.importFile`, `standalone.ca.paste`,
    `standalone.ca.pemField`, `standalone.ca.importPEM`, `standalone.ca.remove`,
    `standalone.ca.working`, `standalone.tlsUntrusted`,
    `standalone.serverMismatch`, `standalone.localNetwork`,
    `standalone.flowError`, `standalone.retry`, `standalone.completed`.
  - Settings self-hosted computers: `settings.addHost`,
    `settings.standaloneHosts.host.<hostId>`, `settings.standaloneHosts.empty`,
    `settings.standaloneHosts.caStatus`, `settings.standaloneHosts.caImport`,
    `settings.standaloneHosts.caRemove`, `settings.standaloneHosts.working`,
    `settings.standaloneHosts.noPush`, `settings.standaloneHosts.remove`,
    `settings.standaloneHosts.removeConfirm`,
    `settings.standaloneHosts.detail.name`,
    `settings.standaloneHosts.detail.accessOrigin`,
    `settings.standaloneHosts.detail.fingerprint`.
  - Sessions and switcher: `sessions.hostMenu`, `sessions.hostMenu.<hostId>`,
    `sessions.moreMenu`, `sessions.moreMenu.projects`, `sessions.settings`,
    `sessions.create`, `sessions.addHost`, `sessions.agentsPill`,
    `sessions.agentChips`, `sessions.agentChip.<chipId>`,
    `sessions.workspaceRail`, `sessions.workspace.all`,
    `sessions.workspace.<cwd>`, `sessions.workspace.directory`,
    `sessions.search.workspace.<cwd>`, `sessions.archivedToggle`,
    `sessions.loadMore`, `sessions.clearFilters`,
    `projectsSheet.close`, `projectsSheet.row.<cwd>`,
    `projectsSheet.pin.<cwd>`, `projectsSheet.create.<cwd>`,
    `session.row.<sessionId>`, `session.status.running`,
    `session.status.queued`, `session.status.needsConfirmation`.
    There are no `switcher.close`, `session.sidebar`, `sessions.modePicker`,
    or `host.row.<hostId>` identifiers.
  - Conversation, composer and pending input: `conversation.jumpToBottom`,
    `conversation.restoring`, `conversation.placeholder`, `conversation.connecting`,
    `conversation.empty`, `conversation.nextReview`,
    `conversation.error`, `conversation.retry`,
    `conversation.history.loadOlder`, `conversation.history.retry`,
    `conversation.history.windowCapped`, `conversation.upgradeRequired`,
    `conversation.upgradeRetry`, `message.<messageId>`,
    `message.turnFooter`, `message.workDisclosure`, `tool.<callId>`,
    `queue.header`, `queue.edit.<itemId>`, `approval.<approvalId>`,
    `approval.allow.<approvalId>`, `approval.deny.<approvalId>`,
    `approval.copy.reviewAction.<approvalId>`,
    `approval.copy.reviewTarget.<approvalId>`,
    `question.submit.<batchId>`, `composer.input`, `composer.send`,
    `composer.stop`, `composer.model`, `composer.error`, `connection.status`,
    `create.directory.<title>`, `create.customPath`, `create.submit`,
    `details.technical`, `receipt.status`.
  - Rich content and attachments: `code.header.<messageId>-<ordinal>`,
    `code.copy.<messageId>-<ordinal>`, `code.copied`,
    `markdown.table.<messageId>-<ordinal>`, `attachment.<attachmentRef>`,
    `attachment.error.<attachmentRef>`,
    `attachment.unavailable.<attachmentRef>`, `attachment.preview.share`,
    `attachment.preview.copy`, `attachment.preview.loading`,
    `attachment.preview.unavailable`, `attachment.preview.tooLarge`.
  - Diagnostics, Settings and Developer Tools: `diagnostics.preview`,
    `diagnostics.fullReport`, `diagnostics.share`, `diagnostics.refresh`,
    `diagnostics.error`, `diagnostics.retry`, `diagnostics.host.<label>`,
    `diagnostics.local.<label>`, `settings.coreRevision`,
    `settings.serviceMode`, `settings.service.option.<id>`,
    `settings.service.confirm`, `settings.support`,
    `settings.support.diagnostics`, `settings.support.exportLogs`,
    `settings.deviceManagement`, `settings.forget`, `settings.revoke`,
    `settings.cloudSignOut`, `settings.cloudAccount`, `settings.appVersion`,
    `developer.tools.exitFixture`, `developer.resetFixture`,
    `gallery.scenario.<scenarioId>`, `showcase.done`.
  - Retired names that are **not** identifiers: `conversation.switcher`,
    `conversation.settings`, `composer.field`, `conversation.jumpToLatest`,
    `conversation.connectionStatus`, `sessions.retry`,
    `tool.expand.<blockId>`, `approval.card.<id>`, `approval.allowOnce` and
    `approval.reject` (the latter two are localization strings, not IDs).
- State is conveyed by text and shape as well as color; semantic system colors
  support light and dark appearance; Dynamic Type is allowed through
  `.accessibility5`. The persistent sidebar uses a native sidebar list over
  `.regularMaterial`, not a hardcoded light color, and selection is carried by
  checkmarks and `Selected`/`Last opened` text as well as color.
- The Cloud sign-in progress screen combines its spinner and status text into
  one `cloud.signingIn` accessibility element and, while the attempt is
  cancellable (`starting`/`authorizing`), keeps the optional Cancel button
  (`cloud.signIn.cancel`) a separate focus stop, so VoiceOver can cancel
  sign-in without activating the status element. The Cancel action is omitted
  during launch restore and the in-flight callback exchange
  (`CloudSignInPhase.isCancellable`). VoiceOver focus order itself is
  not observable from the unit or snapshot targets; that part is manual/UI
  coverage.
- The Live Activity lock-screen, expanded-island, compact and minimal views
  assemble their VoiceOver label in
  `SessionActivityDisplayModel.accessibilityLabel`: privacy mode replaces the
  hidden title with the phase label, the phase is announced once, and empty
  title/host/pending/stale parts are skipped. The compact island labels only
  its trailing status (the leading brand mark is decorative), the widget's
  expanded bottom content owns the expanded-island label and clamp, and every
  tappable surface carries the button trait; all text-bearing form factors
  clamp Dynamic Type at `.accessibility1`. `LiveActivityAccessibilityWiringTests`
  guards this source wiring. The first-run permission prompt keeps the medium
  sheet at standard text sizes and uses a large, scrollable sheet at
  accessibility Dynamic Type sizes so its title, body and primary action label
  wrap instead of truncating.
- At accessibility sizes and for transcripts of 50 messages or fewer the
  transcript uses an eager `VStack` because `LazyVStack` did not reliably
  realize rows after a large text-size change or an adaptive session
  replacement; longer histories remain lazy.
- The app supports iPhone portrait and both landscape orientations; iPhone
  upside-down remains disabled. iPad supports all four orientations. Mac
  Catalyst windows are freely resizable and can cross the 720 pt breakpoint.

### Session switcher

Sessions are the primary switcher content. The current Host is one compact
`Menu` picker row; sessions are grouped by workspace derived from `cwd` and
shown as one-line rows (running state, title, system-rendered last-active time).
A single workspace renders as a flat list. The sheet uses a plain list for
density; the wide sidebar keeps `.sidebar` styling.

### Diagnostics visibility

Diagnostics is available from Settings in every build channel. Developer Tools
in Debug and Preview builds also provides a shortcut to the same diagnostics
view.

## Tests

- Unit (`WhaleReinTests`, XCTest + Swift Testing): the full `ios-unit` plan
  (gated StreamMarkdown benchmarks skip unless
  `WHALEREIN_STREAM_MARKDOWN_BENCHMARKS=1`) covers
  invitation parsing, pairing state machine and queued deep links,
  conversation-first launch
  restoration, bounded background assertion ordering/expiration,
  background/foreground suspend and resume, preference migration and
  corrupt-payload recovery, remote revocation and re-pair routes, switcher
  Host/session selection and error/empty states, Host/session scoping and
  stale-watch filtering, delivery policy, optimistic-send echo deduplication,
  send/stop uncertainty reconciliation, clock-driven approval expiry with a
  server-authoritative fast-clock guard, approval refresh merge rules
  (decided/terminal cards survive pending-only lists), offline/concurrent
  approval actionability, draft lifecycle and flush on close/background,
  diagnostics redaction/preview/export, localization completeness and plurals,
  Chinese error/empty states, protocol compatibility including legacy peers,
  Cloud sign-in lost-exchange recovery and cancellable-phase boundaries,
  recoverable locked/unavailable Keychain launches,
  notification push-plan routing/content, the shared resolved-content seam and
  exactly-once decisions, notification routing and tap-to-focus wiring
  (`NotificationRuntimeWiringTests`: an enriched approval tap opens the session
  and queues approval focus; a snapshot mirrors session rows into the App Group
  metadata index), the Live Activity lifecycle (terminal focus, per-route
  dismissal, privacy-priority end and FIFO serialization of overlapping
  start/disable/identity-reset/foreground-replay/system-dismissal checks in
  `SessionLiveActivityCoordinatorTests`), the Cloud sign-in attempt fence
  including a cancelled sheet's late completion and ignoring a foreign-state
  app callback (`CloudSignInRecoveryTests`), the Live Activity VoiceOver label and source-level
  accessibility wiring guardrail (`LiveActivityAccessibilityWiringTests`), the
  adaptive permission-prompt sheet policy,
  scroll anchor/jump logic, the 720 pt adaptive breakpoint (below/at/above and
  representative device widths including Split View widths), Markdown tables and
  the documented link/image policy, the parsed-block cache, and fixture
  determinism. Run `./repo test ios-unit --list` for the current case inventory;
  [docs/testing.md](../../docs/testing.md) records a dated run and warns that
  quoted counts are not current inventory.
- UI (`WhaleReinUITests`, XCTest/XCUIAutomation): **5 fixture smoke tests** —
  idle-ready launch into a conversation, running-tools launch, multi-workspace
  session switcher, model-picker launch, and composer edge-tap focus. The
  broader pairing/revocation/approval/accessibility UI scenarios listed in
  earlier revisions are **not present in this tree**; those flows are uncovered
  by the UI plan (unit tests cover the underlying state machines), and the plan
  contains no automated accessibility audit or VoiceOver test. Real-device
  VoiceOver remains a manual pass; `LiveActivityAccessibilityWiringTests`
  provides source-level wiring evidence for Live Activity grouping, button
  traits and Dynamic Type clamps but does not replace it.
- Integration (`WhaleReinIntegrationTests`): **3 stack-backed XCTest cases**
  present in this tree — pair/list/open conversation, diagnostics capture on a
  live bridge, and same-device draft persistence across restart. The earlier
  21-case AC-01..AC-11 matrix is **not present in this tree**; the stack-backed
  plan requires the local stack/Docker and is not run by default. Each case
  skips with an explicit reason when the stack environment is absent. CI
  owns the plan through the nightly schedule and the `integration` manual
  dispatch suite; hosted macOS runners have no Docker daemon, so the job reads
  `vars.WHALEREIN_IOS_STACK_RUNNER` for a self-hosted macOS runner with Docker
  and Xcode. The Unit plan's `ContractParityTests/testLocalStackParity` remains
  an explicit skip; the live contract comparison is this stack-backed plan, not
  the placeholder.

## Snapshot tests

The client keeps a golden-image baseline for screens, sheets and components.
`WhaleReinSnapshotTests` renders SwiftUI views offscreen with
`pointfreeco/swift-snapshot-testing` and compares them against committed PNGs.
It is a separate hosted unit-test target built only by the `WhaleReinSnapshot`
scheme and the `Snapshot` test plan, so the `WhaleRein` scheme, the `Unit` plan,
`./repo test ios-unit` and unit coverage never build or run it.

```sh
# Alert goldens are device/render dependent; use the iPhone 17 Golden simulator.
UDID=4B73584A-4700-43A6-A18B-FEEB5564FAA4

# Verify every recorded baseline; fails on a missing baseline or a mismatch.
./repo test ios-snapshot --simulator "$UDID"

# Iterate on one suite/class (case-sensitive XCTest-id substring) or one bucket.
./repo test ios-snapshot --only SmokeSnapshots --simulator "$UDID"
./repo test ios-snapshot --only 06_ --simulator "$UDID"

# Record or update baselines.
RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --only <ClassName> --simulator "$UDID"

# Regenerate the offline gallery only.
./repo report snapshots
```

Verify and record `ios-snapshot` on the reference host's **iPhone 17 Golden**
simulator (`4B73584A-4700-43A6-A18B-FEEB5564FAA4`). Alert goldens fail on
other simulators such as iPhone 17e (`0CFAE2E6`), which is a device/render
constraint rather than a UI regression. `assertSnapshotAlert` captures the
alert's labels and buttons but not its Liquid-Glass card, so dense Settings
content can show the copy over the rows behind it (production is unaffected);
`assertSnapshotSheet` does not model full sheet chrome. The baselines were
re-recorded on 2026-12-28 on this host's iOS 27.3 (build 24C64) / Xcode 27.3
(27C47) toolchain; the previous PNGs predated that runtime. Visual review of a
sample of the refreshed frames against their generated `.diff.png` images
(root, onboarding, sessions, conversation, composer, rich content and
settings) shows the drift is text antialiasing, Liquid-Glass material and
dark-mode background-gradient rendering — no screen, sheet or component moved
or changed layout. The full verify reports **311 cases, 311 passed** in two
consecutive runs (the 310 earlier cases plus the new `diagnostics/loaded`
frame); the isolated `--only Bucket07DiagnosticsSnapshots` suite also passed
twice (3/3). Both capture-bearing diagnostics frames are pinned by the same
Debug-only `DiagnosticsModel.captureOverride` seam, which compiles out of
Release so the production bridge path is unchanged:
`SettingsBucketFixtures.diagnosticsLoadingModel()` starts the sheet's load and
holds it open, so the committed `idle-loading` PNG is the "Loading" spinner
frame every run instead of racing the asynchronous capture, and
`SettingsBucketFixtures.diagnosticsLoadedModel()` injects a fixed synthetic
capture — fixed capture time, fixed app/Core/protocol versions, one synthetic
Host label and no retained failure — so the `loaded` PNG renders the summary,
facts and Host row without Core's generated `source:<fingerprint>` revision or
any real Host fact.
`pending-queue-edit` expands its medium sheet during capture, but its refreshed
baseline is the expanded frame and passed both full verifies. The refresh
record rewrote 80 baselines: the 79 toolchain-refreshed PNGs plus the
re-recorded, now-stable `idle-loading` frame; the bucket's `diagnostics/failed`
re-recorded byte-identical and no baseline outside `07-settings` changed. A
follow-up record added only the `diagnostics/loaded` baseline and left every
other PNG unchanged, so the diagnostics sheet is now fully snapshotted.

References live under
`apps/ios/WhaleReinSnapshotTests/__Snapshots__/<bucket>/<kind>/<component>/<state>__<variant>.png`
(buckets `01-root` … `07-settings`; kinds `screen`, `sheet`, `component`;
variants `iphone_light`, `iphone_dark`, `ipad_light`,
`iphone_light_largefont`). Every run exports the rendered image to
`.local-docs/snapshots/latest/<bucket>/<kind>/<component>/…png` and a
`<state>__<variant>.diff.png` for mismatches, appends one JSON object per
snapshot to `.local-docs/snapshots/results.jsonl`, writes `run.json`, and the
`ios-snapshot` lane regenerates `.local-docs/snapshots/index.html`. `.local-docs/`
is untracked, so PNGs can be inspected directly instead of unpacking `.xcresult`.

Rendering is deterministic: `Support/SnapshotHarness.swift` fixes locale
`en_US`, timezone `UTC`, Gregorian calendar, display scale `2.0`, the
`2026-01-01T00:00:00Z` clock, animations off, and the iPhone `393×852 pt` /
iPad `1024×768 pt` canvases, and injects `colorScheme` and `dynamicTypeSize`.
Capture goes through a zero-safe-area window attached to the app's
`UIWindowScene`, made key and captured with `drawHierarchy(afterScreenUpdates:)`
after freezing time-based Core Animation, so iOS 26/27 Liquid Glass, material
surfaces and SF Symbols composite as they do on screen; `CALayer.render` remains
a documented lossy fallback for hosts without a window scene. The comparison
tolerance is `precision: 0.999, perceptualPrecision: 1.0`. With perceptual
comparison disabled, the library compares sRGB 8-bit premultiplied RGBA bytes;
`precision: 0.999` is therefore a **0.1% byte budget**, not a 0.1% pixel budget.
For a 786×1704 screenshot (5,357,376 RGBA bytes) that permits 5,357 differing
bytes: up to 0.4% of pixels differing in one channel, or ~0.133% differing in
all three RGB channels. The render-server capture path can move a handful of
glass-edge pixels by one channel value between runs; that budget absorbs the
dither while still failing real layout/color/text regressions.
`SnapshotComparatorContractTests` brackets the 5,357-byte budget (4,716
differing bytes pass, 7,074 fail) and verifies a 1pt text shift fails.
Perceptual comparison is disabled because the library's
CoreImage/Metal `CILabDeltaE` path amplified sub-pixel Display P3 dither into
synthetic mismatches and flaked under load.
Bucket suites live in `WhaleReinSnapshotTests/Suites/`, shared fixtures in
`Support/SnapshotFixtures.swift`, bucket fixtures in
`Support/Fixtures_<bucket>.swift`; the harness API is frozen by
`.local-docs/plans/2026-12-20-golden-snapshot-contract.md`.

Direct `xcodebuild test -scheme WhaleReinSnapshot -testPlan Snapshot` runs also
work without the repo runner: create `.local-docs/snapshots/record.marker` (or
set `RECORD_SNAPSHOTS=1`) before the run and remove it afterwards to record.
`WHALEREIN_SNAPSHOT_REFERENCE_ROOT`, `_ARTIFACT_ROOT`, `_REPO_ROOT`, `_RECORD`
and `_RUN_CONFIG` override the derived paths and run metadata; the repo runner
injects absolute worktree paths because it builds from a mirror copy of the
tree.

Baseline PNGs are covered by the repository's Git LFS rules (`*.png`), so a CI
checkout that runs the Snapshot plan needs `lfs: true` or the baselines are LFS
pointer files. The Snapshot plan is not a required CI gate yet.

## Known limitations

- No iOS 18 simulator runtime is installed, so Simulator evidence on the
  current reference host is from iOS 27.2 against a deployment target of 18.0.
  No physical-device or iOS 18 evidence exists.
- Build and verification destinations omit `OS` so they resolve to an installed
  runtime; `scripts/build.sh` accepts an explicit `DESTINATION` to pin one.
- The system share sheet is not completed by UI automation; export content and
  staging/cleanup are verified by unit and integration tests.
- The local stack uses plaintext loopback HTTP/WebSocket and one seeded session
  served by the Rust Host and DSH App Server. Deployment TLS and multi-Host
  behavior have separate validation.
  Cross-session watch switching cannot be exercised with one session; the watch
  replacement/ordering variant is covered by this suite and the cross-session
  variant by Core and UI fixture evidence.
- Paste-board reading is implemented but not exercised by UI tests because iOS
  may show a system paste prompt. Link opening is covered by unit tests and the
  `onOpenURL` wiring; the UI plan types the invitation into the field.
- App icon artwork is an empty placeholder set; this does not affect tests.
- Textual was not adopted; the app uses a small native Markdown renderer
  (`MarkdownParser` + `MarkdownView`).
- UI test execution adds `-AppleLanguages (en)` for English runs so results do
  not depend on the host simulator language; Simplified Chinese runs pass
  `-AppleLanguages (zh-Hans)`.
- Push notifications and Live Activities are implemented, but their coverage is
  layered rather than end-to-end. Unit tests cover the local-notification
  coordinator, remote registration and token mapping, the shared push-payload
  parser and enrichment helpers, the App Group metadata index (including
  corrupt/foreign-schema recovery), notification routing, the runtime wiring
  (enriched approval tap → session open + queued approval focus; snapshot →
  metadata-index mirror; `NotificationRuntimeWiringTests`), the Live Activity
  lifecycle (terminal focus, per-route dismissal, privacy-priority end;
  `SessionLiveActivityCoordinatorTests`, including FIFO serialization of
  overlapping start/disable/reset/replay/dismissal checks), the Cloud sign-in
  attempt fence (`CloudSignInRecoveryTests`, including foreign-state app
  callback demux), the NSE content/routing seam
  (`NotificationPushUserInfo`, `NotificationPushContent`, `resolvedContent`),
  including routing-key/content resolution and the app-router round-trip, the
  exactly-once delivery gate (`NotificationPushPlanTests`), the Live Activity
  VoiceOver label and source-level accessibility wiring
  (`LiveActivityAccessibilityWiringTests`), the adaptive permission-prompt sheet
  policy, and the settings model; the tap-to-focus selection
  (`PendingInputSlotView.matchingIndex`) and the runtime focus queue are
  unit-tested, while the SwiftUI sheet that auto-presents for the focused item
  is not UI-automated;
  snapshot tests cover the notification settings page (including its largefont
  golden), the permission prompt (including the AX3 largefont and AX5 override
  goldens) and the Live Activity content views (including the expanded-content
  largefont golden). The Notification Service Extension's own sources
  (`WhaleReinNotificationService/NotificationService.swift`) are not compiled
  into any test target, so the remaining shell wiring (mutable-copy fallback,
  `UNMutableNotificationContent` property assignment, `Bundle.main` App Group
  store/localization lookups and system callbacks) is not covered by automated
  tests. APNs delivery, extension execution and ActivityKit rendering require a
  signed physical device, and the UI plan cannot inject an OS URL or
  notification delivery. The in-app `onOpenURL` path and the queued-link
  behavior are covered by unit tests, so the deep-link delivery itself has no
  UI-automation evidence.
- Real-device VoiceOver grouping/activation for Live Activity remains a
  physical-device pass: whether ActivityKit exposes compact trailing as a
  separate focus stop, groups the expanded bottom element, and triggers the
  `.isButton`/`widgetURL` action correctly cannot be verified from unit or
  snapshot targets. The source-level grouping, button traits and
  `.accessibility1` clamps are guarded by `LiveActivityAccessibilityWiringTests`,
  and the notification settings page now has a largefont golden. At AX5 the
  permission prompt needs a scroll gesture on a real sheet on a typical-height
  device; the structural `ScrollView` + large detent is policy-tested and the
  tall-canvas golden proves the content wraps, but the gesture is not
  UI-automated.
- Background suspension relies on a UIKit background task assertion bounded by
  iOS (roughly 30 seconds). Work that outlives the assertion window, such as a
  Core dispatch wedged for its 60-second bound, may be cut off by suspension;
  the expiration is logged and the foreground resume reconciles from Core.
- iPad wide-layout UI evidence is not present in this tree (there is no
  `WideLayoutUITests` target); the 720 pt adaptive breakpoint is covered by
  unit tests. The sidebar uses the same 720 pt breakpoint as iPad Split View
  and Stage Manager windows; a 500 pt Split View column falls back to the
  compact switcher by design.
- Link policy: only `http`, `https` and `mailto` links are tappable. Other
  schemes (`javascript:`, `file:`, custom schemes) are rendered as plain text.
  Remote images are replaced with their alt text and never fetched. Raw HTML is
  displayed literally and not rendered. Pipe tables render as a native grid.
- Approval expiry is server-authoritative. The local timer asks the Host to
  refresh at the deadline; a Host that still reports the request pending wins
  over a fast local clock. Offline, the locally expired request is shown as
  expired and decisions stay disabled.
- The authoritative app document is not authoritative for pairing state; Core
  still owns the device identity. Legacy root `preferences.json`/`core/` are
  deliberately ignored by the new layout, so an upgrade enters fresh Cloud
  onboarding without reading or deleting them.
- A locked Keychain cannot be reproduced on the Simulator (its Keychain is
  always unlocked). The locked/unavailable classification, the recoverable
  service wrapper and the UI state are covered by injected failures; a real
  reboot-before-first-unlock pass needs a physical device and is an
  environmental limitation, not a skipped release check.
- Mac Catalyst has build/link, launch, screenshot and resize evidence (a 1000 pt
  wide window shows the sidebar; a 550 pt window falls back to the compact
  switcher). The Unit and UI plans are executed on the iOS Simulator; no Catalyst
  test plan or signed Mac distribution is part of this milestone.
- No explicit minimum Catalyst window size is imposed because a hard minimum
  would block resizing below the breakpoint. The default window opens wide
  enough for the sidebar and can be resized narrower to exercise the sheet.
