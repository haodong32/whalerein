# Android (`apps/android`)

Read the [README](README.md) first. Gradle 9.6.1 and JDK 21.

- Only `android-state` (JDK-only, no Android SDK) is a registered unit project: `./repo test android-state --only TEXT`.
- `state` must never apply an Android plugin or import `android.*`.
- All client business logic lives in `crates/core`; `apps/android` is a thin Compose/Android adapter shell. `:core-bridge` exposes the shared state machine as `appstate/AppControllerBridge.kt` (`StateFlow` snapshot + `SharedFlow` deltas). Screens must consume it and dispatch `AppAction` instead of adding business logic in Kotlin or calling `MobileAppController` directly.
- The JVM `:core-bridge` tests load the host library through JNA, so they need the plain JNA JAR (the Android dependency is an AAR without a desktop `libjnidispatch`).
- Device suites (`android-ui`, `android-integration`, `android-bridge-jvm`, `android-performance`) are explicit targets. Missing SDK or device exits with prerequisite status `3`; that is a blocked run, not a pass.
- Do not start device suites unless the task requires them.
