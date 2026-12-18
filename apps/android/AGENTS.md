# Android (`apps/android`)

Gradle 9.6.1 and JDK 21. Read [README.md](README.md) for environment setup.

- **Thin Android shell:** All client business logic lives in `crates/core`. Consume `AppControllerBridge` (`StateFlow` snapshot + `SharedFlow` deltas) and dispatch `AppAction`; keep Kotlin to Compose UI and Android OS integration.
- **Build channels, not `DEBUG`, gate capabilities.** `debug` is the `dev` channel, `preview` the Release-optimized `preview` channel, and `release` the `prod` channel. Developer tools and developer-only behaviour read `BuildConfig.ENABLE_DEV_TOOLS` (fail-closed: false in `defaultConfig` and `release`). The State Gallery and fixtures stay debug-only in `src/debug`.
- **Pure JVM state module:** `android-state` (`apps/android/state`) is the only registered unit project (`./repo test android-state --only TEXT`); keep it free of Android plugins and `android.*` imports.
- **JNA host tests:** JVM `:core-bridge` tests load `libwhalerein_core` via plain JNA JAR (the Android AAR omits desktop `libjnidispatch`).
- **Device suites:** `android-ui`, `android-integration`, `android-bridge-jvm`, and `android-performance` are explicit targets; run only when required (missing SDK/device exits `3` = blocked, not pass).

Pointer: [AppState architecture](../../docs/architecture/app-state.md).
