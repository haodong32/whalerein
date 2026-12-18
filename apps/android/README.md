# Android client

The Android client is built with Gradle 9.6.1 and JDK 21. It has four modules:

| Module | Kind | Responsibility |
|---|---|---|
| `:app` | Android application | Single Activity, Compose UI, Navigation 3, system Intents, file pickers, locale resources and the composition root. Product flavors are `gms` and `noGms`. |
| `:state` | Kotlin/JVM library | Screen models, `UiState`, typed Core ports and deterministic JVM tests. It never applies an Android plugin and never imports `android.*`. |
| `:core-bridge` | Android library | UniFFI Kotlin bindings, Rust library packaging, Keystore-backed `SecretStore`, TLS adapters, the app-facing port implementations and the snapshot-driven `ConversationController` used by the production conversation screen. |
| `:stream-markdown-compose` | Android library | Host-independent Compose renderer for the Core StreamMarkdown IR; it ships no parser or math engine and the host injects both. |

`state` is a standalone Gradle build consumed by the root build through
`includeBuild`. It also declares the screen contracts (`ConversationController`
and friends) that `:core-bridge` implements over the shared Rust state machine,
so `:app` never imports generated UniFFI types. That keeps the fast JVM test path independent of the Android
SDK, NDK and any device.

## JDK-only tests

The state module is the ordinary Android unit layer and the only Android target
selected by an ordinary push.

```bash
export JAVA_HOME=/opt/homebrew/opt/openjdk@21
cd apps/android
./gradlew -p state test --console=plain
```

Through the repository runner (from the repository root):

```bash
./repo test --project android-state --json
./repo test --project android-state --only AC-24.focused --json
./repo test --project android-state --list
./repo test --project android-state --coverage --json
./repo check android-state
```

The runner invokes `apps/android/gradlew -p state cleanTest test`, passes
`JAVA_HOME` through when it is set, parses Gradle's JUnit XML
under `apps/android/state/build/test-results/test/`, and saves the repository
report with the tested revision, project, case IDs and statuses.

Focused runs add `-PcaseFilter=<literal case id>`. The state build registers a
JUnit condition that disables every non-matching body before execution, then
parses the full `@DisplayName` from XML. Filter-skipped cases are not selected
evidence: a filtered run that observes only skipped cases is an unmatched
selector, not a pass. A genuinely skipped selected case is reported by an
unfiltered run. `--list` adds `-PcaseList=true`, which disables all bodies
and emits every case display name as a skipped testcase for discovery.
`--coverage` runs `./gradlew -p state cleanTest test jacocoTestCoverageVerification` and
reports JaCoCo line ratios per package from
`apps/android/state/build/reports/jacoco/test/jacocoTestReport.xml`. The state
build enforces a 90% per-package line rule; a package below the gate fails the
saved report. Ordinary push CI does not request Android coverage; full/explicit
verification does.

The `:core-bridge` adapter JVM suite is a separate explicit target. It runs
`:core-bridge:testDebugUnitTest` and needs JDK 21, the Android SDK, Cargo and
`protoc`, but no `adb` or device. It is not selected by an ordinary push; the
full workflow runs it when Android-facing paths are selected.

```bash
./repo test android-bridge-jvm --json
./repo test android-bridge-jvm --only AdapterMappingTest --json
```

## Build and package

```bash
export JAVA_HOME=/opt/homebrew/opt/openjdk@21
cd apps/android
./gradlew :app:assembleNoGmsDebug
./gradlew :app:testNoGmsDebugUnitTest
./gradlew :app:assembleNoGmsPreview
./gradlew :app:installNoGmsPreview
./gradlew :app:bundleNoGmsRelease
./gradlew :app:connectedNoGmsDebugAndroidTest
```

`local.properties` carries `sdk.dir` and is Git-ignored. The application uses one
application ID and one version sequence for both flavors. `noGms` carries no
Google service dependency, manifest entry or initializer. Release packaging is
minified and shrunk.

## Build channels

Channels are Android build types, not product flavors: the `services`
(`gms`/`noGms`) dimension is untouched, so every existing task name
(`assembleNoGmsDebug`, `bundleNoGmsRelease`, `connectedNoGmsDebugAndroidTest`, …)
keeps working and `preview` tasks insert the build type directly
(`assembleNoGmsPreview`).

| Channel | Build type | Developer tools | Optimization | Application ID | Launcher name | Launcher icon |
|---|---|---|---|---|---|---|
| `dev` (local) | `debug` | on | none | `com.whalerein.android.debug` | `WhaleRein Dev` | near-black + gold |
| `preview` (on-device release validation) | `preview` | on | minified + shrunk | `com.whalerein.android.preview` | `WhaleRein Preview` | near-black + lime |
| `prod` (store / GitHub Releases) | `release` | **off** | minified + shrunk | `com.whalerein.android` | `WhaleRein` | plain mark |

