# WhaleRein repository tasks

`./repo` coordinates native engineering tools through Python and uv. Project
processes belong to each project's README; the server stack belongs to
[deploy](../../deploy/README.md). The product executable `whalerein` is separate.
For Agent task selection, use the
[whalerein-repo skill](../../.agents/skills/whalerein-repo/SKILL.md).

## Commands

Run commands from the repository root. Run `./repo` or `./repo --help` for the
command overview and common examples. Use `./repo COMMAND --help` for parameter
meanings, defaults, selection constraints and command-specific examples. Invalid
arguments include a hint to the relevant help; a bare `./repo` exits successfully
without executing a task.

| Command | Behavior |
|---|---|
| `projects` | List registered IDs, paths, languages and supported operations. |
| `plan [--base REF]` | Read-only. List files changed since the merge base with `REF` (default `main`, plus uncommitted and untracked files) and suggest affected projects, iteration commands, final coverage commands and integration targets (`proto`, `storage`, `transport`, `chain`, `native-dsh`, or the leaf owning a changed integration case) with a reason each. Integration hints are candidates, not requirements: iterate with `--only TEXT` and follow [testing policy](../../docs/testing.md#choose-checks-for-a-change). Use `--json` for machine output. |
| `doctor [TARGET]` | Probe basic tools or prerequisites for a target. `doctor --matrix` reports which `test` targets this machine can run and which tools block the rest. |
| `fmt [TARGET]` | Write formatting changes. |
| `check [TARGET]` | Check formatting and run static analysis without modifying source. |
| `build [TARGET]` | Build applicable projects; Access writes `.data/bin/whalerein-access`. |
| `generate ios` | Generate the Xcode project on macOS. Xcode prepares Rust bindings during builds. |
| `test [TARGET]` | Run native unit tests by default; see selection below. |
| `report RUN_DIRECTORY` | Render saved report.json as report.html in the run directory. |
| `report snapshots [--bundle-images\|--embed-images\|--serve [--port N] [--no-open]] [--output PATH]` | Aggregate saved golden snapshot results and rerender the offline gallery (default `.local-docs/snapshots/index.html`). `--embed-images` inlines every image as a `data:` URI into one self-contained HTML file; `--serve` keeps relative images and serves the gallery and its snapshot images (not the rest of the repository) over `127.0.0.1` until interrupted. |
| `recover RUN_DIRECTORY` | Clean up resources whose ownership is recorded in an abandoned run. |
| `proto` | Generate committed Go/JS bindings. Use `check proto` to verify consistency. |
| `bench` | Measure the plugin–Access–client path under controlled network conditions. |
| `bench-compare -b DIR -c DIR` | Compare saved benchmark runs under the predeclared protocol. |

Targets are exact IDs scoped to the action. Bare `check` selects local static
checks and bare `test` selects unit targets. Command help lists the valid targets
and their tools. Inspect [projects.toml](projects.toml) or `./repo projects` for the
registered native projects.

Rust formatting targets selected packages. Node format/check/build operations
require manifest scripts (`fmt`, `fmt:check`/`lint`, `build`). Python supports
format/check/test. `check` does not execute tests, start services or generate
bindings. `check proto` verifies the generated Go/JS bindings. `check proto-rust`
selects only the Rust binding project's static checks.

`doctor` probes executables and versions without installing tools. Package
installation, daemon readiness and deployment behavior require separate checks.
Integration requires host Python/uv and Docker buildx; native compilers run in
the image. The server stack separately requires Compose.

## Worktree build caches

Before the first Rust build in a new worktree, seed its local Cargo target
directory from the primary checkout. This command works with plain Git and
with Worktrunk.

```bash
uv run tools/repo/worktree-cache.py
```

After approval, Worktrunk's `pre-start` hook runs the same command on creation
when `uv` is available. Run it directly after `git worktree add`, or when
Worktrunk hooks are skipped. The command skips seeding when Cargo's target or
build directory is overridden in the environment. If you set either directory
in Cargo config, skip seeding with `wt switch --no-hooks`.

The command copies only the primary checkout's `target/` into a fresh local
`target/`. It uses copy-on-write cloning where supported on macOS and GNU
Linux. Use an idle primary build directory as the source. Cargo checks the
copied artifacts and rebuilds anything it considers stale, including artifacts
that depend on absolute paths. An existing `target/` or a missing source cache
leaves the destination alone.

pnpm already shares the per-user package store across worktrees. Use
`pnpm install --frozen-lockfile` to link dependencies in each worktree. The
store can also reuse cacheable dependency install-script output. Application
build output and local development caches stay within each worktree.

## CI project selection

`./repo check repo` enforces the twelve top-level component directories
documented in [repository boundaries](../../docs/architecture.md#repository-boundaries).
It considers tracked and unignored files, leaving hidden tool metadata and
ignored build output outside this check.

GitHub CI compares the PR base with the tested merge revision, or a main push's
previous revision with its new revision. Deleted/renamed paths participate in
selection. Documentation-only changes skip product jobs; unknown inputs select
all affected projects except the Android-only state project. Missing history
fails selection rather than silently skipping.

`projects.toml` remains the project inventory. Its `depends_on` relationships
expand affected consumers: Core changes include CLI; Hub
changes include `hub-codex`, `hub-dsh`, and `hub-app`; `dsh-app-server` changes
include `hub-dsh` and `hub-app`. Rust/Node root manifests and lockfiles select their ecosystem;
protocol, fixtures, shared tooling, workflow, deployment and integration changes
select all projects except the Android-only project. Android state source and
shared Android Gradle inputs select only `android-state`; app and bridge changes
belong to the explicit Android workflow. Selection changes do not change local `./repo test` defaults.

The push workflow runs independent Rust, Go, Node, Kotlin and Python quick jobs
in parallel, without a preceding selection job. Each job selects affected
projects before installing toolchains. Rust only checks formatting; Go, Node and
Python run checks and unit tests without coverage or a separate build; Kotlin
runs the JDK-only `android-state` Gradle checks and tests with JDK 21 and no
Android SDK, NDK or device. These are partial
iteration checks, not evidence of Rust compilation, platform behavior or coverage.
Three minutes is the quick-job performance target, including setup and report
upload but excluding runner queueing. A final timing step emits a warning after
completion if a job exceeds the target; elapsed time alone does not change test
success. Quick jobs, the final gate and lightweight iOS decision/gate jobs have
ten-minute safety timeouts to stop stuck runs. Test failures and safety timeouts
still fail the checks. Superseded push runs are cancelled.

The separate `full-ci.yml` runs on the `run-full-ci` label event, manual dispatch,
main pushes, merge queue and nightly schedule. Leaving the label attached does
not rerun heavy jobs on later pushes. Full verification runs checks, supported
builds and unit coverage, plus deployment acceptance when `access` is selected,
protocol contracts when `proto` is selected, and the Android device and Core
bridge JVM suites when Android-facing paths changed. Mobile binding dependencies
registered in `projects.toml` and `proto/` count as native Android inputs on
an explicitly requested run. A manual dispatch can additionally request the
physical-device Macrobenchmark. Android device work is never part of the
ordinary quick `CI gate`. Protocol generation is checked
once in the contract job rather than again in the Node job. `Full CI gate` requires every selected job; it is distinct
from the required quick `CI gate`.

Affected Rust projects additionally run on `macos-26` and `windows-2025` native
runners, with checks, builds and per-crate coverage gates. The DSH pipe has a
[dedicated Windows workflow](../../.github/workflows/dsh-app-server-windows.yml)
for x64 and ARM64 tests. The native matrix uses
the same project inventory and consumer expansion as Linux. Native failures
block `Full CI gate`. Client-environment contract files select Core and
its consumers, without scheduling unrelated Access or repository tooling.
The macOS Core job explicitly runs the otherwise ignored Keychain round-trip
in a temporary keychain and verifies execution and cleanup. Windows also runs
focused repository-runner tests for its native pipes and process-tree deadlines.
The Windows runner buffers child output because Windows selectors cannot watch
subprocess pipes; timeout/interruption retains observed output and terminates
the child tree. CI invokes the repository module through its active Python
interpreter so Windows does not need to execute the Unix `./repo` launcher.
For the same entry on Windows, use
`uv run --project tools/repo python -m repo <command>`.
`repo.native_ci` installs checksummed native protoc 36.2 and owns the isolated
Keychain check; it does not start development services. macOS/Windows reports
are uploaded as `ci-native-<os>-<sha>-<attempt>` Artifacts.
Native dependency/build caches are also retained after failed verification so
debugging does not repeatedly rebuild the same toolchain. These caches contain
build artifacts, not successful-test receipts.

Inspect selection locally without running tests or contacting GitHub:

```bash
python3 tools/repo/src/repo/ci.py plan --base BASE_SHA --head HEAD_SHA
uv run --project tools/repo python -m repo.ci run --projects '["core", "cli"]'
```

For the lightweight push path:

```bash
python3 tools/repo/src/repo/ci.py quick-plan --base BASE_SHA --head HEAD_SHA --kind rust
uv run --project tools/repo python -m repo.ci quick --projects '["core", "cli"]'
```

The `run` command executes selected projects through `./repo check`, applicable
`./repo build` operations and `./repo test --coverage`. Rust registry/build caches
and the pinned coverage tool are cached separately. Full CI disables Rust
incremental compilation and uses line-table-only debug information to reduce
cache/build size. Profile-only cleanup preserves cached instrumented builds,
while removing old execution counts before each package measurement. Reports
remain downloadable Artifacts with seven-day retention; no Summary or Pages publishing is configured.
The Go artifact also includes the native coverage profile when available, even
when the run fails its coverage gate.

## Integration CI

The separate Integration workflow provides merge-queue, daily (03:17
Asia/Shanghai), manual and reusable release-gate execution. See
[CI test tiers](../../docs/testing.md#ci-test-tiers) for trigger, evidence,
concurrency and report rules. It calls `./repo test integration`, which
starts its own isolated test runtime.

The workflows already run the complete suite on a `merge_group` tree, but this
personal repository cannot enable GitHub's merge-queue ruleset, so that tier is
inactive here. On a pull request, add the `run-integration` label to request the
suite for that label event; later pushes do not rerun it, so remove and re-add
the label to verify a new revision. The check is reported but not required. PR and queue runs do not establish the
scheduled main-branch cache baseline. Reports are uploaded as
`integration-<run-id>-<attempt>` Artifacts.

Every run reclaims unused preinstalled images and SDKs on its disposable
GitHub-hosted Linux VM and requires 24 GiB free before image building. The
storage helper rejects local, self-hosted and non-Linux environments.
The runner preserves observed execution facts when a run fails.

Inspect its content fingerprint locally:

```bash
PYTHONPATH=tools/repo/src python3 -m repo.integration_ci key --revision HEAD
```

Only complete successful full-suite reports can create a cached receipt; errors,
partial selection and discovery-only runs cannot advance the baseline. Manual
and release callers always rerun; scheduled execution may skip identical inputs.
The GitHub workflow and receipt helper remain distinct from the native integration
runner, which owns image building, execution and verified cleanup.

## Output and exit status

Global `--json` writes one `whalerein/repo/v1` result envelope to stdout; progress
and diagnostics go to stderr. Under `--json`, the long-running
`report snapshots --serve` reports its URL on stderr and writes the envelope only
after the server stops. `--verbose` enables bounded, sanitized diagnostics.
Help and version requests produce informational text. Native subprocess exit
codes are retained in results; the CLI reports:

| Exit | Meaning |
|---|---|
| 0 | Success. |
| 1 | Operation, collection or coverage failure. |
| 2 | Invalid CLI request, unknown target or unmatched case filter. |
| 3 | Missing prerequisite reported by doctor or a prerequisite error. |
| 130 | Interruption. |

There is no global dry-run or native argument passthrough. Use native tools for
specialized options that the repository interface does not expose.

## Link performance benchmark

`./repo bench` measures delivery through the Rust Host, Access (in-process WebSocket)
and CLI in an isolated Linux container. Each Watch attaches before the native DSH fixture
emits a fixed 32-increment reply at an independent cadence. The first actual
source emission starts the clock. The fixture checks for zero native sends.

```sh
./repo bench
./repo bench --observation aggregate
./repo bench --scenario recovery
./repo bench --scenario mixed-load --p95-scope per-arm --attempts 40
./repo bench --network jitter --link client
./repo bench --replay .data/benchmarks/20261125T120000-abcd1234
./repo bench-compare --vary network -b suite/watch-normal-host -c suite/watch-high-rtt-host
```

### Current contract

The bench writes **case schema 2**, **suite schema 2** and workload version 8
only. Retired and future case, suite, event and comparison documents are
rejected with an explicit unsupported-version error; there are no legacy
readers, version branches or fallback decoding. Keep older reports as
historical artifacts and start new baselines from identical current-format
conditions. The DSH App Server and Rust Host change the measured runtime, so
start a new benchmark baseline after migrating from the legacy fixture.
Trace mode captures fixture emissions, the App Server's native Watch callback
and successful socket write, Rust Host queue admission and removal, WebSocket client
publication, Core receipt and delivery, and CLI output. Preview joins use
run-local stream and block tokens plus the exact frame range. Host publication
records WebSocket client acceptance, while Core receipt proves arrival at the
receiver. Capture completeness measures recorded data and stage coverage
measures the instrumented boundaries.

The raw fixture checkpoint is `benchmark.json`. `repo.benchmark.model`
validates it and derives every business row, deadline snapshot, denominator,
percentile and verdict; the runner, summary and comparator never re-derive
business rules. Offline `--replay DIR` reads that published current report,
re-runs the same model with no container, and fails if the derived sections
differ from the saved ones.

Each case records its endpoint (`cli_stdout`), observation mode, capture
quality, artifact manifest, product outcome, warmup/measured denominators,
deadline visibility and terminal integrity, plus pending bytes, peak backlog,
longest pending stall and attribution coverage. A trace-mode case also
publishes one `case.pftrace` with a checksum and exemplar index. Failed trace
export makes the command exit nonzero while preserving the business verdict.

### Observation modes

| Mode | Capture |
| --- | --- |
| `off` (default) | External Watch/CLI measurements only. |
| `aggregate` | Adds the existing component aggregate metrics. No detailed timeline. |
| `trace` | Adds typed component facts and one native bounded `case.pftrace`. |

Secrets are passed to the fixture in a mode-0600 env file, never on the logged
command line: `WHALEREIN_BENCH_MODE`, `WHALEREIN_BENCH_OBSERVATION`,
`WHALEREIN_BENCH_RUN_ID`, `WHALEREIN_BENCH_CAPTURE_KEY` and the private
`/reports` outlet directory. The seeded slot plan is written to the private
case directory before the container starts, so partial facts and unstarted
slots survive interruption.

### Default suite

| Condition | Workload |
| --- | --- |
| Normal | One Watch with the default text cadence and no extra network impairment |
| Sustained weak network | The same Watch with added RTT, jitter, and random loss as three separate cases on the Host link |
| Brief outage | The same Watch during a client-link blackout. The fixture forces the existing Watch TCP connection down and restores the link after the scheduled interval |
| Mixed load | Counterbalanced idle/bulk pairs with scheduled history reads and an attachment on the bulk arm |

The default suite runs six cases from one frozen source snapshot and build.
Each case owns its container, private slot plan and `benchmark.json`. The root
`suite.json` indexes case status, slot plan, observation mode, capture quality,
endpoint, artifact manifest and outcomes. Failed cases stay in the report while
subsequent cases run. An interruption leaves unstarted cases pending and keeps
the facts already written.

Set `--scenario watch`, `--scenario recovery`, or `--scenario mixed-load` for
one workload. Supplying `--network` or `--link` also selects a single case.
The recovery workload controls the client link so it can exercise Watch
reconnect and catch-up. Its default blackout begins at 800 ms and lasts 1 s.
The start follows the source cadence. The duration is capped at 1 s and
shortens for fast cadences so source text continues during recovery.

| Profile | Added RTT for each selected link | Jitter per direction | Random loss per direction |
| --- | ---: | ---: | ---: |
| `normal` | 0 ms | 0 ms | 0% |
| `high-rtt` | 280 ms | 0 ms | 0% |
| `jitter` | 280 ms | 40 ms, normal distribution | 0% |
| `loss` | 280 ms | 0 ms | 1% |

`--link host` shapes Host WebSocket. `--link client` shapes the client's WebSocket and
HTTP connections. `--link both` shapes both endpoints. The fixture probes both
endpoint listeners and a reference listener before measurement.

### Results

- **Correct by deadline** requires an on-time valid terminal and passing
  terminal integrity. Both are judged separately from deadline visibility.
- **First text** measures the first positive verified visible prefix.
- **Pending bytes, peak backlog and longest pending stall** describe what was
  still outstanding at the cutoff and how long text waited for an advance.
- **Maximum display delay** measures the slowest source increment in an
  attempt. An increment first shown in the final reply keeps its original
  source timestamp.
- **Attribution** is available only in trace mode with a verified shared clock
  and complete coverage. Off/aggregate mark it unavailable instead of guessing.
- **Waterfall** joins each source increment through the adapter, Host
  coalescing/queue/publish, Core receipt/delivery and CLI write to the observed
  stdout record. Matched edges are unioned inside the increment window; missing
  or ambiguous edges stay explicit and the remainder is `residual_ms`. Host
  coalesced batches join per-frame handoffs by sequence-range containment, not
  by a merged batch token. `access_transport` covers client-bound WebSocket
  forwarding only; it has no stream identity, so preview transport is not
  claimed as a per-increment join.

Slot accounting reconciles every planned attempt, including setup failures,
interruption and unstarted work. Product, fixture and unknown failures stay
separate. Failures remain in correctness denominators. For mixed load the
report shows scheduled/started/completed/overlapping reads, the union of Watch
exposure, bulk-minus-idle deltas in both pair orders and the bulk-read gate;
zero or unknown overlap cannot establish load impact.

Defaults are 30 measured attempts and four warmups per case, a 100 ms source
cadence, a 10 s deadline and a 1 s duplicate observation window. Zero warmups
are valid. Mixed load requires an even measured count and an even warmup count;
odd plans fail before any build artifact or container exists. A per-arm P95
request (`--p95-scope per-arm`) requires at least 40 measured attempts and at
least 20 eligible successes per arm.

### Comparisons

`./repo bench-compare` writes a schema-2 comparison declaration and result with
explicit versions, configuration fingerprint, single-machine topology,
shared-clock policy, artifact provenance, observation mode, budget revision and
conditions. Each dimension is one-way and incomparable inputs are rejected:

| `--vary` | May differ | Everything else |
| --- | --- | --- |
| `build` | product build | network, observation mode, fixture, platform, workload |
| `network` | declared network setting | same build, observation mode and workload |
| `observation` | observation mode | same build, network and workload |
| `aa` | nothing | same build and identical conditions; measures precision |
| `predecessor` | product build | off mode on both arms, same harness/workload/endpoint |

Matched runs contribute one difference per metric. The comparator requires at
least five matched pairs and at least 20 usable successes per P95 (or a stricter
declared floor). It reports the mean paired difference with a one-sided upper
bound; a difference beyond the tolerance is a regression, a bound crossing the
tolerance is inconclusive, and missing coverage or too few samples stays
inconclusive. External correctness/latency/resource verdicts are reported
separately from same-build mode overhead and the disabled-path predecessor
comparison.

Observation and predecessor verdicts require a frozen budget declaration
(`--budget FILE`); without one they stay inconclusive. A stale or expired
budget is never a pass. A/A runs establish measurement noise but not product
overhead. Record both predecessor and candidate revisions; an unrelated product
change or incompatible baseline limits causal attribution and stays
inconclusive. Use `--output FILE` to save the comparison JSON.

`--vary build` permits different builds under otherwise identical conditions;
use `--vary aa` for the same build. `--vary network` locks the build and varies
only the selected profile. Pair independently run reports in the supplied
order.

## Test selection

[Test policy](../../docs/testing.md) defines when unit, integration and release
validation are required. The command accepts:

```bash
./repo test core
./repo test --project android-state
./repo test core --only reconnect
./repo test core --list
./repo test repo --coverage
./repo test protocol
./repo test chain --parallel 2
./repo test chain --only test_send
./repo test protocol-vectors --list
./repo test integration
./repo test ios-integration --simulator SIMULATOR_UDID
./repo test ios-snapshot --simulator SIMULATOR_UDID
RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --only ConnectionStatusSnapshots
./repo test hub-snapshot --only settings/cloud-ready
```

`protocol` is an alias for `protocol-vectors`. `integration` runs
`protocol-vectors`, `storage`, `transport`, `chain`, and `native-dsh`. The iOS targets require a native macOS host. Use
`ios-unit`, `ios-ui`, and `ios-integration` for whole plans, or `ios-ui-smoke`
for the CI smoke selection. Bare test selects registered unit targets only.

The golden snapshot leaves are `ios-snapshot` and `hub-snapshot`. They are
isolated from `ios-unit` and generic Node unit discovery, never enter the Unit
coverage gate and are not selected by a bare `./repo test`. `ios-snapshot`
builds the `Snapshot` test plan on the `WhaleReinSnapshot` scheme;
`hub-snapshot` runs the Hub UI Playwright golden suite. See
[Snapshot tests](#snapshot-tests).

The Android JDK-only project is `android-state` (Kotlin/JVM, Gradle included
build). It is a normal unit target and supports `check`, `test`, `--only` and
`--list`. Focused runs use the state build's `-PcaseFilter` JUnit condition, and
listing uses `-PcaseList=true`; neither executes unselected bodies. Filtered
runs count only observed non-skipped cases, so an all-skipped result is an
unmatched selector. Its `--coverage` runs JaCoCo verification and reports
per-package line ratios against the 90% gate; ordinary quick CI does not request
coverage. The explicit device targets are `android-ui`, `android-integration`
and `android-performance`; they require `adb`, the Android SDK and a compatible
target, while `android-performance` requires a physical device.
`android-integration` runs both the app instrumentation suite and the
`:core-bridge` instrumentation suite. `android-bridge-jvm` runs the Core bridge
adapter JVM cases with the Android SDK, Cargo and `protoc`, but no `adb` or
device. A missing prerequisite produces unavailable evidence with exit status 3.
Instrumentation case selection filters parsed case IDs, and an unmatched
`--only` is invalid usage. See
[apps/android/README.md](../../apps/android/README.md).

| Option | Targets | Additional constraints |
|---|---|---|
| `--project ID` | `test` only | Unit project ID; equivalent to the TARGET positional argument. Do not pass both. |
| `--only TEXT` | Leaf targets | Literal, case-sensitive case ID substring. An unmatched filter is invalid usage. Android device suites filter parsed instrumentation case IDs. |
| `--coverage` | Unit targets | No `--only` or `--list`. Kotlin/JVM `android-state` uses JaCoCo per-package lines; the Android device suites reject the option. |
| `--list` | Unit, Linux integration, iOS leaves, and Android device leaves | No coverage; Node static listing is unsupported and `hub-snapshot` has no list mode. Kotlin listing runs Gradle list mode; Android device listing runs instrumentation in log mode and requires a device. `android-bridge-jvm` has no list mode. |
| `--parallel N` | Linux integration targets | 1–8 independent hash shards, default 1; incompatible with `--list`. |
| `--integration-timeout SECONDS` | Linux integration targets | Positive run deadline covering preparation through execution, defaults to 7200 seconds. |
| `--simulator UDID` | iOS targets | Exact Simulator device UDID. |
| `--shard INDEX/COUNT` | `ios-ui` | Run a 1-based shard of the sorted XCTest inventory, with 2–8 shards. Incompatible with `--only`. |
| `--record` | `ios-snapshot`, `hub-snapshot` | Record or update golden baselines instead of verifying. Equivalent to a truthy `RECORD_SNAPSHOTS` (`1`/`true`/`yes`/`on`) for that run. |

Run different iOS shards on separate simulators or runners. Cover all shards of
one revision and one test plan to verify the full UI suite.

`--parallel N` preserves the selected case set and distributes cases by a stable
CRC32 of each pytest node ID. Each shard has its own runtime and result export.

`--list` discovers cases without executing test bodies. Rust discovery can
compile tests and integration discovery can build its image. Node static listing
is unsupported and fails explicitly. Go lists top-level cases; dynamic children
require execution and can be selected by a full `package::TestParent/child` ID.
Necessary imports, fixtures and parent test code can still execute for a selected
child. Unselected cases do not inflate totals.

Rustdoc uses the case IDs shown by discovery, including for compile-only
examples. Select the complete documentation target with
`./repo test core --only doctest::`. A narrower selection runs only when
Rustdoc can isolate the selected examples from the rest of the inventory.

Node IDs use `file::parent/child` name paths. Each segment escapes `~` as `~0`
and `/` as `~1`: a root named `parent child`, a root named `parent/child` and
`child` under `parent` have distinct IDs. Line numbers are location metadata.
File-qualified name filters anchor at the beginning of the native full name
before execution. Node joins ancestor names with spaces for native matching;
use distinct native full names when targeting individual cases.

Selectors use the encoded ID spelling, including when only a name substring is
provided. For a root test named `parent/child`, the name portion of its ID is
`parent~1child`; for the literal name `parent~1child`, it is `parent~01child`.
For example, with project ID `host` and file `test/example.test.js`:

```bash
./repo test host --only 'parent~1child'
./repo test host --only 'host::test/example.test.js::parent~01child'
```

The first selects the slash name; the second selects the literal tilde name.
The example file/names illustrate syntax; use actual IDs from your saved report.

## Snapshot tests

`ios-snapshot` and `hub-snapshot` render the client golden snapshot plans and
write one shared offline review gallery. `ios-snapshot` renders the seven-bucket
iOS plan on a real simulator and needs macOS, Xcode and a simulator UDID when
more than one iPhone is booted. `hub-snapshot` renders the four Hub UI buckets
with Playwright against Vite `hub-fixtures` and needs the workspace dependencies
(`pnpm install`) plus Playwright Chromium
(`pnpm --filter @whalerein/ui exec playwright install chromium`).

```bash
./repo generate ios
./repo test ios-snapshot --only ConnectionStatusSnapshots --simulator SIMULATOR_UDID
RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --only ConnectionStatusSnapshots --simulator SIMULATOR_UDID
RECORD_SNAPSHOTS=1 ./repo test ios-snapshot --simulator SIMULATOR_UDID   # full re-record
./repo test hub-snapshot
RECORD_SNAPSHOTS=1 ./repo test hub-snapshot --only settings/cloud-ready
./repo report snapshots
./repo report snapshots --serve                 # serve original PNGs over 127.0.0.1
./repo report snapshots --bundle-images --output /tmp/snapshot-gallery/index.html
./repo report snapshots --embed-images --output /tmp/standalone-gallery.html
```

- The plan builds `TestPlans/Snapshot.xctestplan` on the `WhaleReinSnapshot`
  scheme. `ios-unit`, `ios-ui` and `ios-integration` keep the `WhaleRein` scheme
  and never build the snapshot target, so `--fast` and the Unit coverage gate
  are unaffected.
- `hub-snapshot` runs `node --test` on
  `host/desktop/ui/test/snapshots/index.test.mjs`. Generic Node unit discovery
  skips `test/snapshots/`, so the golden suite runs only through this target.
- `--only` is a literal, case-sensitive substring of the full native test name
  (`WhaleReinSnapshotTests/<Class>/test_<state>` on iOS,
  `<describe> <test>` on Hub); an unmatched `--only` fails with
  `No test cases match --only` instead of passing an empty run. `--list`
  discovers iOS cases without running bodies and is rejected by `hub-snapshot`.
  iOS `--json` and `--output` keep the usual run-directory contract;
  `hub-snapshot` rejects `--output`, `--coverage`, `--parallel` and
  `--integration-timeout` because it has no runner report or coverage.
- Record mode is requested with `--record` or a truthy `RECORD_SNAPSHOTS`
  (`1`/`true`/`yes`/`on`); every other run verifies. Verification failures keep
  the report/gallery and exit non-zero; `hub-snapshot` also prints the failing
  snapshot diagnostic to stderr.
- The iOS runner injects absolute worktree paths into a derived `verification.xctestrun`
  (`TestTargets.EnvironmentVariables`):
  `WHALEREIN_SNAPSHOT_REFERENCE_ROOT` (`apps/ios/WhaleReinSnapshotTests/__Snapshots__`),
  `WHALEREIN_SNAPSHOT_ARTIFACT_ROOT` (`.local-docs/snapshots`),
  `WHALEREIN_SNAPSHOT_REPO_ROOT`, `WHALEREIN_SNAPSHOT_RECORD` (`1`/`0`) and
  `WHALEREIN_SNAPSHOT_RUN_CONFIG` (JSON with xcode, simulator, runtime, arch and
  git commit). The harness adds display scale and precision fields itself.
  `hub-snapshot` exports `WHALEREIN_SNAPSHOT_REPO_ROOT` and
  `WHALEREIN_SNAPSHOT_RECORD`; the Hub harness resolves the same default
  reference/artifact roots and records Chromium, OS, arch, commit, display scale
  and precision in `runs/hub.json`.
- Artifacts stay untracked under `.local-docs/snapshots/`:
  `results/<platform>.jsonl` and `runs/<platform>.json` (legacy root
  `results.jsonl`/`run.json` are still read; records are deduplicated by `id`
  keeping the newest `recordedAt`), `latest/<platform>/…` for actual/diff PNGs,
  and the generated `index.html`. The gallery is regenerated after every
  snapshot run; a render failure is reported on stderr but does not mask the
  test or verification exit code.
- The gallery is one offline HTML page for both platforms that reuses the packaged daisyUI assets
  inline (no CDN, no new frontend build) and is designed around the images: a
  slim sticky top bar (platform switcher, Catalog/Flows view switch, theme
  toggle, status chips, search, bucket/kind/display filter menus, thumbnail-size
  control, Overview) and a sticky bucket sidebar on wide screens
  (a scrollable chip row on narrow screens). Each bucket renders screens and
  sheets as dense justified filmstrips with uniform two-line captions (state,
  then component) and chips overlaid on the image, and components as
  multi-column component cards with their states wrapped inside, so
  single-state components do not leave empty rows and all screens scan in a few
  rows. Thumbnail sizes are S/M/L (screens 200/300/420px, sheets 180/260/360px,
  in-card states 160/230/320px × 0.75).
  The Flows view renders the declarative graphs from
  `reports/snapshot_flows.py` (`All flows` per platform, SVG edges, state pills
  and sheet chips), with a node walkthrough that opens the graph's screens in
  order in the lightbox. Flows only include snapshots that actually exist; a
  missing node or edge is dropped and nodes are re-compacted into the grid.
  The lightbox is a split studio: a dark canvas with the image, comparison tabs,
  before/after slider, prev/next counter and Fit/Actual-size toggle, plus a
  right-hand inspector with the title, status, variant band, tags, state/variant
  and flow continuity links, Copy ID/Copy reproduce/Copy link/Download actions
  and the full snapshot id and bucket/kind/component. Backdrop click or Escape
  closes it; `#snapshot-<anchor>` links open a snapshot directly.
  Search and filters combine, hide empty cards and groups, and update the
  result count; `/` focuses search.
  Clicking a thumbnail opens a near-fullscreen lightbox with prev/next, zoom,
  copy-id/copy-reproduce, and reference/actual/diff tabs plus a before/after
  slider for changed or failed snapshots. Run configuration, the bucket summary
  and the needs-attention list live in an Overview drawer that is closed by
  default; it opens automatically only when something needs review. By default
  image references are relative so the file opens directly via `file://`;
  `--serve` (optionally `--port N`, `--no-open`) serves the relative gallery
  and its snapshot images over `127.0.0.1` and prints its URL until interrupted;
  in `--json` mode that URL is announced on stderr when the server is ready and
  the single result envelope is written to stdout only after the server stops;
  requests for other repository paths are refused, and loopback binds accept
  only loopback `Host` headers; `--bundle-images` copies referenced images
  content-addressed into `<output dir>/images/` for artifact uploads;
  `--embed-images` inlines every
  image as a `data:` URI so a single HTML file works in sandboxed previews
  (blob/srcdoc iframes) that cannot resolve relative subresources. Embedded
  mode prefers downscaled WebP via `cwebp` (max dimension 1200px, quality 82,
  never upscaled), then macOS `sips` PNG resizing, then the original PNG bytes;
  identical files are deduplicated by content hash. It is mutually exclusive
  with `--bundle-images`.
- Golden PNGs under `apps/ios/WhaleReinSnapshotTests/__Snapshots__/**/*.png` and
  `host/desktop/ui/test/__Snapshots__/**/*.png` are tracked by Git LFS. Ordinary
  CI jobs skip LFS smudging and pull only the small build assets they need, so
  the snapshot baselines are not fetched in CI. Snapshot runs are local on-demand
  checks; no workflow currently runs `ios-snapshot` or `hub-snapshot`.
- The gallery source is `reports/snapshot_html.py`,
  `reports/snapshot_flows.py` and `templates/snapshot-report.html`; tests use a
  temporary fixture tree and never require a simulator or Playwright.

## Test scope and cost notices

Use [staged validation](../../docs/testing.md#choose-checks-for-a-change) to choose
iteration, final unit coverage and integration scope. During iteration, select a
target explicitly.

Before discovery, compilation or execution, public unit and Linux integration
tests print the selected projects or target, case-filter state, coverage state
and parallelism.
The filter text itself is not printed. JSON mode keeps notices on stderr and
adds `historical_duration` (`samples`, `median_ms`) to the result data.

History reads at most the 100 most recent `.data/runs/*/report.json` files, up to
8 MiB each, and takes the median of up to five complete successful runs with the
same target or project set, case filter, coverage/discovery mode, parallelism,
OS and CPU architecture. New reports record `timing_environment`;
older reports without it, corrupt/unreadable reports, failed/incomplete runs and
missing durations do not supply a cost estimate. Custom `--output` destinations
outside that directory remain valid reports but are not searched for history.

No comparable run means **unknown**, not zero. History includes recorded run wall
time (including test compilation), not a sum of case timings or a cold-build
prediction. Tool versions, input revisions, cache state and machine load may
vary; history neither proves current correctness nor prevents re-execution.
The three-minute quick-feedback target only produces warnings for expensive
history or an observed long run. Test results and existing execution deadlines
continue to determine success. There is no new deadline, approval, automatic
selection or result-skipping mechanism.

## Coverage and report facts

The repository enforces 90% per first-party scope. Go's native unit is statements
per package; Rust, Node and Python report lines. Generated protocol bindings are
excluded from coverage, but their tests still run. Missing tools, measurements
and below-threshold results fail the gate; passing cases alone do not satisfy it.

Python, Go, Node and Kotlin/JVM collect coverage with their case results in one
execution. For Go projects, use `go tool cover -func=<profile>` or `go tool cover
-html=<profile>` with the `coverage-<project>.coverprofile` in the report directory
to inspect the measured code blocks. Kotlin reports each JaCoCo package from
`apps/android/state/build/reports/jacoco/test/jacocoTestReport.xml`; the state
build also enforces its 90% per-package line rule.
Native Node tests keep manifest coverage include/threshold flags and fail when
Node reports no measured first-party lines (for example when every loaded file
lives under `test/`). UI and Hub UI collect Chromium's instrumented TypeScript
and Svelte lines, map them to the original sources and merge counts across
pages. Fixture-only mock code and dependencies are outside the measured
application package. A missing or empty line inventory fails the coverage
check.

Rust uses a separate
serial cargo-llvm-cov execution in a temporary build directory so cached
binaries and profile counts do not enter the measurement. The report labels
it `separate_measurement` and excludes those cases from execution totals.

Reports distinguish selection, inventory completeness, observed outcomes,
execution errors and coverage. Build/service failures are errors, not invented
cases. Native parent tests with results count; pure suites do not. IDs must be
unique within a scope. Progress events are presentation, not authoritative facts.

Cancellation stops subsequent native targets/packages and retains observed
results, including captured output from process cleanup. Known unexecuted cases
remain `not_run`; undiscovered Rust targets appear in `not_run_targets` without
invented case identities. An incomplete inventory has no asserted total count.

Run and scope wall time are distinct from native case/pytest phase timings.
Shared fixture setup belongs to its first consumer. Case times must not be summed
to infer wall time; missing or interrupted observations are not invented. Rust
stable libtest has no reliable per-case timing in this collector.

Runs default to unique directories under `.data/runs/`. Use `--output DIR` to
select a new run directory. `report.json` is authoritative and the tool renders
`report.html` from those facts. Environment-backed verification reports include
source and artifact identities, runtime checks, measured phase outcomes and
cleanup. Interrupted runs retain available observations. The offline HTML shows
the run outcome separately from inventory and case outcomes. Its top-line stats
partition every observed case outcome into Passed, Failed, Interrupted /
Cancelled, Skipped / Blocked and Not run / Todo; those counts sum to the case
total, and each stat's View tests action selects exactly that bucket.

```bash
./repo test repo --output .data/runs/my-check
./repo report .data/runs/my-check
```

Rendering uses only saved facts. Use `./repo recover RUN_DIRECTORY` after an
abandoned run to acquire its lease and retry cleanup of its recorded resources.
Diagnostic
redaction is bounded and best effort; tests must not print secrets or private
business contents.

## Architecture

[projects.toml](projects.toml) is the sole project inventory. It registers stable
IDs, paths, execution kinds, roles and necessary target configuration. Names and
scripts come from native manifests; new projects require explicit registration.
`test_platforms` hides the test command on other operating systems so a
Unix-only suite still gets checks and builds on Windows.

| Module | Owns |
|---|---|
| `cli.py` | Request parsing, dispatch, final output and exit status. |
| `targets.py` | Action target support, scope resolution, and prerequisite help. |
| `projects.py` | Registration validation and exact ID selection. |
| `toolchain.py` | Sequential formatting/check/build coordination. |
| `testing.py` | Public test routing, native unit execution and coverage policy. |
| `verification.py` | Shared run directory, phases, deadlines, cleanup and report. |
| `sources.py` | Frozen source inputs and their identities. |
| `integration_targets.py` | Linux integration scope, collection paths and artifact requirements. |
| `test_cost.py` | Advisory selection notices and comparable local wall-time history. |
| `runners/` | Ecosystem-specific commands, discovery and coverage. `runners/kotlin.py` owns the JDK-only Gradle state runner; `runners/android.py` owns explicit device suites and the Core bridge JVM suite. |
| `process.py` | Child processes, deadlines, process-group cancellation and capture. |
| `reports/model.py` | Versioned facts, validation and atomic persistence. |
| `reports/html.py` | Offline HTML presentation for test reports. |
| `reports/snapshot_html.py` | Offline snapshot gallery: dedupe, relative or bundled images and daisyUI presentation. |
| `doctor.py`, `proto.py`, `commits.py` | Independent repository workflows. |

The CLI resolves a target once and delegates to its native runner.
Linux integration uses a stable runtime image and compiles the selected product
artifacts from frozen inputs with native incremental caches. It verifies the
runtime identity and merged case inventory before finalizing its report.
`--parallel N` creates separate owned containers and exports, with a bounded
cleanup independent of the execution deadline. See the
[integration implementation](../../tests/integration/README.md).

## Maintaining the tool

```bash
./repo fmt repo
./repo check repo
./repo test repo --coverage
```

Read [commit rules](../../docs/commits.md) before committing. Git hooks invoke
`repo.commits` internally; their installation instructions live in that guide.
