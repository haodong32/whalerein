# DSH app server

`@whalerein/dsh-app-server` is a Cordis plugin that exposes one DSH profile to
local clients over the [WhaleRein App Server Protocol
v1](../../../docs/specs/app-server-protocol-v1.md). It listens on an owner-only
local endpoint, speaks newline-delimited JSON-RPC 2.0, and emits already
normalized conversation records: native DSH event names, payload JSON, sequence
arithmetic and display heuristics never cross the socket.

The generic machinery — transport, framing, runtime directory, handshake shape,
write fencing, `client_request_id` dedupe, watch backpressure, bulk staging and
approval arbitration — comes from
[`@whalerein/app-server-kit`](../app-server-kit/README.md). This package keeps
only what is genuinely DSH-specific: native service bindings, version detection,
the DSH `ProductSpec`, and the projector/history normalization.

- DSH **0.2.2-rc.1** or later (`engines.dsh`).
- Node.js **>= 20** (`engines.node`), using only stable `node:*` APIs. DSH ships
  the runtime it runs its plugins with; the package does not pin a newer Node.
- One plugin process serves one profile and one `incarnation_id`. It accepts up
  to 32 simultaneous connections, frames are limited to 8 MiB before the
  newline, and string request IDs to 256 UTF-8 bytes. Connection, queue, watch,
  wait, attachment and transfer caps are the protocol defaults.

See the [RFC](../../../docs/specs/app-server-protocol-v1.md) for the normative
wire contract, the [architecture note](../../../docs/architecture/dsh-plugin.md)
for how the plugin and Host adapter divide work, and [native service
bindings](NATIVE-SERVICES.md) for the verified DSH service signatures.

## Source layout

| Path | Responsibility |
| --- | --- |
| `index.js` | Cordis entry (`apply`), identity start-up, kit transport/arbiter/dedupe wiring, capability assembly. |
| `src/product.js` | The DSH `ProductSpec`: product keys, runtime directory names and legacy dirs, watch channels, known/fenced/idempotent/bulk method sets, error extensions, pipe base/executable. |
| `src/identity.js` | Native DSH version detection, minimum-version gate, profile identity fields. |
| `src/sessions.js` | Core method handlers: inventory, create/fork, history paging (including forward repair), state/wait, send/cancel, model catalog/read/select, queue, `session.message_reply`. |
| `src/projector.js` | Native `session/event` and `agent/assistant-stream` frames to RFC v1 `Message`, `live.*`, `history.*` and `run_phase` records; reply evidence. |
| `src/history.js` | Turn folding, projected backward cursors (`dsh-projected:<head>:<before>:<emitted>`), page byte budget and cursor replay removal. Forward continuations are source-owned too (see History below). |
| `src/tool-summary.js` | Bounded, privacy-safe tool call summaries and display text. |
| `src/session-watches.js` | Per-client watch bridge: native `follow` iterator to projector notifications, gap/reset handling. |
| `src/activity-watches.js` | Connection-wide `session.activity` watch (turn boundaries, question inventory changes). |
| `src/questions.js` | Question inventory, admission normalization, `question.content` chunks, answer/cancel/abort. |
| `src/attachments.js` | Chunked `attachment.open/pull/close` over native stored attachments. |
| `src/commands.js` | Session-addressed composer catalog (`commands.list`) over the native command registry and skill catalog, plus native command-line dispatch. |
| `src/lifecycle.js` | Correlates an Agent created during `session.create`/`session.fork` with workspace-attach failures. |
| `src/preview-trace.js` | Optional preview latency tracing hook. |
| `src/session-values.js`, `src/session-origin.js`, `src/constants.js` | Small DSH-only value helpers, top-level origin filter, DSH method sets and version constants. |

The Rust `events.rs` projection no longer exists: its rules live in
`src/projector.js` and `src/history.js`, so this plugin is the single owner of
the DSH projection.

## Wire surface

The plugin implements the RFC v1 core surface and advertises each optional
method only when the native services bound to the Cordis context provide it.
Capabilities are method names plus `rpc.bulk`; DSH also emits the coarse group
tokens (`session`, `model`, `queue`, `question`, `attachment`, `approval`) when
a group has methods, the finer capability tokens `session.wait_ids`,
`session.history_forward`, `session.history_before_seq`,
`question.answer_admission` and `question.list_stamp`, the `session.send`
content-part tokens `session.send.remote_ref` and (only with the native upload
store) `session.send.staged_file`, and the method-name capabilities
`session.message_reply`, `question.content` and `commands.list` when those
methods are bound. Clients must ignore tokens they do not know.

`initialize` returns the mandatory RFC v1 identity (`product:"dsh"`,
`display_name:"DSH"`, `projection:"whalerein/app-server/v1"`, durable
`profile_id`, per-process `incarnation_id`, canonical `profile_dir`/`home_dir`)
plus `product_version`/`dsh_version` for the detected DSH runtime and the five
`features` booleans. Start-up fails closed when the detected DSH runtime is
older than the package's minimum (`0.2.2-rc.1`).