`ENABLE_DEV_TOOLS` is a `BuildConfig` boolean that is `false` by default and in
`release`; `debug` and `preview` override it to `true`. `BUILD_CHANNEL` is
`dev`, `preview` or `prod` accordingly. `GIT_COMMIT`, `GIT_BRANCH` and
`BUILD_TIME` are compiled into `BuildConfig` for the developer-tools screen and
fall back to `unknown` when git is unavailable, so a detached, dirty or
archive checkout never fails the build.

`preview` is release-optimized but still locally installable: it is not
debuggable (it behaves like prod), `versionName` carries a `-preview` suffix,
and it signs with the official `release` signing config when one is configured,
otherwise with the built-in debug signing config. `release` keeps the previous
behaviour: official keystore when present, otherwise unsigned. `preview` is a
local/self-built artifact only and is never published.

The launcher name is overridden per build type (`src/debug` and `src/preview`
resources), so `dev` and `preview` are distinguishable from prod on the home
screen.

The launcher icon differs per channel too, using the same mark with a
different colorway: the adaptive-icon foreground references `app_icon_mark`,
and only `src/debug` / `src/preview` override `app_icon_background` and
`app_icon_mark` (near-black + brand gold for `dev`, near-black + lime for
`preview`). The vector geometry is shared, so a channel icon cannot drift from
the product one, and the mark-only `ic_launcher_monochrome` layer stays
unchanged for themed icons. Icon masters and the generator live in
[`assets/brand`](../../assets/brand/README.md).

Artifacts are named by flavor and build type:
`app/build/outputs/apk/noGms/preview/app-noGms-preview.apk` and
`app/build/outputs/bundle/gms/preview/app-gms-preview.aab`.

Prove the channel contract without packaging or a device (only
`generate*BuildConfig` runs):

```bash
apps/android/scripts/verify-build-channels.sh --offline --console=plain
```

It asserts `ENABLE_DEV_TOOLS`, `BUILD_CHANNEL`, `BUILD_TYPE` and
`APPLICATION_ID` for all six variants and fails when a prod build exposes the
developer switch. The Android job of `.github/workflows/full-ci.yml` runs it
next to the existing assemble step.

### Developer tools

`debug` and `preview` builds expose a **Developer tools** section on the
profile settings screen (Profiles → Settings): build metadata (version,
channel, build type, application ID, git commit/branch, build time,
`ENABLE_DEV_TOOLS`), the official Cloud environment switch
(Production/Staging/Local, including the Local-development CA picker), and a
note that applying an environment restarts the app graph. It reuses
`DebugEnvironmentPicker`; the same switch also remains on the Cloud sign-in
screen for those channels, and the `app.whalerein.test` App Link host (declared
by the debug and preview manifests) is accepted only when the switch is
compiled in.

While a non-production Cloud environment is active, a small `STAGING`/`LOCAL`
badge stays overlaid at the top-end of the app (a content description announces
it to accessibility services). Prod builds do not contain the developer-tools
surface: `ENABLE_DEV_TOOLS` constant-folds to `false`, so R8 removes it from
`release`.

The Android Release Rust build emits a shared library with size optimization,
ThinLTO, one codegen unit and RELR relocations. It bundles SQLite without
full-text search, RTree, DBSTAT or runtime extension loading.

Signing is deliberately outside the tracked tree. Local development uses a
repository-local test keystore created by `apps/android/scripts/`; release
signing material comes from environment or keystore properties and is never
committed. Candidate artifacts are identified by application ID, version code
and version name, the signing certificate, the Rust/UniFFI revision embedded by
`:core-bridge`, and the packaged 16 KB-compatible native libraries. The
integration suite checks page alignment with `zipalign -c -P 16` where the SDK
tools are available. A source build is not release evidence; an authorized
signed upgrade and publication run remain separate gates.

## Device suites

These are explicit repository targets, never part of bare `./repo test` and
never selected by an ordinary pull-request push:

```bash
./repo test android-ui --json
./repo test android-integration --json
./repo test android-performance --json
./repo test android-ui --only AC-13.adaptive
./repo test android-ui --list
```

| Target | Gradle tasks by default | Scope |
|---|---|---|
| `android-ui` | `:app:connectedNoGmsDebugAndroidTest` | Compose fixture instrumentation on a compatible target. |
| `android-integration` | `:app:connectedNoGmsDebugAndroidTest` and `:core-bridge:connectedDebugAndroidTest` | App device cases plus the six Core bridge native, Keystore and TLS device cases. |
| `android-performance` | `:benchmark:connectedNoGmsReleaseAndroidTest` | Macrobenchmark with fixed workloads on a physical device. Set `WHALEREIN_ANDROID_PERFORMANCE_TASK` for a different benchmark module. |

`WHALEREIN_ANDROID_INTEGRATION_TASK` replaces the whole integration selection
with one task when a dedicated integration module or task is introduced.

