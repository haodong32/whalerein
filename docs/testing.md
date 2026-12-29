# Testing

## Validation scope

| Scope | Covers | Environment |
|---|---|---|
| Unit | Module behavior, validation, state transitions and errors. | Native toolchains and isolated fixtures. |
| Integration | Protocol compatibility, SQLite storage, WebSocket transport, CLI-to-Rust-Host journeys and pinned DSH/browser tests. | Independent Linux Docker container. |
| Snapshot (iOS & Hub goldens) | Pixel/layout regressions of iOS SwiftUI and Hub Svelte screens, sheets/modals, and components at fixed traits/viewports. | iOS: macOS + Xcode simulator (`Snapshot` plan); Hub: Node + Playwright (`hub-snapshot`). |
| Release | Target DSH versions/configurations, platform SecretStore, production TLS and deployment. | Actual target environments. |

Pinned Linux integration covers the repository's test profiles. Release
validation covers the target versions, platform credentials and deployment. See the
[integration guide](../tests/integration/README.md) for container, fixture and
provenance details.

## Test layer placement

Default to unit tests. Add an integration test only when a behavior cannot be
proven without a real cross-process boundary, PostgreSQL, the WebSocket data plane, or the real
DSH/browser runtime, and place it in the lightest leaf that can falsify the
risk:

| Layer | Place here | Guardrail |
|---|---|---|
| Unit (default) | Validation, exit/error codes, HTTP contracts (`httptest`), quotas/expiry (fake clock), local SQLite cache recovery, state transitions, redaction, codec budgets. | Valid primary evidence for acceptance criteria; do not duplicate in integration. |
| `protocol-vectors` | Cross-language Protobuf/SIGMA-I wire vectors and schema compatibility. | Offline; no services. |
| `transport` | The real WebSocket data plane, TLS, handshake and in-process channel enforcement. | Single infrastructure boundary. |
| `chain` | Multi-process CLI ↔ Access ↔ WebSocket ↔ Rust Host flows, multi-node operations, restart/disconnect/race recovery. | Use for product journeys whose primary behavior is the CLI, transport or Host. |
| `native-dsh` | Real DSH adapter contracts, real DSH streaming/approval/recovery, Playwright browser UI, bundle provenance. | Highest cost; do not duplicate generic protocol, pairing, revocation or state-machine matrices here. |
| Client golden snapshots (`ios-snapshot`, `hub-snapshot`) | Visual regressions of `apps/ios/WhaleRein` (7 buckets) and `host/desktop/ui` (4 buckets) across screens, sheets/modals, components, dark mode, and compact/wide sizes. | Required for new or modified client UI; isolated from unit coverage gates; record only reviewed baseline changes and verify determinism. |

- Test cross-cutting middleware (auth/revocation, deduplication, redaction) once
  in middleware/router unit tests plus 1–2 end-to-end smokes; do not copy
  full-stack cases per subcommand.
- Request `rust_paired_device` only when a case uses its CLI connection, and avoid long
  `time.sleep` waits where a fake clock or short test TTL works.

## Choose checks for a change

Use the smallest scope that exercises the changed behavior, then finish with
complete affected-project validation from the repository root:

| Stage | Selection | Completion |
|---|---|---|
| Iteration | `./repo check ID` and `./repo test ID --only TEXT` | Changed behavior and regression cases pass; coverage deferred. |
| Final code validation | `./repo test ID --coverage` for affected projects, plus checks/builds | Run once after the final relevant edit; each affected scope meets coverage. |
| Documentation only | Review links, command accuracy and `git diff --check` | No product tests unless executable behavior also changed. |

`--coverage` is not available for the iOS lanes: `ios-unit` rejects it, and
the iOS Unit/Snapshot plans have no coverage gate (`check ios` is not a repo
target). Validate iOS with `ios-unit`, the relevant snapshot/UI lane,
`ios-integration` and the architecture-gate/build-channel scripts instead.