Notifications are the RFC v1 set only: `history.batch`, `history.reset`,
`live.started`, `live.delta`, `live.reset`, `live.ended`, `run_phase`,
`session.gap`, `session.activity`, `questions.changed` and `approval.changed`
(plus the reserved connection-scope methods, which DSH does not emit).
`questions.changed` is the current name; the retired `question.changed` and
`session.event` notifications are not emitted.

Behavior that is easy to get wrong:

- **Fencing.** Every fenced method requires `expected_incarnation_id`; the
  transport rejects a missing fence with `-32602` and a stale one with `-32010`
  before the handler runs.
- **Idempotent delivery.** `session.send` honors `client_request_id` (10 minute
  TTL, bounded cache): a replay returns the cached `accepted` receipt with
  `"replayed": true`, a reused ID with a different payload is `-32005`, and
  `unknown` outcomes are never cached.
- **History.** Pages are bounded to 500 messages and the 8 MiB frame budget;
  cursors are opaque and projected pages pin a cut. The adapter-only
  `max_bytes` parameter trims a backward page (absent/0 means no byte trim) and
  is not a client capability. Projected content is bounded per message so an
  accepted prompt stays representable: each user/assistant `text` fallback is
  bounded and shares a 2 MiB serialized content budget with its `blocks` (per
  text block 128 KiB; once content no longer fits, blocks stop being added and
  an explicit truncation notice is appended), while queue snapshots stay
  complete. A folded assistant turn is bounded to a 2 MiB serialized aggregate:
  for an oversized turn the oldest `tool_activity.result` texts are compacted
  first, then older content blocks and the duplicate `text` fallback from the
  front (keeping the final answer tail), preserving the newest tool activity
  and final answer; an `omission` notice summarizes what was omitted. Normal
  dense turns below that budget are unchanged. A page that cannot be
  represented (for example several maximal messages in an untrimmed page, or a
  turn beyond the bounded raw-event chase) is still `-32015`; a read that
  cannot advance is `-32012`. Forward repair (`after_seq` /
  `cursor:"history-start"`) pages over **projected messages**, not raw event
  positions: every incomplete page advances, an empty or fully folded tail
  completes without a self-cursor, and at most `limit` messages are returned.
  At a multi-message event (for example two retry-cancelled notices projected
  at one native seq) the page may split the notices and continue with the
  source-owned opaque cursor `dsh-forward:<head>:<seq>:<cumulative-already-emitted>`
  (the emitted count accumulates across every page of that event);
  plain event boundaries keep the `seq:<n>` continuation.
- **Wait state.** `session.wait_state` and the `state` inside `session.wait`
  report `{active,running,queue_available,pending_input}` and include the
  approvals/questions this plugin brokers, not just native pending input —
  including an answerable durable `continued` question while the agent is
  idle. `session.wait` normalizes `reason` to `input-required` whenever the
  returned `pending_input` is non-empty, even if the native wait reported
  `idle` or `timeout`; otherwise `idle`/`timeout` are preserved.
- **Reply evidence.** `session.message_reply` reports `committed`, `pending`,
  `uncertain` or `input_required`. It pages back past the newest event window
  until the exact submitted prompt is observed (or history ends), then walks
  the stream chronologically from that page; a short session still reads one
  page, and the scan is bounded at 512 pages (102,400 events) as a fail-closed
  safety valve that reports `uncertain` if exhausted. `pending` means the
  submission was observed and is not committed yet in a running session, or
  that its exact `rpcId` is still admitted in the native queue snapshot
  (queued for the next turn or steered into the next step, matching the
  durable `agent/inbox/spliced` admission) before DSH appends the durable
  `user/message`. A queued/steered submission waiting on native or
  broker-owned approval/question input is `input_required`. An id the source
  never observed, a queue occurrence that was withdrawn without a durable
  claim, an already-claimed submission in a stopped session, or an incomplete
  scan without matching queued admission evidence is `uncertain`, never
  `pending`. Its `projection_id` is the source projection
  `whalerein/dsh/v1` (the handshake/history projection stays
  `whalerein/app-server/v1`), and a committed `source_locator` looks like
  `dsh:seq:<n>`.
- **Delivery identity.** A committed user message carries `delivery_id` equal
  to its `message_id`, which is the submission identity `session.send` returns.
- **Bulk.** When `rpc.bulk` is advertised, `session.state`, `session.send`,
  `queue.read` and `queue.update` are the only bulk-eligible methods.
- **Composer catalog.** `commands.list` returns the real Session composition:
  host commands from `ctx.commands` plus user-invocable skills from
  `ctx.sessionSkillCatalog`. A command with no declared input is `instant`; a
  text-only `/name` line that resolves through the command registry is
  dispatched natively (`commands.execute`) instead of being sent to the model,
  and a native command error is a definite `invalid_params`. The method is not
  bound (and not advertised) when the profile exposes neither registry.