All device suites require `adb` and an Android SDK (`ANDROID_HOME`,
`ANDROID_SDK_ROOT`, or `local.properties`). `android-performance` additionally
rejects an emulator. When `WHALEREIN_ANDROID_LOCAL_STACK=1` is set, an
integration run also requires `WHALEREIN_ANDROID_ACCESS_URL` for the official
local Cloud or Standalone stack. Missing prerequisites produce explicit
`unavailable` evidence with exit status 3; they are never reported as a skip or
a pass. `--only` filters parsed instrumentation case IDs, and an unmatched
selector is a usage error. Reports record the selected suite and tasks, case IDs
and statuses, the tested revision, and the device ABI, API level, release,
effective page size and emulator flag when `adb` exposes them. The
`android-bridge-jvm` target accepts `--only` and `--json`; it does not support
`--list`, because Gradle has no body-free discovery mode for that suite.

## Debug state gallery

Debug builds have a second launcher entry, **WhaleRein State Gallery**. It lists
deterministic scenarios that render the production Compose screens with
in-memory fakes, so a scenario opens without sign-in, pairing, a Host, or the
native Core graph. The catalog lives in `app/src/debug` and is the same list the
`StateGalleryTest` instrumentation cases open.

| Scenario ID | What it shows |
|---|---|
| `sessions.empty` | Empty session list, refresh and create-session entry |
| `sessions.populated` | Selecting a session plus narrow back and wide list-detail |
| `conversation.streaming` | Incremental output, final replacement and scroll position |
| `conversation.approval` | Pending indicator and approval sheet with decision feedback |
| `conversation.question` | Question options, open answer, submission and feedback |

Each row starts a fresh `ScenarioActivity`, so leaving the scenario disposes its
back stack, view models and observation subscriptions; opening it again builds
new fixtures. Debug builds defer the production graph to the first production
caller (`MainActivity`), while `preview` and `release` builds open it in
`WhaleReinApplication.onCreate()` as before.

Open the Gallery from Gradle without any IDE run configuration:

```bash
cd apps/android
./gradlew :app:stateGallery
```

The task installs the `noGms` Debug APK and starts the Gallery Activity through
the SDK's `adb`; `ANDROID_SERIAL` selects a device when more than one is
connected. In Android Studio the same task is available under
`app > Tasks > install > stateGallery`. To debug, start the task and then attach
the debugger to `com.whalerein.android.debug`.

Targeted instrumentation (a device is required):

```bash
./repo test android-ui --only StateGallery
```

Release artifacts must not contain the gallery Activity, its launcher entry,
the scenario catalog or the fake dependencies. Verify the merged manifests and
compiled classes for both product flavors before publishing a build.

The legacy in-memory conversation screen models (`ConversationViewModel`,
`ConversationReducer`, the stop/history/wait ports and the observation/composer/
queue port contracts that only they use) and the scripted port fakes live in the
`state` module's `testFixtures` source set. `:app` consumes them through the
debug-only `testFixtures("com.whalerein.android:state")` dependency, so the
gallery and instrumentation tests keep their deterministic behavior while
release variants neither compile nor package them. Shared projection types
(`ConversationUiState`, `ConversationRenderModel`, `ConversationState`,
`HistoryPagerStatus`, `WatchEndReason`, `DeliveryMode`, `FollowMode`,
`SendReceipt`, `ModelInfo`, `PendingQueueItem` and the sanitized diagnostics
helpers used by live screen models) stay in `src/main`.

## CI

Ordinary push CI runs only JDK-only `android-state` static checks and tests. It
installs no Android SDK/NDK, packages nothing, starts no emulator and runs no
device or performance suite. The `run-full-ci` label event, manual dispatch and
the full workflow request the Android device suites and the Core bridge JVM
suite; a push that merely keeps the label attached stays on the quick path. The
full workflow treats mobile binding dependencies and `proto/` changes as
native Android inputs, so a labeled run tests the bridge suites those inputs
feed. Performance runs are manual and need a physical-device runner.

The full Android job runs
`apps/android/scripts/verify-build-channels.sh --console=plain` so a release
artifact can never ship the developer-tools switch. The quick JDK-only path does
not need it because it never configures the Android variants.

## Local device acceptance against the development Cloud

`scripts/setup-rootable-avd.sh` prepares a non-Play `google_apis` emulator for
the local `*.whalerein.test` Cloud: it adds guest host entries pointing at the
host loopback (`10.0.2.2`) and installs the mkcert development CA in the system
trust store. Start the AVD with `-writable-system`, then run the script with the
serial selected:

```bash
emulator -avd wr_api33_root -writable-system -no-snapshot &
WHALEREIN_AVD_SERIAL=emulator-5554 apps/android/scripts/setup-rootable-avd.sh
```

API 33 is the default because its system CA store is writable. Android 14+
keeps CAs in the Conscrypt APEX; the script attempts the bind-mount overlay, but
app and zygote mount namespaces may not observe it. API 37 system images also
failed to boot on the recorded host. Chrome still labels `*.test` as "identity
not verified" even with a trusted CA because `.test` is a special-use TLD, so a
fully verified browser journey needs a real domain or staging environment.
