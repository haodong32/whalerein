# iOS client

The iOS client is a native SwiftUI application for iOS 18 and later. It talks
to the same Rust Core as the CLI through a dedicated UniFFI binding. Access and
the Host remain unchanged: the app pairs through a Standalone invitation and
operates existing sessions over the existing encrypted transport.

| To do | Read |
| --- | --- |
| Build or generate the project | [Build](#build) |
| Build a channel or check the channel contract | [Build channels](#build-channels) |
| Run or select tests | [Test plans](#test-plans), [Local integration stack](#local-integration-stack) |
| Understand CI coverage | [CI](#ci) |
| Change launch, navigation, configuration, composer, diagnostics or questions | [iOS client behavior](ios-behavior.md) |
| Check what is unverified | [Known limitations](#known-limitations) |
| Follow layering rules | [`apps/ios/AGENTS.md`](../apps/ios/AGENTS.md) |

| Layer | Path | Responsibility |
| --- | --- | --- |
| App | `apps/ios/` | SwiftUI screens, `AppStateBridge` thin shell, Keychain adapter, localization, accessibility, test plans. |
| Core & FFI | `crates/core/` | Cross-platform `app_state` state machine/policy, pairing, watch orchestration, encrypted cache and drafts, redacted diagnostics, and the unified `WhaleReinMobile` UniFFI export shell (`--features ffi`). |

Dependencies run from the app to the binding to Core. Swift owns rendering,
scroll position, selection and focus, and forwards explicit actions. Core owns
snapshot/watch handoff, order, delivery semantics, approval version binding and
local encrypted state. See [Core architecture](architecture/core.md) and the
[harness contract](architecture/harness-contract.md).

The presentation layer is being rewritten into per-screen MVI slices: one
business state value per screen, a pure reducer, and explicit dependencies from
`AppEnvironment`. The target structure, ownership rules and the "where does this
belong" table live in [iOS client architecture](architecture/ios.md); the rules
agents must follow live in [`apps/ios/AGENTS.md`](../apps/ios/AGENTS.md). During
the rewrite `AppRuntime` owns activation and the legacy `AppModel` is a temporary
bridge that is deleted once every screen has moved.

## Build

Requirements: macOS with Xcode 16.4 or later, Rust with the
`aarch64-apple-ios` and `aarch64-apple-ios-sim` targets. Mac Catalyst also needs
`aarch64-apple-ios-macabi`
(`rustup target add aarch64-apple-ios-macabi`).

```bash
./repo generate ios
open apps/ios/WhaleRein.xcodeproj
```

XcodeGen reads [project.yml](../apps/ios/project.yml) to generate the Xcode
project and installs the pinned XcodeGen release on first use. Regenerate the
project after editing that file.

The shared schemes prepare Rust bindings in a Build pre-action. Build or run
again after changing Rust or UniFFI. The hook checks the binding inputs and the
selected platform slice, then calls the binding scripts when needed. Rust
builds keep default Core features disabled because the app injects the
Keychain `SecretStore`. The hook writes
`apps/ios/Vendor/WhaleReinMobile.xcframework`, matching Swift bindings, and a
recorded revision.

The project compiles the generated `WhaleReinMobile.swift` into a dedicated
`WhaleReinMobile` framework target and links `WhaleReinMobile.xcframework`
there; the app and test targets import the resulting `WhaleReinMobile` module.
The generated project and bindings stay untracked.

The binding-input fingerprint in `apps/ios/scripts/prepare-bindings.py` hashes
whole input directories — `crates/core`, `crates/cloud-account`, `crates/crypto`,
`crates/endpoint`, `crates/stream-markdown-core`, `proto` and `.cargo` — plus
the Cargo files, `contracts/client-environment/catalog.json` and the binding
scripts. Tests, fixtures and documentation under those paths (for example
`proto/v1/WIRE.md`) are part of the fingerprint, so a docs- or test-only edit
there still triggers a full XCFramework rebuild. The iOS CI change decision
mirrors the same list in `tools/repo/src/repo/runners/ios.py`. Narrowing the
fingerprint to runtime sources and schema is a follow-up; until then, batch
such edits and expect a rebuild.

The deployment target is iOS 18.0. The project targets both iPhone and iPad
(`TARGETED_DEVICE_FAMILY = "1,2"`) and enables Mac Catalyst for the app and test
targets. `DEVELOPER_DIR` must point at a full Xcode installation; a
CommandLineTools-only selection cannot build or test the app.

```bash
# iPad
# Keep the simulator's ad-hoc signature. Unsigned simulator apps cannot access
# the Keychain on iOS 27 and later and fail with errSecMissingEntitlement (-34018).
xcodebuild build -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=iOS Simulator,name=<installed iPad simulator>' \
  -derivedDataPath .data/ios-derived/ipad

# Mac Catalyst (compile/link only; no signing identity required)
xcodebuild build -project apps/ios/WhaleRein.xcodeproj -scheme WhaleRein \
  -destination 'platform=macOS,variant=Mac Catalyst' \
  -derivedDataPath .data/ios-derived/catalyst CODE_SIGNING_ALLOWED=NO
```

### Build channels

The three build configurations are the channel axis:

| Configuration | Channel | Dev tools | Optimization | Bundle identifier | App icon |
| --- | --- | --- | --- | --- | --- |
| `Debug` | `dev` | on | `-Onone` | `com.whalerein.ios` | `AppIconDev` |
| `Preview` | `preview` | on | `-O` | `com.whalerein.ios.preview` | `AppIconPreview` |
| `Release` | `prod` | off | `-O` | `com.whalerein.ios` | `AppIcon` |

`ENABLE_DEV_TOOLS` is the compile-time switch for developer tools and
developer-only behavior. `Debug` and `Preview` define it and `Release` does
not, so the switch fails closed. `DEBUG` remains only on `Debug` for fixtures,
the State Gallery, `-ui-scenario` and test-only material. The `WhaleRein-Dev`,
`WhaleRein-Preview` and `WhaleRein-Prod` schemes default their Run and Analyze
actions to the Debug, Preview and Release configurations; the existing
`WhaleRein` scheme stays the tests and CI entry point.

Preview has its own bundle identifier so it can sit next to prod on one device;
Debug shares the prod identifier and replaces it. Every channel keeps the
`whalerein` URL scheme because Core only accepts `whalerein://auth/callback`
and `ASWebAuthenticationSession` captures the callback in-process. Preview is a
local validation artifact: it is never published, `release-surface-scan.sh`
scans only the prod `Release` build, and `verify-build-channels.sh` asserts the
contract from build settings without building.

```bash
CONFIGURATION=Preview apps/ios/scripts/build.sh
apps/ios/scripts/verify-build-channels.sh
```

Operational commands, scheme behavior and build metadata are documented in the
[iOS README](../apps/ios/README.md#build-channels).

## Test plans

| Plan | Command | Covers |
| --- | --- | --- |
| `Unit` | `./repo test ios-unit` | Swift Testing units for conversation state, presentation, delivery, drafts, diagnostics, and localization. |
| `UI` | `./repo test ios-ui` | XCUITest journeys over deterministic fixtures, including navigation, layouts, and accessibility. |
| `Integration` | `./repo test ios-integration` | Stack-backed XCTest journeys over Swift, UniFFI, Rust Core, Access, and a disposable host fixture. |
| `Snapshot` | `./repo test ios-snapshot` | Golden-image record/verify for screens, sheets, and components (separate `WhaleReinSnapshot` scheme). |

Use `--simulator UDID` to select an available device. The command can use a
single available device or a single booted iPhone by default. Use `--only TEXT`
to select a literal substring of a native test ID. Each invocation builds from
its captured source, leases the device, and saves scoped verification facts
under `.data/runs/`. It builds before starting the integration fixture and
removes the private XCTest configuration during cleanup. Debug builds choose a
fixture with `-ui-scenario <id>` from `Debug/Scenario/ScenarioCatalog.swift`.

Focused entry points while the rewrite is in progress:

```bash
./repo test ios-unit --only ConversationBridgeModelTests
./repo test ios-unit --only AppLogStoreTests
./repo test ios-unit --only CoreDiagnosticBridgeTests
./repo test ios-ui --only StateGalleryUITests
python3 apps/ios/scripts/architecture_gate.py
apps/ios/scripts/release-surface-scan.sh
```

Developer Tools is compiled into the Debug and Preview channels and is
available before pairing and in Settings; Release has none. The panel shows the
build channel and metadata, the service/environment selector (Staging, Local),
the developer-status toggle, Diagnostics, Core revision and data location.
State Gallery, fixture scenario selection and fixture reset remain Debug-only
and use the same scenario catalog as previews and UI tests; exiting a fixture
returns to the live runtime. Developer status is a compact `STAGING` or `LOCAL`
watermark in the top-trailing corner, shown only when the active instance is
not production. Developer Tools can hide it for the current run; restarting the
app restores it. It never renders in Release.

### VoiceOver verification

The UI plan runs an automated accessibility audit for Developer Tools and
State Gallery on Simulator. That audit checks descriptions, hit regions and
text clipping; it does not establish how VoiceOver speaks or navigates them.

For spoken navigation, connect an iPhone or iPad and use Xcode's `UI` test
plan with development signing configured. On iOS 27 or later, run
`StateGalleryUITests/testVoiceOverReadsCurrentScenarioAndGalleryItems` on the
device. The test uses an isolated fixture and restores the device's previous
VoiceOver enabled state. It skips on Simulator and on older iOS versions.
On earlier supported iOS versions, enable VoiceOver on the device and manually
check the Developer Tools entry, current scenario, and selectable Gallery rows.
Apple's [accessibility testing guide](https://developer.apple.com/documentation/accessibility/performing-accessibility-testing-for-your-app)
describes testing with VoiceOver on a physical device.

Each GitHub-hosted job pins one image/Xcode/simulator-runtime lane, because
GitHub installs one Xcode major per macOS image and only the per-Xcode image
carries the newest one. The native matrix pins its lanes in
`tools/repo/src/repo/ci.py`; its Unit lane builds the simulator bindings for
XCFramework-only inputs on full events. The Unit and UI plans run on `xcode-27`
with Xcode 27.2 and an iOS 27 simulator. Full verification adds the deployment
baseline: the Unit plan on `macos-15` with Xcode 16.4 and an iOS 18 simulator. A
lane that the runner cannot satisfy fails on the runner inventory, not on a
device name an image may have retired.

Waiting in the queue is an account limit rather than a job defect. GitHub runs at
most five concurrent macOS jobs across all repositories of one account, and a
Unit job holds a slot for roughly forty minutes, so branches that push at the
same time wait behind each other: on 2026-12-18 five iOS runs from one account
kept four macOS jobs running and queued every new one for 10-46 minutes. Moving
a lane to another macOS image does not add slots; shortening the job or reducing
how many branches verify at once is what shortens the wait.

## Golden snapshot tests

`WhaleReinSnapshotTests` is a hosted unit-test target that renders SwiftUI
screens, sheets, and components offscreen with
`pointfreeco/swift-snapshot-testing` (pinned to an exact version) and compares
them with committed PNG baselines. It has its own `Snapshot` test plan and
`WhaleReinSnapshot` scheme; the `WhaleRein` scheme, the `Unit` plan,
`./repo test ios-unit`, and unit coverage never build or run it. The target is
compiled with the Debug app host, so `@testable import WhaleRein` sees the same
localization and fixtures as the app.

```bash
UDID=<simulator-udid>

# Verify; a missing baseline or a pixel mismatch fails the test and writes a diff.
./repo test ios-snapshot --simulator "$UDID"
./repo test ios-snapshot --only SmokeSnapshots --simulator "$UDID"

# Record or update baselines.
RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --only <ClassName> --simulator "$UDID"

# Regenerate the offline acceptance gallery from saved results.
./repo report snapshots
```

Baselines use the cross-platform naming contract
`apps/ios/WhaleReinSnapshotTests/__Snapshots__/<bucket>/<kind>/<component>/<state>__<variant>.png`,
with buckets `01-root` … `07-settings` and variants `iphone_light`,
`iphone_dark`, `ipad_light`, and `iphone_light_largefont`. Each run also writes
`.local-docs/snapshots/latest/…` (the rendered PNG and a
`<state>__<variant>.diff.png` on mismatch), appends `.local-docs/snapshots/results.jsonl`,
writes `run.json`, and regenerates `.local-docs/snapshots/index.html`. Those
artifacts are untracked by design, so agents and reviewers inspect PNGs directly
without unpacking an `.xcresult`.

Determinism is owned by the harness: fixed `en_US` locale, `UTC` timezone and
Gregorian calendar, a fixed `2026-01-01T00:00:00Z` clock, animations disabled,
display scale `2.0`, iPhone `393×852 pt` / iPad `1024×768 pt` canvases, and
injected `colorScheme`/`dynamicTypeSize`. Capture uses a zero-safe-area window
attached to the app's `UIWindowScene`, made key and rendered with
`drawHierarchy(afterScreenUpdates:)` after time-based Core Animation is frozen,
so Liquid Glass, material surfaces and SF Symbols composite as on screen; the
CPU `CALayer.render` path is a documented lossy fallback. Comparison uses
`precision: 0.999, perceptualPrecision: 1.0`: with perceptual comparison
disabled, the library compares sRGB 8-bit premultiplied RGBA bytes, so
`precision: 0.999` is a **0.1% byte budget**, not a 0.1% pixel budget. For a
786×1704 screenshot (5,357,376 RGBA bytes) it permits 5,357 differing bytes —
up to 0.4% of pixels differing in one channel, or ~0.133% differing in all
three RGB channels. The render-server capture path can move a handful of
glass-edge pixels by one channel value between runs; that byte budget absorbs
the antialias dither while still catching layout, color, and text regressions.
`SnapshotComparatorContractTests` brackets the 5,357-byte budget (4,716
differing bytes pass, 7,074 fail) and verifies a 1pt text shift fails.
Perceptual comparison is disabled because the library's
CoreImage/Metal `CILabDeltaE` fast path amplifies tiny Display P3 dither into
synthetic mismatch metrics and flakes under load; the deterministic sRGB
byte-count path is used instead. Baseline
PNGs are tracked by Git LFS (`*.png`), and ordinary CI checkouts skip snapshot
baselines. No CI job currently runs the Snapshot plan; it is a local on-demand
check and not a required gate. The harness API and directory ownership are fixed by
`.local-docs/plans/2026-12-20-golden-snapshot-contract.md`; suites live in
`WhaleReinSnapshotTests/Suites/` and fixtures in `Support/`.

Alert goldens are device- and render-dependent: verify and record them on the
reference host's **iPhone 17 Golden** simulator
(`4B73584A-4700-43A6-A18B-FEEB5564FAA4`). The same baselines fail on other
simulators (for example iPhone 17e), which is an environment constraint, not a
UI regression. `assertSnapshotAlert` captures the alert's labels and buttons
but not its Liquid-Glass card, so on dense Settings content the copy can visibly
overlap the rows behind it while production renders the alert normally;
`assertSnapshotSheet` does not model full sheet chrome, and an autofocused
medium-detent sheet can expand during capture.

On the Golden baseline, the full verify run during the 2026-12-25 patrol reports
248 total / 232 passed / 16 failed, all pre-existing or harness-related:
`07-settings` `diagnostics/idle-loading` embeds the live Core revision,
`05-composer-controls` `pending-queue-edit` hits the medium-sheet capture limit,
and 14 composer-area goldens predate `#187`. Do not re-record these during a
regression-freeze run; they need a separate golden-refresh pass after a pinned
Core-revision seam and a stable sheet capture exist.

## Local integration stack

`tools/ios-stack/` starts the disposable backend and writes a state contract
(invitation URI, Host, session) for the `Integration` plan. It exposes a
token-protected loopback control API for fresh invitations, fixture events,
Access restarts, and WebSocket transport fault injection so transport loss can be tested
while the HTTP API stays reachable. See [tools/ios-stack/README.md](../tools/ios-stack/README.md)
for variables and lifecycle, and [CI test tiers](testing.md#ci-test-tiers) for
self-hosted runner configuration (`WHALEREIN_IOS_STACK_RUNNER`). Live contract
comparison lives in `WhaleReinIntegrationTests` (`ContractParityTests/testLocalStackParity`
stays skipped in the Unit plan).

## CI

`.github/workflows/ios.yml` reports the required `iOS gate` on every PR.
Ordinary PR pushes stay on fast Linux checks: the gate requires the iOS
architecture check and the change decision, while the workflow skips the macOS
`Unit` plan, simulator bindings, UI shards and Release surface scan so ordinary
PRs finish quickly. Heavy native verification runs on `run-full-ci`,
`merge_group`, `main` pushes, nightly and manual dispatch (`unit`, `smoke`,
`full`, `integration`). On those events a revision that touches `apps/ios/`, the
iOS CI lane or `./repo` runs the full matrix, and its `Unit` plan compiles the
prod `Release` configuration for the Release surface scan and runs
`verify-build-channels.sh`, so developer-tool code cannot reach `main`. A
revision that only touches the XCFramework inputs (`crates/core`,
`crates/cloud-account`, `crates/crypto`, `crates/endpoint`,
`crates/stream-markdown-core`, `proto`, `Cargo.toml`, `Cargo.lock`,
`rust-toolchain.toml`, `.cargo`, `contracts/client-environment/catalog.json` and
the binding scripts) also takes the full matrix on those events: its `Unit` lane
proves the Rust bindings still compile for iOS, while the Release scan and UI
shards keep the app-level checks authoritative for every shared input. The
input list is directory-based, so tests, fixtures and `proto/` documentation
such as `proto/v1/WIRE.md` count as binding inputs and trigger a rebuild too.
The required gate waits for a macOS runner when a full run is selected
and the account already runs five macOS jobs elsewhere, so a full revision can
take tens of minutes to report on a busy day. See
[CI test tiers](testing.md#ci-test-tiers).

## Security and accessibility

Secrets live in the device-only Keychain namespace and never in UserDefaults or
the app container. The one exception is the local Cloud instance (`cloud-local`)
in Debug builds, which uses a 0700, complete-file-protection, backup-excluded
file store beside its materialized configuration because the local test stack is
used from Simulator builds where the Keychain identity may be absent. Every
other instance, including Staging and production, keeps the Keychain store.
Drafts and cached conversation data are encrypted by Core and
scoped to the profile, Host and session. A confirmed revocation clears the
affected authorization, cache and drafts while preserving the device identity.
The signed-in directory self-heal for a globally revoked Device is the
exception: Core forgets that dead local identity so the next pairing uses a
fresh one.
Diagnostics are redacted by Core and shared only after an explicit user
confirmation.

Controls on iOS 26 use the native Liquid Glass button styles
(`.glass`/`.glassProminent`); the composer and approval surface use the system
`glassEffect` shape API, with a material fallback on older systems. Message
content, tool output and code blocks intentionally keep content surfaces rather
than glass, matching the platform guidance that glass belongs to controls and
navigation.

The navigation bar is transparent and uses the system soft scroll-edge blur on
iOS 26, so the conversation scrolls beneath the title and glass toolbar controls.
Connection, running and watch-ended state sit with the composer rather than in a
header row under the title bar.

The app supports English and Simplified Chinese through a String Catalog,
VoiceOver labels and values, Dynamic Type including accessibility sizes, and
system light and dark appearance. Status is never conveyed by color alone.

### Color conventions

Follow Apple's [Color guidelines](https://developer.apple.com/design/human-interface-guidelines/color)
with semantic dynamic colors, neutral labels on Liquid Glass, primary label +
checkmark for selection-list options, and the app accent color reserved for
primary/standalone actions (Send, Reload).

## Known limitations

- Physical-iPhone acceptance, Keychain backup behavior, native WebSocket TLS/ALPN on
  a device and Instruments measurements require a signed device and are release
  evidence, not Simulator evidence.
- The local development host may not have an iOS 18 Simulator runtime; the
  deployment target is still 18.0 while Simulator evidence records the installed
  runtime. There is no physical iPad or iPhone evidence.
- Mac Catalyst builds and runs with signing disabled, but `Unit`/`UI` CI plans
  run on the iOS Simulator and no signed Mac distribution exists.
- The loopback stack uses plaintext HTTP/WebSocket, the Rust Host and a pinned DSH
  App Server profile with one seeded session. Deployment TLS and multi-Host
  behavior have separate validation.
- Textual is not adopted in the first baseline. Committed assistant text uses
  native `AttributedString` inline Markdown plus a native block renderer for
  headings, paragraphs, ordered and unordered lists, block quotes, rules and
  fenced code with copy; the package and performance evaluation remains a
  feasibility item.
- Hosted Passkey sign-in, automatic pairing and lock-screen approval alerts are
  outside this client milestone.
