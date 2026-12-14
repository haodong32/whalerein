# Testing

## Validation scope

| Scope | Covers | Environment |
|---|---|---|
| Unit | Module behavior, validation, state transitions and errors. | Native toolchains and isolated fixtures. |
| Integration | Protocol compatibility, PostgreSQL, broker transport, CLI-to-Rust-Host journeys and pinned DSH/browser tests. | Independent Linux Docker container. |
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
| `storage` / `transport` | Real PostgreSQL transactions/migrations; the real WebSocket data plane, TLS, handshake and in-process channel enforcement. | Single infrastructure boundary. |
| `chain` | Multi-process CLI ↔ Access ↔ WebSocket ↔ Rust Host flows, multi-node operations, restart/disconnect/race recovery. | Use for product journeys whose primary behavior is the CLI, transport or Host. |
| `native-dsh` | Real DSH adapter contracts, real DSH streaming/approval/recovery, Playwright browser UI, bundle provenance. | Highest cost; do not duplicate generic protocol, pairing, revocation or state-machine matrices here. |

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

Run `./repo plan` to list the projects and commands affected by the current change set; it is a starting point, not a replacement for the rules below.

Choose integration targets by changed behavior, not directory count:

- Protobuf schema, serialization or cross-language bindings: `./repo check proto` and `./repo test protocol`.
- Storage transactions, persistence or migrations: `./repo test storage`.
- WebSocket/TLS connections, transport framing or reconnects: `./repo test transport` (add `chain` if end-to-end recovery is affected).
- CLI/Access/Host request flow, approval, deduplication or recovery: `./repo test chain --only TEXT` during iteration, then `./repo test chain`.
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
- **Android**: `android-state` (JDK-only) runs on ordinary PRs; `android-bridge-jvm`,
  `android-ui`, `android-integration` and `android-performance` are opt-in. Missing
  SDK/device exits with prerequisite status `3`. See
  [apps/android/README.md](../apps/android/README.md).
- **Contract checks** (offline, when `proto` is affected): `./repo check proto`,
  `python3 proto/v1/bindings/swift/check_swift_surface.py`, and
  `python3 tests/integration/drivers/protobuf/proto_compat.py --check`.
- **Client environment contract**: [contracts/client-environment/](../contracts/client-environment/README.md)
  is the single schema source; parity tests must match `cases.json`.

## Deployment acceptance

`tests/acceptance` is an opt-in Go suite (`-tags acceptance`) driving the
Compose stack ([deploy/README.md](../deploy/README.md)) over the real WebSocket data plane and HTTP.
Run it serially; never open the node SQLite file while Access is running
(`withStoppedDatabase` stops Access first for host-side reads/seeds).

Required environment variables (missing restart/stop commands fail instead of
skipping): `WHALEREIN_ACCEPTANCE=1`, `WHALEREIN_ACCEPTANCE_RESTART_ACCESS`,
`WHALEREIN_ACCEPTANCE_RESTART_BROKER`, `WHALEREIN_ACCEPTANCE_STOP_ACCESS`,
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
| Quick PR | Ordinary PR push (`.github/workflows/ci.yml`) | Affected-project static checks & fast unit tests on Linux (Rust format-only; JDK-only `android-state`). Target ≤3 min/job. |
| Full CI | `run-full-ci` label event, `main` push, nightly, dispatch (`full-ci.yml`) | Full checks, builds, ≥90% coverage, macOS/Windows native Rust, contract checks, deployment acceptance, Android device/bridge suites, iOS Unit + UI shards. |
| Full integration | `run-integration` label event, nightly, dispatch, release `workflow_call` (`integration.yml`) | Complete isolated Linux integration suite (`--parallel 2`) + attachment E2E; optional on PRs. |
| iOS stack integration | Nightly / manual `integration` dispatch | `./repo test ios-integration` on self-hosted macOS (`vars.WHALEREIN_IOS_STACK_RUNNER` with Docker + Xcode). |

- Label triggers (`run-full-ci`, `run-integration`) apply only to that exact
  revision; after pushing new commits, remove and re-add the label.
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

- Managed-session authority renewal is covered by unit tests of the delivery
  state machine (`crates/core/src/api/core/authority_tests.rs`) and by review of
  the `ensure_channel_inner` ordering, but there is no end-to-end test that
  issues a second command after the 60s scoped-authority lifetime and asserts
  the fresh relay happens before the Host request. The Core test harness has no
  combined Cloud-account + Access-relay + Host-channel fixture yet.
- The container WebSocket transport group runs
  (`./repo test transport`, 7 cases: real round trip, foreign-channel denial,
  unknown-credential 401 and a wss round trip); it found and now guards the
  in-process readiness regression. The `chain` group still fails in setup while
  the CLI pairing call waits out its 90s timeout, so the end-to-end
  CLI/Access/Host journeys are not yet a usable gate; the Host fixture's missing
  `WHALEREIN_HUB_WS_URL` was fixed on the way. The investigation also found and
  fixed a real Core wire bug: best effort was encoded as frame flag `2` while
  Access accepts only zero or the reliable bit, so every Core/CLI connection was
  rejected with 1002 and reconnected forever. The remaining chain failure is
  later. Evidence from the persisted Access log and database: pairing and the
  device WebSocket handshake succeed (all seven subscriptions are acknowledged,
  the CLId's channel query is published on `host/{h}/device/{d}/query`), but the
  Host never subscribes to that per-device query lane - it subscribes only to
  `host/{h}/request`, `host/{h}/svc/self-status/request` and `presence/{h}` - so
  the query is dropped and Core times out establishing the Host channel. The
  Host also publishes every `Outbound::Event` on the host-level `.../event`
  channel although the variant carries `device_id`, while devices subscribe to
  `.../device/{d}/event`. Both are real WS-cutover gaps in the Host transport
  and the next unit must add the per-device query subscriptions and route events
  by `device_id`.
- E2E, acceptance and benchmark suites are not run on developer machines without
  Docker; they are compile/hygiene checked locally and must run in the container
  CI tier.
- iOS builds require Xcode and a generated project; no Swift compilation is
  verified by the local suites.
