# iOS loopback stack

A disposable, loopback-only WhaleRein stack for the iOS Simulator Integration
test plan. It starts the real software on one macOS host and prints a JSON
contract that an XCTest can read.

```
iOS Simulator / XCTest
  │  pair invitation, plaintext HTTP + WebSocket over 127.0.0.1
  ▼
WhaleRein Access (Go, built from this worktree) ── node-local SQLite file
  │  in-process /v1/ws transport
  ▼
Rust relay Host → DSH App Server → pinned DSH with a local model fixture
```

- Access is the stock server from `services/access/cmd/server`. It is built from the
  current worktree on every fresh `up`. Access itself has no SecretStore
  abstraction; the file SecretStore in the contract belongs to the repository
  CLI. The iOS app continues to use its Keychain-backed SecretStore.
- Access uses an SQLite file in the run directory. A fresh `up` creates it,
  an idempotent `up` reuses it, and successful `down` removes the run directory.
- Access serves the WebSocket transport itself at `/v1/ws`, so the stack runs no
  external relay and needs no Docker image for one. Docker is only consulted to
  remove containers left by older runs.
- The Rust Host runs the repository `relay_host` example and discovers the shipped
  App Server in a private DSH profile. The stack installs the pinned DSH tools,
  then uses the Host's local owner mailbox for fixture invitations and pairing
  decisions. The simulator continues to see the Host's public session ID.
- Ports are chosen from free loopback ports at `up`; they are stable for the
  lifetime of the run and appear in the contract.

The stack is macOS-only in practice because it runs native Node/Go processes.
It does not provide TLS, a physical-device path, or a production deployment.

## Quick start

Run from the repository root:

```bash
cargo build -p whalerein-cli          # the client used for end-to-end checks
python3 tools/ios-stack/ios_stack.py up
python3 tools/ios-stack/ios_stack.py status --json
python3 tools/ios-stack/ios_stack.py invitation --refresh
python3 tools/ios-stack/ios_stack.py seed-event stream
python3 tools/ios-stack/ios_stack.py down

# Equivalent without relying on the active virtual environment:
uv run --no-project tools/ios-stack/ios_stack.py up
```

The tool uses only the Python standard library, so system `python3` works too.

## Validation

`validate.py` starts a fresh stack, pairs the repository CLI through the real
Access, Rust Host and DSH App Server path. It exercises history reads,
idle/steer/queue sends, approval resolution, interruption, Access/transport recovery
and verified teardown. It writes
redacted evidence under `.local-docs/acceptance/add-ios-client/`:

```bash
cargo build -p whalerein-cli
python3 tools/ios-stack/validate.py
```

The report is `ios-stack-validation.md`. The companion
`ios-stack-cli-output.log` records allowlisted outcomes for the commands.

`up` prints the JSON contract on stdout and progress on stderr. It is
idempotent: while the stack is healthy it prints the existing contract again.
Use `up --fresh` to replace a running stack. `down` stops the processes,
removes the two labelled legacy containers (`-pg`, `-mqtt`) for this worktree
when their recorded run identity matches, verifies the result, and removes
`.data/ios-stack/current`.

The stack emits the file path for a selected Standalone CLI instance.

```bash
STATE=.data/ios-stack/current/state.json
CLIENT_CONFIG="$(jq -r .cli.config "$STATE")"
python3 tools/ios-stack/ios_stack.py invitation --refresh \
  | target/debug/whalerein --config "$CLIENT_CONFIG" --yes host connect --invite-stdin
target/debug/whalerein --config "$CLIENT_CONFIG" --json host list
target/debug/whalerein --config "$CLIENT_CONFIG" --json session list
```

## State contract

All runtime state is under `.data/ios-stack/`, which is Git-ignored. The
supervisor control socket alone lives in the user temp directory; see below.

