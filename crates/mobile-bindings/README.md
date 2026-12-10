# WhaleRein mobile bindings

UniFFI 0.29 export shell between WhaleRein Core and the native apps. The crate
is `whalerein-mobile` (library `whalerein_mobile`); Swift imports the module
`WhaleReinMobile` and Kotlin imports
`com.whalerein.android.corebridge.WhaleReinMobile` plus the shared
`uniffi.WhaleReinAppState` package.

This crate owns **no behavior**. The app-state controller, the configuration
document, secret storage, diagnostics and every policy decision live in
`crates/core`:

| Core module | Owns |
| --- | --- |
| `core/src/app_state` | state machine, stores, policies, snapshots, deltas |
| `core/src/app_config` | the versioned client-configuration document, instance materialization and CA staging |
| `core/src/ffi` (`ffi` feature) | `MobileAppController`, foreign `SecretStore`/`CoreDiagnosticSink`, the diagnostic dispatcher, `app_config_*` exports and `FfiError` |

`crates/mobile-bindings` keeps the second UniFFI component, the build
provenance, the pinned Android redirect URI and three stateless policy wrappers,
then re-exports the Core surface for Rust tests and tools.

## Layout

```
crates/mobile-bindings/
  build.rs                    revision/Core-version provenance
  uniffi.toml                 Swift and Kotlin package/module names
  src/lib.rs                  uniffi::setup_scaffolding!("WhaleReinMobile"),
                              core_revision(), android_redirect_uri(), re-exports
  src/policy.rs               delivery/effort wrappers over app_state
  src/bin/uniffi-bindgen.rs   bindings generator entry point
  src/bin/revision.rs         prints the embedded revision
  scripts/build-xcframework.sh   XCFramework + Swift binding build
  tests/mobile_core.rs        fixture-backed controller behavior tests
  tests/diagnostics.rs        diagnostic dispatcher behavior tests
```

Production source is roughly 160 lines; the rest of the crate is tests and the
build script.

## Two UniFFI components, one archive

The Rust archive contains two scaffolding components:

- `WhaleReinMobile` — this crate: `coreRevision()`, `androidRedirectUri()`,
  `deliveryModes()`, `resolvedEffort()` and `resolvedEffortName()`.
- `WhaleReinAppState` — `crates/core` with `--features ffi`: the app-state
  records plus `MobileAppController`, `FfiError`, the secret store, the
  diagnostic context and the configuration functions.

`build-xcframework.sh` installs `WhaleReinMobile.swift` and
`WhaleReinAppState.swift` into `apps/ios/Vendor/`; the Xcode project compiles
both into the `WhaleReinMobile` Swift framework, so app code imports one module.
Kotlin generates one file per component and therefore imports two packages.

## Build

```bash
# Rust checks
cargo fmt --all -- --check
cargo clippy -p whalerein-mobile --all-targets -- -D warnings
cargo test -p whalerein-mobile

# Generated iOS artifacts (requires Xcode; DEVELOPER_DIR is set automatically
# to /Applications/Xcode.app/Contents/Developer when present)
bash crates/mobile-bindings/scripts/build-xcframework.sh

# Optional Intel Simulator slice
SIM_TARGETS="aarch64-apple-ios-sim x86_64-apple-ios" \
  bash crates/mobile-bindings/scripts/build-xcframework.sh
```

The script builds device (`aarch64-apple-ios`) and Simulator
(`aarch64-apple-ios-sim` by default) static libraries with
`--no-default-features`, generates Swift bindings from a host library built in
the same run, assembles one static framework per platform and component, and
runs `xcodebuild -create-xcframework`. Output paths:

- `apps/ios/Vendor/WhaleReinMobile.xcframework`
- `apps/ios/Vendor/WhaleReinAppState.xcframework`
- `apps/ios/Vendor/WhaleReinMobile/WhaleReinMobile.swift`
- `apps/ios/Vendor/WhaleReinMobile/WhaleReinMobile.revision`
- `apps/ios/Vendor/WhaleReinAppState/WhaleReinAppState.swift`
- `apps/ios/Vendor/revision.txt`

`apps/ios/Vendor/` is generated and gitignored. Core's `keyring` feature stays
off; `test-support` is enabled only by dev-dependencies in Rust tests.

## Provenance

`coreRevision()` returns a build-time value from `build.rs`:

```
git:<12-char HEAD>[-dirty] core:<Core package version>
```

`git:unknown core:<version>` is the fallback when git metadata is unavailable,
and `source:<marker> core:<version>` when `WHALEREIN_MOBILE_SOURCE` is set. The
same string is written to `WhaleReinMobile.revision` and `revision.txt`.

## Android build

`:core-bridge` owns the Gradle tasks. The Rust target and the Kotlin bindgen
share one source marker and one lockfile:

```bash
cd apps/android
JAVA_HOME=/opt/homebrew/opt/openjdk@21 ./gradlew :core-bridge:assembleDebug
JAVA_HOME=/opt/homebrew/opt/openjdk@21 ./gradlew :core-bridge:connectedDebugAndroidTest
```

Tasks: `cargoBuildHost`, `generateUniffiKotlin`, `cargoBuildAndroidDebug|Release`,
`packageNativeDebug|Release`. Inputs are the Cargo manifests/lockfile, Rust and
protobuf sources, the toolchain/target, the UniFFI config and the source marker;
products stay under `build/`. The packaged library is
`libwhalerein_mobile.so` for `arm64-v8a`, linked with 16 KB ELF page alignment.
Gradle passes `WHALEREIN_MOBILE_SOURCE`, so `CoreProvenance`/`BuildConfig` and
`coreRevision()` report the same value.

Host connectivity is a Core concern, not a session concern:

