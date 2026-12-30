# OpenCode app server

[Overview](../../../docs/README.md) ·
[RFC v1](../../../docs/specs/app-server-protocol-v1.md) ·
[Architecture](../../../docs/architecture/opencode-plugin.md) ·
[App Server kit](../app-server-kit/README.md) ·
[DSH plugin](../dsh-app-server/README.md)

`@whalerein/opencode-app-server` is a native [OpenCode](https://opencode.ai)
plugin that exposes one OpenCode **directory instance** to local clients over
the [WhaleRein App Server Protocol
v1](../../../docs/specs/app-server-protocol-v1.md). It is a zero-runtime-
dependency plugin built as one self-contained ESM file (the
[`@whalerein/app-server-kit`](../app-server-kit/README.md) transport, identity,
watch and approval machinery is bundled into it) and shipped with Hub Desktop.
OpenCode native event names, payload JSON, part shapes and sequence arithmetic
never cross the socket: the plugin normalizes them into RFC v1 records and
notifications itself.

Verified against **OpenCode 1.19.6** (the pinned minimum and the version used by
the offline end-to-end run). macOS and Linux are supported; **Windows is not**
supported in this release (the kit's Windows transport requires the DSH-branded
named-pipe helper, so the plugin refuses to start there and the Rust product spec
marks the platform unsupported).

- Node.js **>= 20** (`engines.node`) when loaded by Node; OpenCode itself loads
  the bundle with its Bun runtime and only stable `node:*` APIs are used.
- One plugin instance serves one directory instance, one `profile` and one
  `incarnation_id`; it listens on one owner-only Unix socket and accepts up to 32
  connections. Frames, watches, approvals, transfers and fencing are the
  protocol defaults from the kit.
- `@opencode-ai/plugin` and `@opencode-ai/sdk` are pinned to `1.19.6` as
  development references only; the source is plain ESM and never imports them.

## Install and load

OpenCode discovers plugin files in both `<config>/opencode/plugin/` and
`<config>/opencode/plugins/` (globally), and in `<project>/.opencode/plugin(s)/`
per project. `<config>` is `$XDG_CONFIG_HOME/opencode`, falling back to
`~/.config/opencode`. The Hub installs the plugin once, globally:

```text
<bundle>/whalerein-opencode-app-server.mjs   (built artifact, shipped by Hub)
        -> copied to
<config>/opencode/plugins/whalerein-opencode-app-server.js   (installed plugin)
```

**Verified OpenCode 1.19.6 behavior: the plugin filename must end in `.js` (or
`.ts`).** A `.mjs` file is not discovered at all (`opencode debug info` omits it
and `server()` never runs), so the artifact keeps its `.mjs` build name while the
install destination uses `.js`. The content is ESM in both cases and OpenCode's
Bun loader executes it correctly. No `opencode.json` edit is needed: file
discovery is enough, which keeps install, upgrade and uninstall atomic file
copies. Do not additionally list the file in `plugin`, or it loads twice.

The file starts with the metadata marker the Hub parses without executing the
bundle:

```text
// whalerein-plugin version=0.1.0 protocol=1 projection=whalerein/app-server/v1 product=opencode
```

OpenCode creates directory instances lazily on the first request scoped to that
directory and calls `server()` once per instance. A globally installed plugin
therefore serves every workspace: one socket and one `incarnation_id` per open
directory, which is exactly the protocol's multi-window model. `dispose` is not
guaranteed on `SIGTERM`/`SIGKILL`; a crashed instance leaves a dead socket that
the next plugin start (and the Hub adapter) removes through the protocol's
dead-endpoint probing.

## Identity and profiles

| Value | OpenCode source |
| --- | --- |
| `profile_dir` | `realpath(input.directory)` — the directory the instance serves |
| `profile` | sanitized `basename(profile_dir)` (`[A-Za-z0-9._-]`, max 64, empty → `root`) |
| `profile_id` | `sha256("opencode\0" + profile_dir)` (64 lower-case hex), derived on every start, never persisted |
| `home_dir` | OpenCode config directory (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`) |
| `incarnation_id` | fresh per plugin instance |
| `product_version` | OpenCode version detected from `GET /global/health` |

Two windows in different repositories are two profiles and two Agents
(`OpenCode · <workspace>`); two windows in the same canonical directory share
one profile (two live instances for one profile are a Hub conflict). Moving a
workspace changes its `profile_id`; that is the documented terminal-harness
model, not an incident.

### Verified bootstrap constraints (OpenCode 1.19.6)

`server()` runs **inside** OpenCode's directory-instance creation. Any
_instance-scoped_ native call made from it (for example
`client.path.get()`, `session.list`, `config.providers`) waits for the instance
that is waiting for the plugin, so it deadlocks. The plugin therefore:

- resolves `home_dir` from OpenCode's documented XDG config-directory rule
  instead of calling `client.path.get()` during bootstrap;
- only calls the global `/global/health` route from `server()` (verified safe)
  for the version gate;
- defers every other native call to RPC/event handling, which only happens after
  the instance finished initializing.

Native failures are mapped onto the protocol error table (`404 → not_found`,
`400/422 → invalid_params`, `401/403 → unauthorized`, everything unconfirmed →
`unavailable`); the plugin does not guess at native specifics.

## Version gate

`server()` reads `GET /global/health` on `input.serverUrl` (unauthenticated
loopback) and refuses to start below OpenCode **1.19.6**, failing closed with a
fixed error. The same probe supplies `product_version` in the handshake. The
gate exists because OpenCode's shipped plugin/type surface lags its runtime (the
declared `permission.ask` hook is not wired in 1.19.6 and the runtime event
stream is a superset of the SDK event union), so the plugin is written against
observed runtime payloads and ignores unknown events/part types per the
protocol's forward-compatibility rules.

## Wire surface

| Method | OpenCode mapping |
| --- | --- |
| `session.list` | `session.list` + `session.status` scoped to the served directory; cursor `oclist:<inventory fingerprint>:<offset>` (`-32005` when the inventory changed); `complete:true`; `running` from status, `needs_confirmation` from held approvals |
| `session.state` | `{state:{running, active, phase, turn_id?}}` from the status map: busy/retry → `{running:true, active:true, phase:"running", turn_id:<current assistant messageID>}`; absent → idle. `turn_id` is the live attempt id or recovered from the newest unsettled assistant message |
| `session.wait_state` | `{state:{active:true, running, queue_available:false, pending_input:["approval"]}}` while an approval is held; blocking `session.wait` is not advertised |
| `session.history` | normalized paging over `session.messages`; cursors `oc:<head>:<before>` (older) and `ocf:<head>:<after>` (forward repair), `head_seq`, `limit` 1–500, `-32015` when a page cannot fit, `projection_id:"whalerein/app-server/v1"` |
| `session.watch` / `session.unwatch` | kit watch book; one opening empty `history.batch` at the synthesized baseline, a `session.gap` (`resume_unavailable`) when `from_seq` no longer matches, live-attempt replay for a watch opened mid-turn, per-watch session filter |
| `session.watch_activity` / `session.unwatch_activity` | connection-scope `session.activity`: `turn_started`, `turn_ended {committed}` and `questions_changed` on approval-inventory changes |
| `session.create` | native create in the served directory (`-32602` for a different `cwd`/`workspace_id`); a known `preset` becomes the per-session agent; an unhonorable `preferred_session_id` reports `disposition:"created"` |
| `session.send` | `session.prompt_async` with `body.messageID = request_id`; `{outcome:"accepted", message_id}`; `mode:"steer"` is `-32602` (no native steering); `client_request_id` replay via the kit; model = plugin selection → native session model → configured project model |
| `session.cancel` | `session.abort`; `accepted` when the native abort returns `true`, otherwise `rejected` |
| `session.fork` | `at_seq` (history position) resolves to the native message id; an unmappable position is `-32005` |
| `session.message_reply` | assistant message whose `parentID` equals the submitted message; committed evidence `{message_id, source_locator:"oc:msg:<id>", projection_id:"whalerein/opencode/v1"}`; `input_required` while an approval is held; `pending` while the turn runs; otherwise `uncertain` |
| `approval.*` | event-sourced from `permission.asked`/`permission.replied` (see below) |
| `model.list` / `model.read` / `model.select` | provider catalog, last-used/configured/default read, plugin-local per-session selection applied to the next send |
| `rpc.bulk` | `session.state`, `session.send`, `session.history` are bulk-eligible |

`queue.*`, `question.*`, `attachment.*`, `session.wait` and `session.cancel_wait`
are **not advertised** (they answer `unsupported_capability`): OpenCode 1.19.6
has no pending-queue API, no v1 question API, no attachment pull and no blocking
wait. `features` reports `live_text`, `live_reasoning`, `tool_activity` and
`conversation_notices` as `true`, and `attachments` as `false`.

### Notifications

| Notification | Source |
| --- | --- |
| `history.batch` | a settled `message.updated` (user commit, assistant with `time.completed`) with the normalized committed message; already-committed history is the baseline and is never replayed |
| `live.started` / `live.delta` / `live.reset` | `message.part.delta` accumulation per `(message, part, field)` and `message.part.updated` reconciliation; divergence from the accumulated text becomes a reset; attempt id = assistant message id |
| `live.ended` | session idle/status-idle; `committed` only when the last assistant message has a finish reason and no error; `session.idle` and `session.status{idle}` are idempotent |
| `run_phase` | `session.status` busy/retry → `running:true`; idle → `running:false` immediately after `live.ended` |
| `approval.changed` | `permission.asked` (asked) and the terminal resolution (resolved/cancelled) |
| `session.activity` | turn start/end from status transitions and approval-inventory changes |
| `session.gap` | kit transport backpressure, plus `resume_unavailable` on a watch open with a stale `from_seq` |

`questions.changed` is never emitted: OpenCode 1.19.6 exposes no question API.
Tool cards settle with the message: there is no RFC live-tool notification and
OpenCode tool parts are transient, so a running tool appears in history only
when the step/message settles.

### History normalization

OpenCode exposes committed messages as `Message` + ordered `Part[]`. The plugin
maps them to RFC `Message`/`HistoryBlock` records:

| OpenCode part | Protocol block |
| --- | --- |
| `text` (not synthetic/ignored) | `text` |
| synthetic or ignored `text` | dropped (never surfaced as conversation text) |
| `reasoning` | `reasoning` |
| `tool` pending/running | `tool_activity`, `stages:["preparation"(,"execution")]`, outcome `unspecified` |
| `tool` completed | `tool_activity`, settlement stage, result text/attachments, outcome `succeeded` |
| `tool` error | `tool_activity`, outcome `failed`, `failure_code:"tool_error"` |
| `file` | attachment metadata block with `available:false`, `native:null` (no pull API) |
| `retry` | retry `notice` without the provider error body |
| `compaction` | compaction completed `notice` |
| `step-start`, `step-finish`, `snapshot`, `patch`, `agent`, `subtask`, unknown | dropped/ignored |

User messages keep the native id as both `message_id` and `delivery_id` (the id
`session.send` supplied as `request_id`); assistant messages carry the native id
as `origin_attempt`. Cursors and `head_seq` are plugin-owned (OpenCode has no
native history position) and opaque to clients.

## Approvals: event-sourced, fair single-winner

OpenCode 1.19.6 has no permission list endpoint and its declared
`permission.ask` hook is not wired; the only approval surface is the event
stream plus the native reply endpoint.

- `permission.asked` registers a held item in the kit arbiter: `approval_id` is
  the native permission id, the guard is a fresh random token, `version:1`,
  `expires_at` is receipt time + 24 hours (the native payload has no timestamp),
  and only display-safe fields (`tool_name`, `call_id`, a short reason, never the
  raw native payload) cross the socket.
- `approval.decide` races the local TUI answer and every subscribed remote
  client. The kit claims the single winner **before** the plugin posts the
  native reply (`once` for approve, `reject` for reject), so a second decision
  can only observe `already_resolved`.
- A `permission.replied` event that matches the request resolves the local
  waiter with `winner:"local"`; a reply the plugin posted itself arrives after
  settlement and is ignored.
- A turn going idle/abort closes a still-pending item as a local
  `cancelled` terminal event (winner `local`). The kit arbiter has no
  product-driven expiry hook, so idle closure is a cancellation rather than a
  TTL `expired`; clients gate on the terminal `kind`, and both are terminal.

Because there is no inventory API, approvals asked before the plugin started (or
while its event stream was down) cannot be reconstructed. The plugin keeps its
event subscription for the instance lifetime and never fabricates inventory.

## Models: plugin-local selection

`model.list` groups `config.providers()` by provider with the **configured
project/global `model`** (captured through OpenCode's `config` hook) as
`default_selection`, falling back to the provider map when no model is
configured. `model.read` reports the last assistant message's provider/model, the
plugin-local override as `next`, and the configured/catalog default. OpenCode
1.19.6 has no set-model endpoint, so `model.select` stores a per-session override
that `session.send` applies to the next prompt and reports
`effect_scope:"next_message"` with `default_persistence:"unconfirmed"`; it never
claims to have changed durable native session state. There is no reasoning
effort/variant surface in the v1 SDK, so the catalog carries none.

## Verification

Unit tests (fake OpenCode client, no network/socket):

```bash
pnpm --filter @whalerein/opencode-app-server test   # or: npm test in this directory
pnpm --filter @whalerein/opencode-app-server lint
```

The test script enforces the coverage gate over `src/**`:
lines ≥ 90, branches ≥ 85, functions ≥ 90. Current measured coverage:
**lines 99.73%, branches 96.12%, functions 97.18%** (99 tests).

Build:

```bash
pnpm --filter @whalerein/opencode-app-server build  # -> dist/whalerein-opencode-app-server.mjs
```

The build is a deterministic esbuild single-file ESM bundle (kit inlined from
the workspace source, no sourcemap, metadata banner first line). `test/build.test.js`
asserts: the artifact exists after a cwd-independent build, the first line equals
the version marker derived from `package.json`, every import specifier is
`node:*`, there is exactly one default export, the bundle neither imports
`@whalerein/app-server-kit` nor a relative module, and importing it yields a
function.

Offline real-OpenCode end-to-end:

```bash
OPENCODE_BIN=/path/to/opencode-1.19.6 node scripts/e2e.mjs
# or with an `opencode` 1.19.6 on PATH: node scripts/e2e.mjs
```

`scripts/e2e.mjs` builds the plugin, installs it as
`<config>/opencode/plugins/whalerein-opencode-app-server.js`, starts the real
pinned `opencode serve` in a throwaway HOME/XDG tree with a local
OpenAI-compatible SSE stub provider (`text` and `tool` modes, tolerant of title
generation via `small_model`), creates sessions through the HTTP API, and drives
the plugin's socket surface. It asserts (19 checks, all passing):

1. handshake identity/`profile_id` derivation/version/projection/capabilities/features;
2. `session.list` and the configured-model `model.list`/`model.read`;
3. a text turn: `run_phase:true` → `live.started`/accumulated `live.delta` →
   `history.batch` (user + assistant) → `live.ended{committed:true, committed_seq}`
   immediately before `run_phase:false`, plus normalized `session.history` and
   `session.message_reply` committed evidence;
4. `session.send` `client_request_id` replay producing no second turn;
5. a tool turn: `approval.changed` asked → remote `approval.decide` approve →
   `succeeded` `ToolActivity` in history; duplicate decide returns
   `already_resolved`;
6. a second tool turn: remote reject → `failed`/`tool_error` `ToolActivity`;
7. older-page and forward-repair history paging;
8. a second directory instance: two sockets, distinct `profile_id`s and
   incarnations, isolated inventories, and concurrent turns on both workspaces.

Evidence for the recorded run lives under
[`.local-docs/acceptance/`](../../../.local-docs/acceptance/) in the working
tree (untracked). The e2e harness asserts ids, counters and record shapes, not
conversation content.

## Known limitations

- **Windows unsupported** in this release (platform-gated; the plugin refuses to
  start and the product spec reports `Unsupported`).
- **Install filename is `.js`, not `.mjs`.** OpenCode 1.19.6 only discovers
  `.ts`/`.js` plugin files; the shipped artifact keeps its `.mjs` name and the
  Hub copies it to `plugins/whalerein-opencode-app-server.js`.
- **No approval inventory across restarts.** An approval that predates the
  plugin process cannot be listed; callers get a fail-closed answer instead of a
  guessed item. Turn idle/abort closes a pending item as local `cancelled`
  rather than TTL `expired` (terminal `kind` semantics, not a native expiry).
  The remote winner is claimed before the native reply POST (as the protocol
  requires); if that POST then fails, the item stays reported resolved and the
  native turn may fail — the plugin does not fabricate a second outcome.
- **`home_dir` is resolved from the documented XDG config rule**, not from
  `client.path.get()`: the latter deadlocks during plugin bootstrap because
  `server()` runs inside instance creation (verified on 1.19.6).
- **Tool cards settle per message**; there is no live tool notification in the
  protocol and OpenCode tool parts are transient.
- **Model selection is plugin-local** (`next_message`, no variant/effort) and
  does not persist in native session state.
- **No queue/steer, questions or attachments**; `session.send` steering is
  `-32602`, and history carries attachment metadata with `available:false`.
- **Build/Plan is create-time only**: `session.create.preset` maps a known
  native agent name onto subsequent sends; switching the agent mid-session has
  no protocol surface and stays in the OpenCode TUI. The plugin never fakes a
  mode field.
- **Cursors are plugin-owned**; a plugin restart keeps the profile identity but
  clients treat cursors as opaque and resynchronize after a gap/reset.
- **`session.history.projection_id` is the protocol projection**
  (`whalerein/app-server/v1`) per RFC v1; the product-owned
  `whalerein/opencode/v1` projection appears only in `session.message_reply`
  evidence.
- **`session.state` maps an unobserved session to idle** (per the product
  contract) rather than probing native existence on every read.

Phone/Hub real-device verification has not been performed in this environment;
the end-to-end evidence is limited to the offline protocol run above and the
unit/build suites.

## Source layout

| Path | Responsibility |
| --- | --- |
| `src/index.js` | OpenCode plugin entry: exactly one default async function returning hooks |
| `src/server.js` | Composition root: identity, kit transport, arbiter, dedupe, capability assembly, hooks, dispose |
| `src/product.js` | The OpenCode `ProductSpec`: identity fields, runtime dir, derived `profileId`, watch/activity channels, method policy |
| `src/constants.js` | Pinned versions, projections, method sets, watch methods, features |
| `src/identity.js` | Profile sanitizing/derivation, config-directory resolution, `/global/health` version gate |
| `src/client.js` | Tolerant wrapper over the OpenCode v1 SDK client (result-tuple or unwrapped) and native error classification |
| `src/normalize.js` | Pure mapping: sessions, messages/parts → records, model catalog, permission → approval |
| `src/history.js` | Opaque history cursors, older/forward pages, limit and frame budget |
| `src/live.js` | Per-attempt live text state, delta accumulation, reset, replay and turn end |
| `src/approvals.js` | Event-sourced approvals on the kit arbiter `hold(...)` API |
| `src/models.js` | Catalog, configured/native/override selection and next-send model |
| `src/sessions.js` | RPC handlers, watches/activity watch and the native event pump |
| `scripts/build.mjs` | Deterministic single-file esbuild bundle |
| `scripts/e2e.mjs` | Offline real-OpenCode end-to-end harness |