| Path | Contents |
|---|---|
| `current/state.json` | JSON contract, mode 0600 |
| `current/contract.env` | Same values as shell variables, mode 0600 |
| `current/invitation.txt` | Current invitation URI, mode 0600 |
| `current/secrets/` | Access, Host and control secrets, mode 0600 |
| `current/access.yaml` | Generated per-run Access configuration, including the `ws` listener |
| `current/logs` (`supervisor.log`, `access.log`, `dsh.log`, `plugin.log`) | Diagnostics, mode 0600; no secrets or payload contents |
| `current/client.toml`, `current/client/` | Selected CLI config and private instance data |
| `current/run.marker` | `teardown_marker` file; gone after a verified `down` |

The supervisor control socket is
`<user temp directory>/whalerein-ios-<uid>-<sha256(resolved state directory)[:12]>.sock`,
mode 0600. `up`, socket clients, `down`, and crash cleanup derive the same
path from the resolved state directory, so they agree before `state.json`
exists. It is unlinked on start, clean exit, and cleanup. Keeping it outside
the state directory avoids the macOS 104-byte `AF_UNIX` path limit in long
worktrees. If the derived path still exceeds 103 bytes, `up` fails fast with
`control_socket_path_too_long` instead of waiting for readiness.

`state.json` fields used by tests:

| Field | Meaning |
|---|---|
| `schema` | `whalerein/ios-stack/v1` |
| `ready` | Proven readiness when the contract was written: owned processes alive, public WebSocket listener open and the Host relay registered (see [Readiness](#readiness)) |
| `host_online` | Access reports this run's Host WebSocket relay registered when the contract was written |
| `access_url`, `ws_url` | Loopback HTTP and WebSocket endpoints |
| `invitation_uri` | Current pairing invitation (one-time token) |
| `invitation_expires_at_unix_ms` | Invitation expiry |
| `host_id`, `session_id` | Fixture Host and pre-existing session |
| `expected_transcript` | Ordered text of the seeded history (`fixture output` twice) |
| `expected_transcript_detail` | Same entries with `role` and `source` |
| `expected_message_count` | Initial committed message count |
| `stream_expectation` | Preview `x`, final `xy`, stream id `fixture-attempt` |
| `control_url`, `control_token` | Loopback fixture-control HTTP API for XCTest |
| `teardown_marker` | Run identity; also available as `current/run.marker` |
| `cleanup_command` | Absolute `down` command |
| `cli.data_dir`, `cli.secret_backend` | Ready CLI profile |
| `containers`, `ports` | Owned containers (normally none) and allocated ports |
| `known_limitations` | Machine-readable limitation list |

### Readiness

`ready` is proven end-to-end readiness, not process liveness: the owned Access,
DSH and Host processes are alive, the public WebSocket listener is open, and the
loopback admin listener (`GET /v1/standalone/hosts`) reports this run's Host
relay registered with the Access WebSocket registry. `host_online` carries that
last probe separately so a consumer can tell a live-but-offline stack from a
dead one. `status --json` evaluates both fields live; its exit status is `0`
only when `ready` is true.

`restart access` returns as soon as the replacement Access listener and admin
plane are up. It never reports the previous run's readiness: `ready` and
`host_online` are false until the Host relay reconnects with its bounded
backoff, so poll `status --json` (or the control socket `ping`) instead of
assuming `restart` waits. A restart also rewrites `state.json` with the same
proven fields, so a contract read after the restart cannot show a stale
`ready: true`. The `up` command and its idempotent reuse path likewise require
the relay to be online.

`contract.env` exports:

```
WHALEREIN_IOS_STACK_STATE
WHALEREIN_IOS_STACK_ACCESS_URL
WHALEREIN_IOS_STACK_WS_URL
WHALEREIN_IOS_STACK_INVITATION_URI
WHALEREIN_IOS_STACK_CONTROL_URL
WHALEREIN_IOS_STACK_CONTROL_TOKEN
WHALEREIN_IOS_STACK_HOST_ID
WHALEREIN_IOS_STACK_SESSION_ID
WHALEREIN_IOS_STACK_TEARDOWN_MARKER
WHALEREIN_IOS_STACK_STATE_DIR
```

The invitation and control token are credentials. Do not print them in test
logs, paste them into bug reports, or commit the state directory. The state
files are mode 0600; keep the directory user-owned.

## Commands

| Command | Behavior |
|---|---|
| `up [--fresh] [--env] [--timeout S]` | Build Access, start Access/fixture, seed history, mint an invitation, write the contract. Prints JSON by default or the shell env contract with `--env`. Bounded waits; a failure prints a code and cleans up containers/processes it started. |
| `status [--json]` | Proven readiness (process/container/fixture plus the Host relay registration; see [Readiness](#readiness)). Exit 1 when not ready. Never prints the invitation or tokens. |
| `invitation [--json] [--refresh]` | Print the current invitation, or mint a fresh one that the Host is online for. |
| `seed-event KIND` | Drive the native DSH fixture: `output` appends a committed message, `stream` emits preview `x`, holds `WHALEREIN_IOS_STACK_PREVIEW_PAUSE_MS` (default 600 ms), then commits `xy`, `preview` emits the preview `x` only, `final` commits `xy`, `approval` creates a pending approval and marks the session running, `running`/`idle` change runtime state. |
| `restart access\|ws` | Restart Access (alias `ws`: the transport runs inside Access) and report the proven state without waiting for the Host reconnection, so poll `status` until ready. |
| `down` | Send supervisor shutdown, bound-wait, remove only the labelled legacy containers whose run identity matches the recorded run, verify no owned processes/containers remain, then remove `current/`. Exit 1 and keep evidence if verification fails. |

All commands accept `--state <state.json|run-dir>` after the subcommand. The
default is `.data/ios-stack/current`.

Every readiness wait is bounded: 60 s for Access health/readiness, 90 s for the
Access WebSocket listener, 45 s for the Host plugin, 30 s for Host relay
registration, and 300 s for a full `up` by default. Timeouts fail with an
explicit code instead of hanging.

## Pairing and operating a session

The fixture exposes one existing session with two committed assistant messages.
A test normally:

1. Reads the contract.
2. Calls `invitation --refresh` (the previous invitation may already be used).
3. Pairs through the app/Core with the invitation and confirms the Host
   fingerprint.
4. Lists Hosts and Sessions, then syncs the initial history and compares it to
   `expected_transcript`.
5. Drives the fixture for the scenario, performs App operations, and checks the
   resulting cache, approvals, and runtime state.

Invitations are single-use and expire after 30 minutes. The contract's
invitation is fresh at `up`, but a test that runs after another pairing must
request a new one.

The fixture session is `idle` with history after `up`. `seed-event approval`
sets it running and creates a pending approval. `seed-event stream` emits a
provisional preview followed by a committed `xy` message. `seed-event output`
appends another committed `fixture output` message. `seed-event running` lets a
test exercise steer/queue delivery; `seed-event idle` clears runtime state.

The CLI validates the same path:

```bash
whalerein session send "$SESSION" --detach --delivery start-if-idle "..."  # idle
whalerein session send "$SESSION" --detach --delivery steer "..."          # running
whalerein session send "$SESSION" --detach --delivery enqueue-after-run "..."
whalerein session approval list "$SESSION"
whalerein session approval approve ID --digest HEX --version N
whalerein session interrupt "$SESSION"
```

`start-if-idle` is a sampled check, not an atomic operation; while the fixture
is running it can return `conflict`. Use steer or enqueue-after-run there.

## XCTest Integration plan

### Environment

The contract is a host-side file, so use it in two places:

- Host-side scripts (Xcode pre/post actions, a wrapper around `xcodebuild`) read
  `WHALEREIN_IOS_STACK_STATE=/abs/path/to/repo/.data/ios-stack/current/state.json`
  and `contract.env`.
- The Simulator test runner receives the values it needs as environment
  variables injected by the test plan or a generated `.xctestrun`/wrapper:

```
WHALEREIN_IOS_STACK_ACCESS_URL=http://127.0.0.1:<access-port>
WHALEREIN_IOS_STACK_WS_URL=ws://127.0.0.1:<ws-port>/v1/ws
WHALEREIN_IOS_STACK_INVITATION_URI=<fresh invitation>
WHALEREIN_IOS_STACK_HOST_ID=<host-id>
WHALEREIN_IOS_STACK_SESSION_ID=<session-id>
WHALEREIN_IOS_STACK_CONTROL_URL=http://127.0.0.1:<control-port>
WHALEREIN_IOS_STACK_CONTROL_TOKEN=<control-token>
```

`WHALEREIN_IOS_STACK_STATE` is for the host side, not for a direct
`Data(contentsOf:)` read from the Simulator: the Simulator process is sandboxed
and must not be assumed to read arbitrary `/Users/...` host paths. Use a
host-side wrapper that reads the contract and exports/injects these variables
(for example by generating an `.xctestrun` from `xcodebuild
build-for-testing` and setting each test target's `EnvironmentVariables`).
The control URL and token change on every fresh run and must be injected, not
hard-coded in the test plan.

In the test code, read them from the process environment:

```swift
let environment = ProcessInfo.processInfo.environment
guard let controlURL = environment["WHALEREIN_IOS_STACK_CONTROL_URL"],
      let controlToken = environment["WHALEREIN_IOS_STACK_CONTROL_TOKEN"],
      let sessionID = environment["WHALEREIN_IOS_STACK_SESSION_ID"] else {
    throw XCTSkip("start tools/ios-stack and inject the contract")
}
```

If the App under test needs the invitation or session identifiers, pass them
through `XCUIApplication().launchEnvironment` as well; do not hard-code a
one-time invitation.

### Lifecycle

Use an Xcode scheme pre-action / test-plan setup script (or a wrapper around
`xcodebuild test`) to start the stack, and a post-action to stop it:

```bash
#!/bin/sh
set -eu
ROOT="$(git -C "$SRCROOT" rev-parse --show-toplevel)"
python3 "$ROOT/tools/ios-stack/ios_stack.py" up --fresh
```

Post-action:

```bash
#!/bin/sh
set -eu
ROOT="$(git -C "$SRCROOT" rev-parse --show-toplevel)"
python3 "$ROOT/tools/ios-stack/ios_stack.py" down || true
```

`up` prints the contract to stdout. The pre-action cannot inject arbitrary
environment variables into the test process, so also set
`WHALEREIN_IOS_STACK_STATE` statically in the test plan (absolute path) or use a
wrapper that reads the contract and exports the `WHALEREIN_IOS_STACK_*`
variables before invoking `xcodebuild test`.

Tests run on the Simulator share the host network stack. `127.0.0.1` in the
simulator reaches the Mac's loopback services, including the stack's JSON
control API. A physical device does not; see limitations.

### Driving fixture events from XCTest

The host CLI is not callable from the Simulator. Use the loopback control API
with `URLSession` (the test reads the URL and token from its environment):

```swift
func seedEvent(_ kind: String) async throws {
    var request = URLRequest(
        url: URL(string: controlURL + "/v1/seed-event")!
    )
    request.httpMethod = "POST"
    request.setValue("Bearer \(controlToken)", forHTTPHeaderField: "Authorization")
    request.setValue("application/json", forHTTPHeaderField: "Content-Type")
    request.httpBody = try JSONEncoder().encode(["kind": kind])
    let (data, response) = try await URLSession.shared.data(for: request)
    // Decode { "ok": true, "data": ... } or fail the test.
}
```

`GET /v1/status`, `GET /v1/invitation[?refresh=1]`, `POST /v1/seed-event` and
`POST /v1/restart` use the same bearer token. `down` is intentionally not
exposed over HTTP. The control API is bound to `127.0.0.1` only and is meant for
the disposable test stack.

`POST /v1/restart` takes `{"target":"access"}` or `{"target":"ws"}`; both
restart Access, because the WebSocket transport lives in the Access process.
Transport-loss tests therefore stop or kill Access itself and observe the
App's reconnect/terminal behaviour rather than an external relay outage.

For a stream timing test, call `seed-event stream` from the test process, then
observe preview and final events through the App/Core. For approvals, call
`seed-event approval`, list approvals through the App, and resolve with the
digest/version the Host returns.

### ATS and entitlements

Access serves plain HTTP and the plain `ws` transport on loopback. ATS only
governs `URLSession` HTTP loads. Add a local exception to the
App/Test host Info.plist:

```xml
<key>NSAppTransportSecurity</key>
<dict>
  <key>NSAllowsLocalNetworking</key>
  <true/>
</dict>
```

Do not add `NSAllowsArbitraryLoads` for this stack. No iOS network entitlement
is required for outbound connections. Loopback does not need
`NSLocalNetworkUsageDescription` or Bonjour; those apply to local-network
discovery, not `127.0.0.1`. If the App uses a custom socket for the transport, ATS does
not apply, but the plaintext limitation still does.

### Isolation and cleanup

- One stack per test run. Use `up --fresh`; do not start two stacks (container
  names and the default state directory are fixed).
- Mint a fresh invitation per pairing test with `invitation --refresh`.
- Tests that share the one fixture session must run serially, or they must
  expect each other's messages in history. The stack does not create a session
  per test.
- Restart tests use `restart access` / `restart ws`; pairing credentials
  survive in Access SQLite and the Host state directory.
- Cleanup is verified: `down` exits nonzero and keeps `current/` if a container
  or owned process remains. It never removes unrelated Docker containers or
  images. A labelled legacy container with no matching recorded run identity is
  refused rather than guessed.
- Cleanup also unlinks the derived temp control socket for the state directory,
  including after a crash or an interrupted `up`.
- `down` is safe to call repeatedly and after a crash (it falls back to the
  recorded state and command-line markers).

## Security notes

- Secrets are generated per run, stored under `current/secrets/` with mode 0600,
  and passed to child processes through their environment (not argv/logs).
- `state.json`, `contract.env`, and `invitation.txt` are 0600. Generated files
  are replaced atomically from a unique private temporary in the target
  directory; a failed write or replace removes the temporary instead of leaving
  secrets behind.
- Logs, the stack lock and secret files are opened with `O_NOFOLLOW` and private
  modes; a symlink planted at a predicted log, lock or secret path is refused
  (`log_unsafe`, `lock_unsafe`, `secret_unsafe`) instead of followed.
- Logs contain readiness events and error codes, never invitation tokens,
  device tokens, message text, or control tokens.
- The loopback control endpoint uses a bearer token and must not be exposed
  beyond loopback.

## Known limitations

- Plain HTTP and plain WebSocket on loopback only. There is no self-signed TLS
  option in this tool; production TLS behavior remains a separate release concern.
- Docker is not required. A reachable Docker engine is only used to clean up
  labelled containers left by older runs.
- Access is built from the current worktree, including uncommitted changes. The
  tool does not build the repo CLI; build `whalerein-cli` separately.
- DSH runs a disposable profile with a deterministic local model and fixture
  inputs. External model providers and production deployment are outside this stack.
- One active stack at a time; container names and `.data/ios-stack/current` are
  fixed.
- No physical-device path: a device's `127.0.0.1` is itself, not this host.
- No multi-Host, external-account, or production deployment validation.
- The control API exposes fixture state changes, not arbitrary DSH operations.
- Tests that expect exact history must account for messages produced by earlier
  sends; `expected_transcript` describes the initial seeded history.

## Troubleshooting

- `status --json` reports proven process/container/fixture/relay readiness and no secrets.
- `control_socket_path_too_long` means the user temp directory plus the derived
  socket filename exceeds the macOS `AF_UNIX` limit; set `TMPDIR` to a shorter
  directory before starting the stack.
- `current/supervisor.log` has bounded readiness and cleanup events;
  `access.log`, `plugin.log`, and `dsh.log` have component diagnostics.
- `up` failure codes include `access_failed`, `startup_failed`,
  `invitation_failed`, and `timeout`; a refused private log, secret or lock
  path reports `log_unsafe`, `secret_unsafe` or `lock_unsafe`. The stack cleans
  up what it started before returning.
- If a run is interrupted, `down` uses the recorded state and command markers.
  Legacy `-pg`/`-mqtt` containers are removed only when their
  `com.whalerein.ios-stack.run` label matches the recorded run identity. If both
  `state.json` and `run.marker` are gone, `down` cannot prove which run owns a
  labelled container: it refuses that container (`container_conflict`), reports
  it under `remaining`, writes `last-down.json`, and exits 1 (keeping
  `current/` if present). Remove such a container manually only after confirming
  its `com.whalerein.ios-stack.worktree` label matches this worktree.