- `AppAction.startHostMonitor` probes every Host (real broker handshake and
  subscription) and updates `ShellSnapshot.hosts` connection rows.
- `AppAction.stopHostMonitor` closes the connections the monitor opened.
- The connection row is the authoritative snapshot (`connection_state == nil`
  means never opened). The app shows one status per Host; a session only adds
  its own `watchEnded` exception.
- Conversation observation and pairing are owned by the shared controller; this
  binding opens no conversation watch and keeps no pairing state.

Android specifics:

- `AndroidSecretStore` implements Core's `SecretStore` with one AES-256-GCM
  Keystore key per profile and one atomically replaced encrypted document under
  `secrets/` (backup-excluded). Absent, temporary failure, invalidated key and
  corrupt ciphertext are distinct outcomes.
- `AndroidTrustRoots` reads the platform CA store as one PEM bundle and passes
  it to `MobileAppController.open` for the system-trust path shared by HTTPS and
  MQTT; nothing is written to disk and no process-global path is changed.
  Custom-CA instances ignore it and trust their own bundle. `TlsPolicy` rejects
  cleartext Standalone targets.
- `DiagnosticContext` reserves the Core trace before opening and forwards
  redacted events through a bounded background dispatcher.
  `StateDiagnosticSinkAdapter` maps them onto the `:state` sink.
- `AndroidCore.open(context, appConfigPath, instance, journalSink, appVersion)`
  owns one active controller and exposes `accessPorts`, `conversationPorts`,
  `supportPorts`, `attachmentPorts`, `provenance` and `close()`.

Android local redirect: `https://app.whalerein.test/client/android/callback`
(Cloud routes `/api/v1/client/android/attempts|exchange`).

## Swift API surface

Module `WhaleReinMobile`; C modules `WhaleReinMobileFFI` and
`WhaleReinAppStateFFI`. Every fallible call throws `FfiError`, whose payload is
`AppError` (`code: ErrorCode`, `retryable: Bool`). `SecretStore` implementations
throw `SecretStoreError`.

```swift
func coreRevision() -> String
func androidRedirectUri(environment: String) -> String
func deliveryModes(supportsQueue: Bool, supportsStartIfIdle: Bool,
                   supportsSteer: Bool, running: Bool) -> [String]
func resolvedEffort(defaultEffort: String, choiceEffort: String?) -> String?
func resolvedEffortName(...) -> String?

// Configuration document at Application Support/WhaleRein/client/app.toml.
func appConfigBootstrap(path: String) throws -> AppConfigView
func appConfigRead(path: String) throws -> AppConfigView
func appConfigValidateInstance(path: String, input: InstanceInput) throws -> AppConfigView
func appConfigSaveInstance(path: String, input: InstanceInput) throws -> AppConfigView
func appConfigSetActive(path: String, id: String) throws -> AppConfigView
func appConfigRemoveInstance(path: String, id: String) throws -> AppConfigView
func appConfigRemoveCloudCa(path: String, id: String) throws -> AppConfigView
func appConfigRemoveCa(path: String, id: String) throws -> AppConfigView
func appConfigSetReasoningVisible(path: String, visible: Bool) throws -> AppConfigView

final class MobileAppController {
    static func open(configPath: String, secretStore: SecretStore,
                     diagnosticContext: DiagnosticContext?,
                     platformTrust: Data?) throws -> MobileAppController
    static func openWithMemorySecretStore(configPath: String) throws -> MobileAppController
    static func scenario(scenarioId: String) throws -> MobileAppController
    static func fixture(json: String) throws -> MobileAppController
    func dispatch(action: AppAction) throws
    func snapshot(scope: StoreScope) -> StoreSnapshot
    func readDraft(hostId: String, sessionId: String) throws -> String?
    func subscribe(observer: AppStateObserver) -> UInt64
    func unsubscribe(subscription: UInt64) -> Bool
    func scenarioId() -> String?
    func shutdown()
}

protocol AppStateObserver: AnyObject, Sendable {
    func onSnapshot(snapshot: StoreSnapshot)
    func onDelta(delta: LiveDelta)
}

protocol SecretStore: AnyObject, Sendable {
    func load(key: String) throws -> Data?
    func save(key: String, value: Data) throws
    func delete(key: String) throws
}

final class MemorySecretStore {          // Rust object; process-local, test only
    convenience init()
    func count() -> UInt64
    func load(key: String) throws -> Data?
    func save(key: String, value: Data) throws
    func delete(key: String) throws
}
```

`AppAction`, `StoreSnapshot`, `LiveDelta`, `StoreScope`, `AppError` and
`ErrorCode` are the Rust values; `docs/architecture/app-state.md` owns the store
semantics.

### Errors

Rust throws `FfiError.App(AppError)`; there is no second error enum and no
message table. Shells map `ErrorCode` to their own presentation type. Core
messages, paths and tokens never cross the boundary because `AppError` only
carries a code and a retryability bit.

`SecretStoreError` stays separate because a foreign secret store throws it
itself (`Unavailable`/`Failed`).

## Contract notes

- UniFFI 0.29 requires trait arguments to be `Arc<dyn SecretStore>`; Swift still
  sees the `SecretStore` protocol, so the `Box` in the plan is an FFI detail.
- Pairing prompt and outcome cross the boundary as plain `ShellSnapshot`
  records; no event queue or lossy polling channel remains.
- Kotlin's `MemorySecretStore` does not implement the generated `SecretStore`
  interface, so `openWithMemorySecretStore` is the convenience constructor for
  Simulator and platform tests.
- The typed contract is a hard cut. A client compiled against the previous
  `MobileCore`/`MobileError` surface must be rebuilt.

## Security

No logs are emitted. No `unwrap` is used on FFI inputs; ids, text, invitation
and fingerprint lengths are validated in Core before use.