Run `./repo plan` to list the projects and commands affected by the current change set; it is a starting point, not a replacement for the rules below.

Choose integration targets by changed behavior, not directory count:

- Protobuf schema, serialization or cross-language bindings: `./repo check proto` and `./repo test protocol`.
- Storage transactions, persistence or migrations: the owning unit target
  (`./repo test access` for the node-local SQLite store and its migrations,
  `./repo test core` for Core state/cache persistence).
- WebSocket/TLS connections, transport framing or reconnects: `./repo test transport` (add `chain` if end-to-end recovery is affected).
- CLI/Access/Host request flow, approval, deduplication or recovery: `./repo test chain --only TEXT` during iteration, then `./repo test chain`.
- Client UI layout, color, copy, or navigation changes: `./repo test ios-snapshot --only <Suite>` (`apps/ios`) or `./repo test hub-snapshot --only <TEXT>` (`host/desktop/ui`), update `tools/repo/src/repo/reports/snapshot_flows.py` when screen transitions change, and visually inspect via `./repo report snapshots --serve`. Record only intentional baseline changes.
- Real DSH adapter, session or browser interactions: `./repo test native-dsh`.
- Complete Linux integration (`./repo test integration`): reserve for release validation or cross-group risks that narrower targets cannot prove.

Operational rules:

- State the new relevant edit, failure or uncovered risk before repeating or
  expanding tests. Doc/PR wording edits alone do not justify re-running product
  tests.
- Prefer known case names or source searches over `--list` (which can compile
  Rust or build an integration image).
- Bare `./repo test` runs all registered unit projects (including JDK-only
  `android-state`) and never selects device suites. Unit lanes run sequentially
  by default; set `WHALEREIN_PARALLEL_UNIT_LANES=1` to restore the per-language
  thread pool (faster, but threaded spawns intermittently fail to exec a tool
  that exists). Shard large integration groups locally with `--parallel 4`; keep
  small groups (`protocol`, `transport`) serial.
- OS-keychain cases run only with `WHALEREIN_KEYCHAIN_TESTS=1` in an unlocked
  login session; without it they report why they did not run.
