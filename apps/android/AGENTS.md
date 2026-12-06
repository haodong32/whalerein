# Android (`apps/android`)

Read the [README](README.md) first. Gradle 9.6.1 and JDK 21.

- Only `android-state` (JDK-only, no Android SDK) is a registered unit project: `./repo test android-state --only TEXT`.
- `state` must never apply an Android plugin or import `android.*`.
- Device suites (`android-ui`, `android-integration`, `android-bridge-jvm`, `android-performance`) are explicit targets. Missing SDK or device exits with prerequisite status `3`; that is a blocked run, not a pass.
- Do not start device suites unless the task requires them.
