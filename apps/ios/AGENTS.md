# iOS client rules

`apps/ios` is the SwiftUI client. It talks to Core through the
`WhaleReinMobile` UniFFI binding and must not reimplement Core policy.

Architecture and rationale: [docs/architecture/ios.md](../../docs/architecture/ios.md).

## Layers

```
App/          WhaleReinApp, AppEnvironment, AppRuntime, AppRouter
Bridge/       AppStateBridge: AppController snapshots/deltas -> @Observable, AppAction intents.
              Also hosts the shell layer: AppShellModel/AppSceneLifecycle (Bridge/Shell/),
              the app-state service adapters (LiveSessionService*), the snapshot projections
              (SessionListModel, PendingQueueModel, ConversationProjection) and the
              platform screen state (Settings/Pairing/Cloud/Account/Diagnostics,
              AttachmentTransferModel, HostConnectivityModel, OperationRecoveryModel).
              Conversation projections live in Bridge/Conversation/, and the
              remaining view value types in Bridge/ViewValues/ are being replaced
              by FFI types with view extensions.
Features/     one vertical slice per screen: State, Model, View, transitions table
Domain/       protocols, FeatureSet, shared values, DTOs, errors
Platform/     Core/UniFFI adapters, secret stores, storage locations, logging
DesignSystem/ stateless view primitives
Debug/        Scenario catalog, State gallery (compiled only in Debug)
Fixtures/     deterministic services driven by a Scenario
```

- App shell may import Features, Domain and Platform.
- A feature may import Domain, DesignSystem and its own files only.
- A feature must not import another feature's Model, View or State.
- A view must not reference a service protocol, call a service or use `as?`.
- `as? any Service` is allowed only while `FeatureSet` is built.

## Six invariants

1. **One state value per screen.** `Features/<X>/<X>State.swift` is `Equatable`,
   business-flavored and has no UI or service types. One enum per dimension; no
   parallel booleans and no per-operation error fields.
2. **State changes only through `reduce`.** `reduce(state, action) -> state` is
   pure: no IO, no clock, no randomness. Models translate intents and service
   results into actions.
3. **Core is authoritative.** Swift records facts, pending intents and
   uncertainty, and labels provenance. Queue order, approvals, authorization and
   recovery policy stay in Core.
4. **Dependencies are explicit.** `AppEnvironment` is the only assembly point;
   models receive what they need. No `@Environment(AppModel.self)`.
5. **One scenario source.** Debug, previews and UI tests read `ScenarioCatalog`
   and pass `-ui-scenario <id>`. Do not add a second list of states.
6. **Debug stays out of Release.** Gallery, catalog and scenario parsing live
   under `Debug/`, `#if DEBUG` or both.

## File budgets

- `*View.swift` ≤ 300 lines.
- `*Model.swift` ≤ 500 lines.
- A State file holds one primary type.
- A feature directory holds no other feature's types.

New files are never allowlisted. The gate fails on allowlisted files that no
longer exist, so the list only shrinks.

## Naming

- Feature state: `<Feature>State`; reducer: `<Feature>Reduce`.
- Model: `<Feature>Model`, `@Observable @MainActor`, owns one state value.
- Scenario ids: `category.kebab-case` and stable; changing one is a breaking
  test change.
- Log events: stable snake_case names, never free-form text.

## Thin-shell target (staged cutover)

Cross-platform business policy lives in `crates/core/src/app_state`, not in Swift. The
target layout keeps only platform injection, system interaction, views/localization
and a thin `AppController` bridge. The legacy `Features/` state machines,
`Presentation/*Model.swift` policy and hand-written DTO mappers are being
deleted; do not add new business rules to them.

`architecture_gate.py --thin-shell` enforces the post-cutover contract
(`thin-shell-layers`, `thin-shell-policy`). The default gate keeps the current
tree green; CI enables the flag when the cutover lands. Run the strict report to
see what remains:

```bash
python3 apps/ios/scripts/architecture_gate.py --thin-shell --report
```

Deterministic scenario data comes from Rust (`AppController::for_scenario`), not
from a second Swift catalog. `Bridge/AppStateBridge.swift` is the typed seam;
new screens should consume its snapshots and dispatch `AppAction` instead of
calling the Rust Core directly.

## Commands

```bash
./repo test ios-unit --only ConversationBridgeModelTests
./repo test ios-ui --only <ScenarioTest>
python3 apps/ios/scripts/architecture_gate.py
python3 apps/ios/scripts/architecture_gate.py --report
```

Focused tests first. Full plans only for acceptance.