- See [test selection](../tools/repo/README.md#test-selection) and the
  [link performance benchmark](../tools/repo/README.md#link-performance-benchmark)
  for full CLI options.

## Coverage and evidence

- Require **≥90%** per Rust crate, Go package, Node package, Python `repo`
  project and Kotlin/JVM `android-state` package (Rust/Node/Python/Kotlin line
  coverage; Go statement coverage). Generated protocol bindings are excluded.
- Integration passes never replace unit coverage; missing tools or invalid
  measurements fail the gate.
- Record dated local validation, case counts, timings and platform limitations
  under `.local-docs/acceptance/`, not in maintained guides.

## Platform-specific tests

Gate OS-specific tests (`#[cfg(...)]` / `#[ignore]`, Go build tags / `t.Skip`,
`pytest.mark.skipif`, `test.skip`) with an explicit platform reason. Never
emulate another OS or treat a skip as evidence; the Linux container integration
suite is Linux-only. When an entire project's test suite cannot execute on a
platform, declare `test_platforms` in `tools/repo/projects.toml`: checks and
builds still run there, while only the listed platforms run tests and coverage.

- **Native OS matrix**: `full-ci.yml` runs affected Rust checks/coverage on
  `ubuntu-26.04`, `macos-26` (including temporary-keychain SecretStore tests)
  and `windows-2025` (file-lock/sharing, reparse points, Windows pipes/process
  trees).
- **macOS keychain tests**: the Hub keychain tests run only when
  `WHALEREIN_KEYCHAIN_TESTS=1` is set. They skip (with a message) otherwise, so a
  locked or headless login keychain cannot stall or silently pass them; CI and
  any local run that should exercise the real keychain must set the variable in
  an unlocked session.
- **Client golden snapshots (`ios-snapshot` & `hub-snapshot`)**:
  - **iOS**: `./repo test ios-snapshot [--record] [--only TEXT]` runs the isolated
    `Snapshot` plan (`WhaleReinSnapshot`) with `swift-snapshot-testing` (never mixed
    into `ios-unit` or 90% coverage). Full screens and sheets capture realistic
    safe areas, luminance-adaptive status bar/Home Indicator chrome, and parent
    screen context (`assertSnapshotSheet` / `assertSnapshotAlert`). Baselines live
    under `apps/ios/WhaleReinSnapshotTests/__Snapshots__/` (Git LFS). Alert and
    sheet goldens are device/render dependent: verify and record on the iPhone 17
    Golden simulator (`4B73584A-4700-43A6-A18B-FEEB5564FAA4`). `assertSnapshotAlert`
    does not capture the alert's Liquid-Glass card and `assertSnapshotSheet` does
    not model full sheet chrome; see [ios.md](ios.md#golden-snapshot-tests) for
    the refresh history and the remaining documented gaps. After the
    2026-12-28 golden refresh on the reference host's iOS 27.3 (build 24C64) /
    Xcode 27.3 (27C47) toolchain, the full verify reports **311 cases, 311
    passed** (the 310 previously verified cases plus the new diagnostics loaded
    frame): the 67 baselines that predated that runtime were re-recorded after
    visual review showed only text/material/gradient rendering drift, and both
    capture-bearing diagnostics frames are pinned by a Debug-only
    `DiagnosticsModel.captureOverride` seam instead of racing the capture or
    embedding Core's live `source:<fingerprint>` revision —
    `diagnosticsLoadingModel()` holds the initial load open and
    `diagnosticsLoadedModel()` injects a fixed synthetic capture.
    Recent additions include the expanded-island content, permission-prompt AX5
    and notification-settings largefont goldens. The AX5 prompt render is pinned
    by a fixture-level `dynamicTypeSize` override and an `-ax5` state suffix
    because the shared `largefont` variant pins AX3.
  - **Hub**: `./repo test hub-snapshot [--record] [--only TEXT]` runs Playwright +
    `pngjs` against Vite `hub-fixtures` with frozen clock/locale/animations across
    `hub-01-settings` … `hub-04-enroll-modal` (`desktop_light`, `desktop_dark`,
    `narrow_light`). Baselines live under `host/desktop/ui/test/__Snapshots__/`
    (Git LFS). The harness freezes the page clock and suppresses `setInterval`
    callbacks scheduled at ≥1 s (`host/desktop/ui/test/snapshots/harness.mjs`),
    so timer-driven states (polling refresh, delayed retry, ≥1 s debounce) are
    not exercised by Hub goldens; cover them in unit or browser tests.
  - **Unified gallery & flows**: every snapshot run refreshes the lightweight
    multi-platform gallery at `.local-docs/snapshots/index.html` (combining all
    platforms in `All / Hub / iOS` and `Catalog / Flows` views). Preview locally
    with `./repo report snapshots --serve` (loads original PNGs over `127.0.0.1`),
    or export a single self-contained file with `--embed-images`. Keep `Flows`
    nodes in `tools/repo/src/repo/reports/snapshot_flows.py` limited to real
    user-visible `screen` and `sheet` surfaces. See
    [tools/repo/README.md](../tools/repo/README.md#snapshot-tests).
  - **Proactive visual auditing (all UI clients, no UI edits required)**: every
    UI client maintains golden screenshot baselines (currently iOS under
    `apps/ios/WhaleReinSnapshotTests/__Snapshots__/` and Hub under
    `host/desktop/ui/test/__Snapshots__/`, and the same convention applies to
    future UI clients). Even when no UI code has changed, treat these committed
    baseline PNGs as a zero-build discovery surface for UX reviews and bug
    patrols: inspect each client's `__Snapshots__/` baselines together with
    `tools/repo/src/repo/reports/snapshot_flows.py` (or browse the unified
    multi-platform gallery via `./repo report snapshots --serve`) to spot
    pre-existing layout clipping, dark-mode contrast issues, large-text/layout
    overflow, copy bugs, or status-badge mismatches.
- **Android**: `android-state` (JDK-only) runs on ordinary PRs; `android-bridge-jvm`,
  `android-ui`, `android-integration` and `android-performance` are opt-in. Missing
  SDK/device exits with prerequisite status `3`. See
  [apps/android/README.md](../apps/android/README.md).
- **Contract checks** (offline, when `proto` is affected): `./repo check proto`,
  `python3 proto/v1/bindings/swift/check_swift_surface.py` (every wire
  `ErrorCode` has an explicit Core `from_wire` arm and maps to the recorded
  `L10nKey` case returned by `apps/ios/WhaleRein/Presentation/L10nKeys.swift`'s
  exhaustive `ErrorCode.errorKey(surface:)` switch; `ios-surface.json` v2
  records those cases and prints recorded follow-ups), and
  `python3 tests/integration/drivers/protobuf/proto_compat.py --check`.
- **Client environment contract**: [contracts/client-environment/](../contracts/client-environment/README.md)
  documents the built-in environment catalog. `catalog.json` is the single
  consumed source (embedded by Core and included in the iOS binding
  fingerprint); `cases.json` and the fixtures are a historical record of the
  retired version-1 environment document and no current test reads them.

## Deployment acceptance

`tests/acceptance` is an opt-in Go suite (`-tags acceptance`) driving the
Compose stack ([deploy/README.md](../deploy/README.md)) over the real WebSocket data plane and HTTP.
Run it serially; never open the node SQLite file while Access is running
(`withStoppedDatabase` stops Access first for host-side reads/seeds).

Required environment variables (missing restart/stop commands fail instead of
skipping): `WHALEREIN_ACCEPTANCE=1`, `WHALEREIN_ACCEPTANCE_RESTART_ACCESS`,
`WHALEREIN_ACCEPTANCE_STOP_ACCESS`,
`WHALEREIN_ACCEPTANCE_START_ACCESS`, `WHALEREIN_ACCEPTANCE_DATA_DIR`,
`WHALEREIN_ACCEPTANCE_UID`, `WHALEREIN_ACCEPTANCE_GID`. Optional overrides
(`_DATABASE`, `_ACCESS_CONTAINER`, `_ACCESS_IMAGE`, `_ACCESS_IMAGE`,
`_ACCESS_BINARY`, `_WS`, `_ACCESS`, tokens) default to the local Compose
stack.

```bash
export WHALEREIN_ACCEPTANCE_DATA_DIR="$PWD/.data/acceptance/data"
export WHALEREIN_ACCEPTANCE_UID="$(id -u)" WHALEREIN_ACCEPTANCE_GID="$(id -g)"
mkdir -p "$WHALEREIN_ACCEPTANCE_DATA_DIR/payloads"
docker compose -f deploy/compose/stack.yaml -f deploy/compose/acceptance.yaml up -d --build

WHALEREIN_ACCEPTANCE=1 \
WHALEREIN_ACCEPTANCE_RESTART_ACCESS='docker compose -f deploy/compose/stack.yaml -f deploy/compose/acceptance.yaml restart access' \
WHALEREIN_ACCEPTANCE_STOP_ACCESS='docker stop --time 20 whalerein-access' \
WHALEREIN_ACCEPTANCE_START_ACCESS='docker start whalerein-access' \
  go test -tags acceptance ./tests/acceptance -v
```

- `TestCLIDoctorDegradedEnvironment` needs no Compose stack (uses
  `WHALEREIN_ACCEPTANCE_CLI` or builds with Cargo).
- WebSocket data-plane probe: start Access and assert `GET /v1/ws` is refused
  with HTTP 401 before the upgrade, then connect with a signed permit and
  exchange one acknowledged frame.

## CI test tiers

| Tier | Trigger | Scope |
|---|---|---|
| Quick PR | Ordinary PR push (`.github/workflows/ci.yml`, plus the fast `ios.yml` architecture gate) | Affected-project static checks & fast unit tests on Linux (Rust format-only; JDK-only `android-state`). Target ≤3 min/job. |
| Full CI | `run-full-ci` label event, `main` push, nightly, dispatch (`full-ci.yml`) | Full checks, builds, ≥90% coverage, macOS/Windows native Rust, contract checks, deployment acceptance, Android device/bridge suites, iOS Unit + UI shards. |
| Full integration | `run-integration` label event, nightly, dispatch, release `workflow_call` (`integration.yml`) | Complete isolated Linux integration suite (`--parallel 2`) + attachment E2E; optional on PRs. |
| iOS stack integration | Nightly / manual `integration` dispatch | `./repo test ios-integration` on self-hosted macOS (`vars.WHALEREIN_IOS_STACK_RUNNER` with Docker + Xcode). |

- Label triggers (`run-full-ci`, `run-integration`) apply only to that exact
  revision; after pushing new commits, remove and re-add the label.
- Ordinary PR pushes stay on fast Linux checks: `.github/workflows/ios.yml`
  reports the required `iOS gate` from the change decision and iOS architecture
  check only, skipping the macOS `Unit` plan, simulator bindings, UI shards and
  Release surface scan. Heavy native verification runs on `run-full-ci`,
  `merge_group`, `main` pushes, nightly and manual dispatch. On those events a
  revision that touches `apps/ios/`, the iOS CI lane or `./repo` runs the full
  matrix, and its `Unit` plan also compiles the Release configuration for the
  Release surface scan and runs `verify-build-channels.sh`. A revision that only
  touches the XCFramework inputs (`crates/core`, `crates/cloud-account`,
  `crates/crypto`, `crates/endpoint`, `crates/stream-markdown-core`, `proto`,
  `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo`,
  `contracts/client-environment/catalog.json` and the binding scripts) takes the
  same full matrix on those events, so its `Unit` lane still builds the
  simulator bindings while the Release scan and UI shards keep the app-level
  checks authoritative for every shared input. The fingerprint hashes whole
  directories, so tests, fixtures and `proto/` documentation (including
  `proto/v1/WIRE.md`) are binding inputs too and still trigger a rebuild; see
  [iOS](ios.md#build).
- The iOS lanes pin the image that carries their Xcode and simulator runtime
  (`xcode-27` with Xcode 27.2 and iOS 27; `macos-15` with Xcode 16.4 and iOS 18).
  On full iOS runs, `iOS gate` can still sit in the queue: GitHub runs at most five
  concurrent macOS jobs per account, and one `Unit` job holds a slot for about
  forty minutes, so simultaneous full runs serialise. See [iOS CI](ios.md#ci).
- Scheduled integration skips execution only when an exact input-fingerprint
  success receipt exists for the frozen `main` commit; manual and release
  `workflow_call` runs always execute.
- `merge_group` is wired in workflows if a merge queue is enabled later; CI
  triggers never waive local validation rules.

## Author tests

- Write names and descriptions in English stating condition and expected
  outcome (e.g., `rejects an expired approval without calling DSH`); name each
  parameterized case.
- Never print secrets or private business payloads in assertions or logs.
- Cover applicable failure modes: duplicates, expiry, uncertain outcomes, event
  gaps, reconnect/revocation, stale approvals, tampering and resource limits.
- For execution tooling, verify selectors exclude unmatched bodies and
  cancellation stops further scheduling while retaining observed results.
- Follow [case description rules](../tests/integration/README.md#case-descriptions)
  for integration cases and native drivers.

## Known verification gaps

- `ios-ui` and `ios-ui-smoke` currently pass
  `-retry-tests-on-failure -test-iterations 2`. A failure that passes on retry
  is reported as passing, and run facts do not record the attempt count, so a
  flaky UI regression can look green; treat those lanes as retry-tolerant until
  attempt accounting or a quarantine list is added. `ios-unit --fast` also
  builds every test target in the scheme and has a 1800 s `xcodebuild` cap, so
  a cold Rust XCFramework plus Swift build can be killed under concurrent load.
- Managed-session authority renewal is covered by unit tests of the delivery
  state machine (`crates/core/src/api/core/authority_tests.rs`) and by review of
  the `ensure_channel_inner` ordering, but there is no end-to-end test that
  issues a second command after the 60s scoped-authority lifetime and asserts
  the fresh relay happens before the Host request. The Core test harness has no
  combined Cloud-account + Access-relay + Host-channel fixture yet.
- The container WebSocket suites run: `./repo test transport` passes 9/9 and
  `./repo test chain` passes 17/17 (CLI/Access/WebSocket/Host journeys,
  approvals, revocation, offline retry, ambiguous publish recovery, wait
  deadline, multi-node and attachments). The investigation fixed the real
  cutover gaps these suites exposed: Core's best-effort flag, the Host device
  lanes and event routing, Access query reply-channel/connection stamping,
  ACK-aware request publish, per-connection presence binding, Host handshake
  idempotency, Host dispatch detaching from a lost connection, relay durable
  result binding and second-rounding tolerance, degraded `host list`, and the
  wait timeout observation across a reconnect. The ambiguous-publish case is
  deterministic: the fault proxy suppresses all Host-to-Access confirmation
  frames after the fault, while Access defers pre-dispatch channel rejections
  and the Host returns a retryable/journal-aware outcome for missing-channel
  command retries (a published row stays `received`, an unpublished row
  exhausts as `unknown`; a later authenticated result settles either).
  Deterministic Access/Host boundary regressions cover that interleaving. If a
  standalone run still fails, reproduce it outside the full suite before
  attributing it to a product regression.
- The `protocol` group fails locally with `linux-platform-build-failed`. Root
  cause reproduced outside the runner: the `node-dependencies` stage segfaults
  in `pnpm install` (exit 139) when the buildkit cache mount
  `id=whalerein-integration-pnpm` is reused after an interrupted build; building
  that one stage with `--no-cache-filter node-dependencies` repairs it and the
  vectors image then builds. A fresh CI cache is unaffected, so protocol vectors
  stay CI-covered; locally, clear that cache stage before re-running. `storage`
  is not a standalone test target in this repository.
- The attachment object E2E now runs locally with the local files backend:
  `./tests/e2e/attachment-cos/run.sh --backend files` passes all ten scenarios
  (baseline, image, restart, host_metrics, devices, limits, enospc, retention;
  presign and multipart skip because they need S3/COS). The `limits` fixture
  renders a transport envelope and reserved budget that cover the framed 32 MiB
  ciphertext, so the boundary is exercised end to end instead of failing the
  Access envelope check. Its investigation fixed
  the config-example rewriting, the WebSocket probe subprotocol and a real
  device-presence gap: Access now lets a granted Host follow
  `presence/device/{id}` and the Host releases that device's channels on the
  offline transition, so the directory count decrements promptly.
- Acceptance, S3/COS and benchmark suites are not run on developer machines
  without their credentials or services; they are compile/hygiene checked
  locally and run in the container CI tier.
- The iOS simulator build was verified locally in a dated run on 2026-12-20 at
  commit `f7889515` with Xcode 27.2 and an iPhone 17 Pro simulator:
  `./repo test ios-unit --simulator "$UDID"` reported 529 cases (523 passed, 6
  gated StreamMarkdown benchmarks skipped) and `./repo test ios-ui
  --simulator "$UDID"` reported 4/4. Those counts are pinned to that revision
  and are not current inventory; re-run `./repo test ios-unit --list` or the
  plan at your revision instead of quoting them. The Android symbol audit is
  explicitly out of scope for that pass.
