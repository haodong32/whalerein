# iOS (`apps/ios`)

`apps/ios` is a thin SwiftUI + Apple OS adapter shell over `crates/core` via the unified `WhaleReinMobile` UniFFI binding.

## Hard invariants

- **Business logic stays in Core.** Render `StoreSnapshot`, apply `LiveDelta`, and dispatch `AppAction` through `Bridge/AppStateBridge.swift`. Keep Swift limited to UI rendering, navigation (`AppRouter`), Keychain, `ASWebAuthenticationSession`, share sheets, and logging.
- **No service leaks in Views.** Views read `@Observable` state from `AppStateBridge` or `Presentation/*Model.swift`; never call services directly or use `as?` in Views.
- **Explicit assembly.** `AppEnvironment` and `AppRuntime` own dependency wiring.
- **One scenario source.** Debug, previews, and UI tests consume Rust built-in scenarios (`-ui-scenario <id>`) through `Debug/Scenario/ScenarioCatalog.swift`.
- **Build channels, not `DEBUG`, gate capabilities.** `Debug` is the `dev` channel, `Preview` the Release-optimized `preview` channel, and `Release` the `prod` channel. Developer tools and developer-only behaviour are compiled with `#if ENABLE_DEV_TOOLS` (Debug and Preview only). Fixture/scenario/test-only code stays under `Debug/`, `Fixtures/`, or `#if DEBUG`; `Release` must contain neither surface.
- **File budgets:** `*View.swift` ≤ 300 lines, `*Model.swift` ≤ 500 lines,
  `*Coordinator.swift` ≤ 800 lines, and the `AppRuntime` group
  (`AppRuntime.swift` + `AppRuntime+*.swift`) ≤ 1,200 lines. The gate counts a
  type's `+*.swift` extension files as one group with its base file, so
  splitting a view, model or the runtime cannot buy extra budget. The
  coordinator and runtime budgets are not allowlistable: split them into
  coordinator/helper types that take the runtime as an explicit dependency.
- **Golden snapshots for UI changes.** Cover new or changed screens, sheets, alerts, and states in `WhaleReinSnapshotTests`; present modals over their parent screen via `assertSnapshotSheet` / `assertSnapshotAlert` and keep full-device chrome on screens and sheets. See [docs/testing.md](../../docs/testing.md).
- **Reuse the local simulator pool.** Never run `xcrun simctl create` or ad-hoc `xcrun simctl boot` to work around simulator contention. Always run iOS tests through `./repo test ios-*`, which automatically leases an idle pooled simulator (`iPhone 17 Golden` for `ios-snapshot`, `Pool` devices for other plans), sweeps orphaned booted pool devices, and shuts the device down before releasing its lease.

## Commands

```bash
./repo generate ios                                        # after editing project.yml
apps/ios/scripts/verify-build-channels.sh                  # ENABLE_DEV_TOOLS / optimization / bundle id per channel
python3 apps/ios/scripts/architecture_gate.py --thin-shell # enforced in CI
./repo test ios-unit --fast                                # fast local incremental unit run
./repo test ios-unit --only AppStateBridgeTests            # full hermetic unit run
./repo test ios-snapshot --only <Suite>                    # golden visual snapshots (RECORD_SNAPSHOTS=1 to record)
```

## Context pointers

- **Layering, viewport, and bridge design:** [docs/architecture/ios.md](../../docs/architecture/ios.md).
- **Build, simulator targets, and CI:** [docs/ios.md](../../docs/ios.md).
- **Runtime behavior and launch flows:** [docs/ios-behavior.md](../../docs/ios-behavior.md).