- **Host content parts.** `session.send` accepts the capability-gated
  `remote_ref` (forwarded as the documented `@path` mention text) and
  `staged_file` (re-staged through `ctx.fileUploads.uploadStream` and forwarded
  as a native file receipt) parts; a missing native store or an invalid Host
  path is `invalid_params` rather than a dropped part.

## Discovery and runtime directories

The plugin and the Hub adapter resolve the runtime directory independently from
the same inputs (they are separate processes):

1. `WHALEREIN_APP_SERVER_RUN_DIR` — generic override, used as-is after
   resolution to an absolute path.
2. `DSH_APP_SERVER_RUN_DIR` — DSH compatibility override (the integration
   harness uses it), same semantics.
3. Platform default, with the `dsh` segment appended:
   - macOS: `~/.whalerein-as/dsh/` (endpoint name stays under the 104-byte
     socket path limit)
   - Linux: `${XDG_RUNTIME_DIR:-$HOME/.cache}/whalerein-as/dsh/` (no leading dot)
   - Windows: `%LOCALAPPDATA%\whalerein-app-server\run\dsh\`

On macOS and Linux the directory must be a real directory owned by the running
user with mode `0700`; each socket is `0600` and named
`<profileHash8>-<incarnation8>.sock`. On Windows each instance publishes an
`<endpointId>.pipe` pointer file whose content is the full named-pipe path; the
pointer, the pipe and the directory are restricted to the running user's SID.
The former `~/.dsh-as`, `${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as` and
`%LOCALAPPDATA%\dsh-app-server\run` directories are discovered by the Hub
adapter only, so an endpoint published by an older DSH plugin version that still
speaks this protocol stays attachable during the transition; this plugin never
binds there.

## Configuration

The plugin reads its configuration from the DSH profile's Cordis bundle
(`cordis.patch.yml` inserts it with `config: {}`). Supported keys:

| Key | Default | Meaning |
| --- | --- | --- |
| `approvalMode` | `claim` | `claim` races local decisions against subscribed clients; `delegate` leaves approvals entirely to the local DSH UI and omits the approval RPCs. |
| `approvalTtlMs` | `300000` | Decision window for a claimed approval. |
| `pendingQueueEnabled` | `true` | `false` omits queue listing/mutation RPCs without changing native queue behavior. |
| `listen` | unset | `tcp://127.0.0.1:<port>` selects loopback TCP; the bearer token is written to an owner-only `.token` file in the runtime directory and passed as `initialize.auth_token`. |
| `limits` | kit defaults | Transport limit overrides passed to the kit (connection, queue, frame and request-ID bounds). |

## Install and packaging

Install the package into a profile with the DSH plugin manager (or the Hub's
install/repair action) and start that profile:

```sh
dsh plugin --profile <profile> add @whalerein/dsh-app-server
```

The package imports `@whalerein/app-server-kit` at runtime, so the kit must be
present next to it in `node_modules`:

- Package dependency: `"@whalerein/app-server-kit": "0.1.0"` in
  `package.json`. Publish the kit **before** this package; both are published
  from the same repository and the plugin pins the kit version exactly.
- Source checkout / tests: the pnpm workspace links the kit, so
  `node_modules/@whalerein/app-server-kit` is a symlink to
  `host/plugins/app-server-kit`.
- Installed bundle: a profile added through the DSH plugin manager resolves
  dependencies only from `node_modules`, so the Hub installer stages
  `@whalerein/app-server-kit` (`package.json`, `index.js`, `src/**`) into the
  prepared bundle at `node_modules/@whalerein/app-server-kit` from the bundled
  copy. `host/desktop/tauri.conf.json` maps
  `host/plugins/app-server-kit` to `dsh-app-server/node_modules/@whalerein/app-server-kit`
  in the Tauri resources. Do not drop those files from a distributed bundle.

## Windows

The Windows path is unchanged: a native helper owns the public named pipe with
an Owner-only DACL and relays byte streams to the plugin. Read the `*.pipe`
pointer files and open the named pipe they name; clients verify the directory,
pointer and pipe ACLs before sending requests.

The helper is built from the repository with
`cargo build --locked --release -p dsh-app-server-pipe` and copied to
`bin/win32-x64/dsh-app-server-pipe.exe` or
`bin/win32-arm64/dsh-app-server-pipe.exe`, matching the build architecture.
The `DSH App Server Windows` workflow builds and tests both architectures,
assembles one npm archive containing both executables, and verifies their PE
machine types via `npm run pack:release`. The Windows Tauri bundle additionally
ships `host/plugins/dsh-app-server/bin` as `dsh-app-server/bin`.

## Development

```sh
npm test        # node --test with the coverage gate
npm run lint    # syntax-check index.js, src, test and scripts
```

See the [App Server kit README](../app-server-kit/README.md) for the shared
transport and protocol invariants.
