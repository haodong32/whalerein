# Linux integration tests

The repository runner builds selected product artifacts with pinned Linux tools
and runs each pytest shard in a disposable Docker container. Product processes and
fixtures share its loopback network. The container receives no Docker socket
and publishes no host ports. Use a native Linux host with uv and Docker BuildKit.
See the [testing policy](../../docs/testing.md).

## Run

Select the smallest target that exercises the changed behavior. Use
[staged validation](../../docs/testing.md#choose-checks-for-a-change) when
expanding scope or repeating a run.

```bash
./repo test protocol-vectors --only observation_artifact
./repo test storage --parallel 2
./repo test chain --only test_send
./repo test native-dsh --only test_native_adapter_creation_concurrency_and_restart
./repo test protocol
./repo test protocol-vectors --list
./repo test integration --integration-timeout 10800
```

The [Linux target catalog](../../tools/repo/src/repo/integration_targets.py)
assigns every test module to one leaf and defines the product artifacts it needs.
Pytest receives only the selected collection paths. `protocol` selects
`protocol-vectors`, which runs without starting product services. Access HTTP
contract checks run with `./repo test access`.
`integration` covers every leaf. A case filter applies within a specific leaf
after collection. An unmatched filter stops before product services start.

For a branch migration, dispatch the repository's Integration workflow with
a leaf and a nonempty `only` case ID substring. This runs the selected case
on the native Linux runner at the dispatch revision and keeps its report as
an artifact. Complete manual runs still require a main-ancestor revision and
produce the full-suite verification record.

The storage target compiles tagged Go test binaries and publishes the native
case inventories and authored descriptions before importing its Python module.
Tests already present in the unit binaries are excluded from the inventory.
The transport target builds tagged Go broker tests for WebSocket packet boundaries,
receiver budgets, staged messages, and delivery classes. The Rust Hub fixture
runs the CLI identity flow against Access and also exercises the Host request
router against retired epochs and invalid object responses. The identity case
uses node-local SQLite and the fixture owner approves pairing through the same
Hub API as the application owner.

## Isolation and fixtures

PostgreSQL is acquired once per run for cases that need it. Each DSH-backed
chain case owns a node-local Access SQLite database, Rust Host state, an isolated
CLI keyring and a pinned DSH App Server profile. One warm
Access WebSocket transport line is shared per container by default; transport cases temporarily
stop it and own a case-scoped broker. Cases that connect a Host or Device also
start the deferred CONNECT policy callback for those principals. Access's service account authenticates
locally against the plugin password file, so its startup never waits on its own
HTTP callback. No case depends on a preceding case's pairing, session, or topic
namespace.
Local runs default to one container. CI runs the full suite with two containers.
`--parallel N` starts N independent containers with deterministic
`--shard INDEX/COUNT` hash partitions. PostgreSQL, ports,
processes and schemas stay container-local, so per-case isolation is unchanged
and sharding excludes no case from the selected suite. With the default shared
broker, each shard container starts and reuses its own warm broker.

A warm broker is shared by default for local/CI speed:

```bash
./repo test chain
WHALEREIN_INTEGRATION_SHARED_BROKER=0 ./repo test chain  # per-case broker
```

It starts one Access WebSocket transport broker per container and reuses it across cases. WebSocket
clients use clean-start sessions and publications are non-retained, so no case
inherits subscriptions or retained state; the transport cases stop the warm
broker and start their case-scoped broker per case. Use the `=0` opt-out while
investigating broker-state isolation.

Access authenticates locally against the plugin password file and uses a
case-unique host/client-id namespace, so a shared broker does not couple Access
startup to its own HTTP callback and cannot reuse another case's session. A
broker that exits between cases is restarted by the fixture supervisor; its
plugin state and data directory live on the container tmpfs.

Chain, transport and native Host cases share `rust_scenario`. It runs
the current Rust Host relay with a real App Server profile, the disposable
model provider, Access on SQLite and the case broker. Owner commands use
case-local files. Tests use the CLI for public session IDs and the App Server
for native session IDs. Transport-only certificate failures can use
`access_scenario` to start Access against an isolated broker.

`rust_paired_device` pairs through the selected CLI/Core and
`rust_session_id` creates a real native session. Each case owns its Rust
Host state, isolated keyring and Access database. The fixture owner approves
only the pending claim for the case's own invitation. Pairing fault cases can
hold the final acknowledgement or discard its reply while preserving the
durable pairing operation.

Fixtures stop their processes on partial setup failures. A missing required
facility fails setup, and readiness waits have explicit deadlines.

## Native DSH and browser journeys

`native-dsh` uses the Linux runner and pins DSH to `0.2.2-rc.1`. Use
`--only` to select an individual case. `--list` collects cases without starting
DSH, Chromium, PostgreSQL or the broker.

The creation and restart case installs the shipped
[`@whalerein/dsh-app-server`](../../host/plugins/dsh-app-server/README.md)
bundle into a disposable Web profile. It checks that two local clients racing
to create the same preferred session receive one native identity, and that a
cold DSH restart keeps both the session identity and the profile identity.
The model cases using the same fixture check that selecting a model from an
idle or cold session is accepted without starting a model request.

The browser cases open the real DSH Web profile in headless Linux Chromium.
They cover the local and remote approval race, including revocation of a
pending browser request after the remote decision. Hub settings cases run
the current Hub frontend with its test command bridge. The bridge tests
cover rendering, keyboard interaction, and which commands the page issues.
The paired native cases verify the Rust Host grant and DSH session separately.

Native logs and launch credentials remain private to the disposable case.
Browser automation exports bounded stage codes without traces, screenshots,
raw browser errors, model requests, or launch URLs. The container starts no
external model or network service during a case.

Benchmarks and the iOS stack still use separate simulator controls. Those
fixtures are independent of the native DSH case collection.

## Inline/reference relay

The `transport` leaf includes the epoch-6 relay, query-lane and live-class
cases. `test_relay_transport.py` exercises Access packet sizing, staged
references, asymmetric hop budgets, and QoS behavior through Access WebSocket transport. Its
Rust Host cases verify retired-epoch rejection and invalid payload references
at the request router. The CLI identity flow uses the Rust Host across the
broker and checks reference delivery through Access. Access unit tests cover
the HTTP version and representation checks. `test_relay_authorization.py` adds
the Broker-level reserved-property rule (a Device-supplied
`whalerein-connection` is denied while the same query without it is accepted)
and the directed-reply target rule (a reply targeted at a replaced same-ID
connection is dropped while the current target is delivered). In the `chain`
leaf, `test_relay_chain.py` observes the real broker to prove a preview travels
directly on the Device live topic at QoS 0 with no `whalerein-target` stamp and
that the retired `h/{host}/live` topic stays empty; a committed message is
delivered at QoS 1 over a missing preview; and a disconnected live receiver
does not block a same-Device control send.
Access unit tests exercise ciphertext directory authorization, quota, and
expiry. The Host-to-Access reference and exact-bytes resolution case is
`test_relay_chain.py` in the `chain` leaf. The quota subcase remains explicitly
unsupported until a measurable Receive Maximum is available; it is reported as a
skip, never as a pass.

## Durable command lane

Durable command submission, state reads and heartbeat renewal travel over the
Access WebSocket request lanes (`host/{host}/device/{device}/command|read|heartbeat`
with replies on `receipt|state|heartbeat-ack`). The container image has no
protobuf runtime, so `target/debug/request-lane` (built from
`tests/integration/tools/wsrequestlane`) owns the protobuf encoding and the
pytest helpers in `ws_lane.py` exchange JSON with it. The helper authenticates
with the same device credential the retired HTTP submission used.

## Protocol

`protocol-vectors` covers protocol compatibility checks. Existing fixed fixtures
remain in `tests/fixtures`; their Node/Rust drivers are in `drivers/noise` and
`drivers/protobuf`. Each implementation/vector is a separate pytest case, using
its stable `caseId`. Descriptor and field-contract checks are separate cases.
Current vectors cover Rust/Node consistency; Go protobuf and historical-version
interoperability remain additional coverage work, not claimed existing behavior.

Regenerate intentional protocol changes with `./repo proto` and the relevant
Node driver's `--write` option, review the fixture/schema diff, and rerun the
`protocol` target. Fixed private keys are public fixture data and must never be used
outside tests.

## Parallel shards

`./repo test integration --parallel N` accepts 1–8 (default 1) and cannot
combine with `--list`. One platform image and one set of published artifacts
serve the selected suite. Each shard runs with its own export directory
(`container/0` through `container/N-1`) with `--shard i/N`. Collection applies
the target paths and `--only` first, then partitions the remaining cases by
`CRC32(nodeid) % N`. The union of all shards equals the full selection exactly;
an empty shard is valid when N exceeds the selected case count.

N is a resource tradeoff, not a promise of linear scaling. The acceptance VM is
4 vCPU/8 GB; two to three containers is the recommended range there. Each shard
still starts PostgreSQL, Access WebSocket transport, DSH and browser tooling, so CPU, memory and image
build cache contention can dominate and additional shards may not reduce wall
time. Case durations are uneven, so the slowest shard bounds merged wall time.

## Results

Each container writes `container/<shard>/integration.json`, a version 1 scope
export. The host validates every export and merges them into one integration
scope: tests, errors and checks are combined, duplicate case identities are
rejected, `duration_ms` is the parallel wall time (not a sum), and completeness
is `complete` only when every shard export is valid and complete. A shard that
is missing, invalid or incomplete keeps the merged report incomplete; the run
passes only when every shard exited successfully and reported no errors. Startup and
cleanup failures remain execution errors rather than test cases. Required
skipped cases also fail the integration gate.

For output paths, JSON/HTML schemas, offline rendering and cancellation behavior,
see [report contracts](../../tools/repo/README.md#coverage-and-report-facts).
Runtime credentials, process logs and captured product payloads stay in private
fixture state and are not exported. The report records the expected image identity, case inventory, and verified cleanup.

Tooling regressions run with `./repo test repo`. Separate invocations
own distinct containers and output directories. Release-only behaviors still
require their actual environments; see the testing policy.

## Case descriptions

Before adding a case, confirm it cannot be proven in unit tests or a lighter
leaf; see [test layer placement](../../docs/testing.md#test-layer-placement).

Write the condition and expected outcome in English beside the assertions. Use
`pytest.mark.description` on each parameter when the decision, process, language,
or vector changes. The reporter prefers that parameter description over a shared
docstring, and keeps the technical node ID in Details. Missing/shared descriptions
fail collection. Native Go scenarios use their adjacent source comments; the
builder exports those comments alongside its compiled case inventory.

## Build cache

The default run deadline is 7200 seconds. Use `--integration-timeout` to
set a different deadline. The report retains completed case observations if
execution is interrupted or loses the final session export. The runner gives
owned container cleanup a separate deadline.

The platform images contain pinned Linux tools, stable fixtures, and locked
Node dependencies. The build reads a frozen source tree. A per-worktree build
lock protects the native Go and Cargo caches and stable compiler paths. Compiler
outputs and required native inventories are published into the run directory
and included in its artifact manifest. Each shard mounts the source and artifacts
read-only and keeps mutable runtime state in its own temporary space.

The launcher uses BuildKit directly and reuses local Docker image tags
identified by the platform context's literal file allowlist, target and CPU
architecture. It verifies the input label and records the loaded image ID.
Changes to product and test source do not change platform tags. Update
`Dockerfile.dockerignore` when the platform requires a new input file.

Inspect disk use with `docker system df`
and `docker buildx du`. The launcher does not prune user images, containers,
or caches.
