# WhaleRein for OpenCode Architecture

[Overview](../architecture.md) · [Host](../../host/README.md) ·
[App Server Protocol v1](../specs/app-server-protocol-v1.md) ·
[App Server kit](../../host/plugins/app-server-kit/) ·
[Hub](hub.md) · [DSH plugin](dsh-plugin.md) ·
[Package README](../../host/plugins/opencode-app-server/README.md)

## OpenCode App Server

[`@whalerein/opencode-app-server`](../../host/plugins/opencode-app-server/README.md)
is a native OpenCode plugin that exposes OpenCode sessions over the
[WhaleRein App Server Protocol v1](../specs/app-server-protocol-v1.md). It is a
zero-runtime-dependency plugin built as one self-contained ESM file (the
[`@whalerein/app-server-kit`](../../host/plugins/app-server-kit/) transport and
arbiter are bundled into it) and shipped with Hub Desktop. OpenCode 1.19.6 is
the pinned, minimum supported version; Windows is not supported in this release.

The plugin is the second product implementation of the protocol. The protocol
stays product-agnostic: OpenCode native event names, payload JSON and part
shapes never cross the socket. The plugin normalizes them into the section 8
records and section 10 notifications itself, and the Hub consumes the same
product-neutral adapter as every other App Server product.

- **Product identity**: `product:"opencode"`, `display_name:"OpenCode"`,
  `projection:"whalerein/app-server/v1"`; `server_version` is the plugin version
  and the optional `product_version` reports the OpenCode version detected from
  `GET /global/health`.
- **Profile dimension**: one OpenCode *directory instance*. The workspace
  directory is the identity, so independently started OpenCode windows in
  different repositories are independent Agents.
- **Source projection id**: reply evidence uses the product-owned
  `whalerein/opencode/v1` source projection with an
  `oc:msg:<assistant message id>` locator. The handshake `projection` and every
  `session.history` page use the RFC v1 projection `whalerein/app-server/v1`.

## Loading and lifecycle

### Discovery and install location

OpenCode discovers plugin files in both `<config>/opencode/plugin/` and
`<config>/opencode/plugins/`, globally, and in `<project>/.opencode/plugin(s)/`
per project, where `<config>` is `$XDG_CONFIG_HOME` (falling back to
`~/.config`), so the OpenCode config directory is `<config>/opencode`. The Hub
installs the plugin once, globally, so every workspace and every OpenCode
process on the machine sees it. No `opencode.json` edit is needed or made: file
discovery is enough, which keeps install, upgrade and uninstall atomic file
operations. With the default config root the managed file is
`~/.config/opencode/plugins/whalerein-opencode-app-server.js`.

One verified OpenCode constraint shapes the install path: 1.19.6 discovers
plugin files with `.ts` and `.js` extensions but **not** `.mjs`. The built
artifact stays `dist/whalerein-opencode-app-server.mjs`, and the Hub copies its
unchanged ESM content to
`<config>/opencode/plugins/whalerein-opencode-app-server.js`; only the
extension changes, because that is the name OpenCode will actually load.

Two loader properties shape the package:

- OpenCode calls **every exported function** of a plugin module and fails the
  whole module with `Plugin export is not a function` if it also exports a
  non-function value. The bundle therefore has exactly one default export (the
  plugin function); helpers stay internal to the bundle. A module installed
  both as a file and through a `plugin` config entry would load twice, so the
  Hub never configures a second load path.
- A module that fails to load is non-fatal for OpenCode: it is skipped with an
  error log and other plugins still load. A throwing `server()` was not
  exercised against 1.19.6, so a failed start must be observable through the
  Hub's install/health state rather than through an OpenCode startup error.

### One plugin instance per workspace directory

`opencode serve` starts without loading plugins. OpenCode creates a directory
instance lazily on the first request scoped to that directory, and the plugin's
`server()` runs **once per instance**. A globally installed plugin is therefore
instantiated once per open directory (multiple instances inside one
`opencode serve` process, and one per process for separate workspaces or TUIs).

Each plugin instance owns one App Server endpoint and one `incarnation_id`, so
the Hub sees one Agent per workspace identity. A project-local copy would only
serve its own directory; the Hub installs globally precisely to serve all
workspaces. The Hub never launches OpenCode: an Agent is online exactly while
an OpenCode directory instance is alive, and quitting OpenCode or that window
takes the Agent offline and releases its watches and pending approvals.

The `dispose` hook is not guaranteed when `opencode serve` receives SIGTERM
(and never on SIGKILL). The plugin never relies on `dispose` for endpoint
cleanup: a crashed or killed instance leaves a dead socket that the Hub removes
through the protocol's dead-endpoint probing and the next plugin start runs the
same cleanup.

### Bootstrap constraint: no instance-scoped native calls

`server()` runs **inside** OpenCode's directory-instance creation on 1.19.6.
Any instance-scoped native call made from it (`client.path.get()`,
`session.list`, `config.providers`, ...) waits for the instance that is waiting
for the plugin, so it deadlocks; this was verified against the pinned binary.
The plugin therefore:

- resolves `home_dir` from OpenCode's documented XDG config-directory rule
  instead of calling `client.path.get()` during bootstrap;
- uses only the global `/global/health` route from `server()` for the version
  gate and `product_version`;
- defers every other native call to RPC and event handling, which only runs
  after the instance has finished initializing.

### Version gate

The plugin reads `GET /global/health` on `input.serverUrl` (unauthenticated
loopback) and refuses to start below OpenCode 1.19.6. The same probe supplies
`product_version` for the handshake. The gate exists because OpenCode's shipped
plugin/type surface lags its runtime (the declared `permission.ask` hook is not
wired in 1.19.6, and the runtime event stream is a superset of the SDK event
union), so the plugin is written against observed runtime payloads and must not
guess at an older or newer surface. Unknown events and unknown part types are
ignored, per the protocol's forward-compatibility rules.

## Identity and profiles

| Value | OpenCode source |
|---|---|
| `profile_dir` | `realpath(input.directory)` — the directory the instance serves |
| `profile` | sanitized `basename(profile_dir)` (`[A-Za-z0-9._-]`, max 64, empty → `root`) |
| `profile_id` | `sha256("opencode\0" + profile_dir)` as 64 lower-case hex, derived on every start and never persisted |
| `home_dir` | OpenCode config directory (`<config>/opencode`: `$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`), resolved from the documented XDG rule because `client.path.get()` deadlocks during bootstrap |
| `incarnation_id` | fresh per plugin instance |
| `product_version` | OpenCode version from `/global/health` |

The derivation is the protocol's recommended terminal-harness model (the RFC's
example is exactly this OpenCode case): the workspace directory is the profile,
and `profile_id` is the product-scoped hash of its canonical path. It deliberately
does not use a durable write-once identity file, because OpenCode has no profile
store: the workspace path itself is the durable key. Moving a workspace changes
its `profile_id` and therefore creates a new Agent; that is the documented
behavior, not an incident.

Multi-window behavior follows from the same key:

- Two OpenCode windows in the **same** canonical directory are the same profile
  and deliberately share one Agent. Two live instances for that profile are a
  Hub conflict, not a supported pairing.
- Two windows in different repositories are two profiles and two Agents
  (`OpenCode · <workspace>`), each with its own endpoint and incarnation.
  Repositories whose directory names sanitize to the same display label still
  keep distinct `profile_id`s; the Hub resolves the display-name collision with
  its normal suffix.
- A plugin restart replaces the endpoint and `incarnation_id` but keeps
  `profile_id`, so the Agent identity and pairing survive.

### Runtime directory and endpoints

The runtime directory is `<root>/opencode` on macOS and Linux
(macOS `~/.whalerein-as/opencode`, Linux
`${XDG_RUNTIME_DIR:-$HOME/.cache}/whalerein-as/opencode`), with only the generic
`WHALEREIN_APP_SERVER_RUN_DIR` override — the plugin declares no product-specific
environment variable. Each live instance binds an owner-only socket named
`<profileHash8>-<incarnation8>.sock`, where `profileHash = sha256(profile_dir)`
and `incarnationHash` is the incarnation id prefix. The directory is `0700` and
the socket `0600`, so only the owning user can connect; there is no listener,
no telemetry and no cloud credential.

## RFC v1 mapping

The plugin advertises the protocol's required core group plus the optional
groups it can serve without inventing semantics:

| Method | OpenCode mapping |
|---|---|
| `session.list` | `session.list` + `session.status` scoped to the served directory; cursor `oclist:<inventory fingerprint>:<offset>` with `-32005` when the inventory changed; `complete:true`; `running` from status, `needs_confirmation` from held approvals |
| `session.state` | status map: busy/retry → `{"state":{running:true, phase:"running", turn_id:<current assistant messageID>}}`; absent → idle |
| `session.wait_state` | `{"state":{active:true, running, queue_available:false, pending_input:["approval"]}}` while an approval is held; the blocking `session.wait`/`session.cancel_wait` methods are not advertised |
| `session.history` | normalized paging over `session.messages`; `head` is the message count at the page cut and message `i` has synthetic sequence `i + 1`; opaque older-page cursor `oc:<head>:<before>` and forward-repair cursor `ocf:<head>:<after>`, `head_seq`, limit clamp 1–500, `-32015` when a page cannot fit; `projection_id:"whalerein/app-server/v1"` as RFC v1 requires |
| `session.watch` / `session.unwatch` | kit watch book, one opening empty `history.batch` at the synthesized baseline, no committed-history replay (a stale `from_seq` reports `session.gap`/`resume_unavailable`) but live frames of an in-flight attempt are replayed; per-watch session filter |
| `session.watch_activity` / `session.unwatch_activity` | connection-scope activity from `session.status` and held approvals |
| `session.send` | text content only (attachment parts are refused `-32602`); `session.prompt_async` with `body.messageID = request_id`; accepted outcome echoes `request_id`, `client_request_id` dedupe; `mode:"steer"` is rejected `-32602` (no native steering) |
| `session.cancel` | `session.abort`; accepted when the native abort returns `true` |
| `session.create` | native create in the served directory; `preset` must name an OpenCode agent from `app.agents` (`-32017` when unknown) and is applied to later sends; a different `cwd`/`workspace_id` is `-32602`; an unhonorable `preferred_session_id` reports `disposition:"created"` |
| `session.fork` | `at_seq` is resolved to the native message id at that history position and passed to `session.fork`; an unmappable position is `-32005` |
| `session.message_reply` | assistant message whose `parentID` equals the submitted message; committed evidence `{message_id, source_locator:"oc:msg:<assistant message id>", projection_id:"whalerein/opencode/v1"}`; `input_required` while an approval is held (checked before running), `pending` while the turn runs, `uncertain` otherwise |
| `approval.*` | event-sourced from `permission.asked` / `permission.replied` (see below) |
| `model.list` / `model.read` / `model.select` | provider catalog, last-used/default read, plugin-local per-session selection (see below) |

`queue.*`, `question.*`, `attachment.*`, `session.wait` and `session.cancel_wait`
are not advertised: OpenCode 1.19.6 exposes no pending-queue API, no question
API in the v1 SDK, no attachment pull and no blocking wait. The `features`
block reports `live_text`, `live_reasoning`, `tool_activity` and
`conversation_notices` as `true`, and `attachments` as `false`.

### Notifications

| Notification | Source |
|---|---|
| `history.batch` | a settled `message.updated` (user commit, assistant with `time.completed`) with the normalized message |
| `live.started` / `live.delta` / `live.reset` | `message.part.delta` accumulation and `message.part.updated` divergence for text and reasoning |
| `live.ended` | session idle boundary (`session.status{idle}` or `session.idle`); `committed` when the assistant message has a finish reason and no error |
| `run_phase` | `session.status` busy/retry starts the turn (`running:true`); idle status or `session.idle` ends it (`running:false`, after `live.ended`) |
| `approval.changed` | `permission.asked` (asked) and `permission.replied` / abort / idle (terminal) |
| `session.activity` | turn start/end from status transitions and approval-inventory changes |
| `session.gap` | a watch opened with a stale `from_seq` (`resume_unavailable`) or a kit watch backpressure overflow |

`questions.changed` is never emitted because OpenCode 1.19.6 has no question
API to observe; approval-inventory changes travel as `session.activity`
`questions_changed` instead. A watch that overflows is isolated by the kit's
bounded per-watch queue and receives a `session.gap`, exactly as the RFC
requires.

### History normalization

OpenCode exposes committed messages as `Message` + ordered `Part[]`. The plugin
maps them to protocol `Message`/`HistoryBlock` records:

| OpenCode part | Protocol block |
|---|---|
| `text` (not synthetic, not ignored) | `text` |
| synthetic `text` | dropped (never surfaced as user or assistant text) |
| `reasoning` | `reasoning` |
| `tool` pending/running | `tool_activity` with preparation/execution stages and unspecified outcome |
| `tool` completed | `tool_activity` with result text, settlement stage and succeeded outcome |
| `tool` error | `tool_activity` failed with `failure_code:"tool_error"` |
| `file` | attachment metadata block with `available:false` and no native reference (no pull API) |
| `retry` | retry `notice` without the provider error body |
| `compaction` | compaction completed `notice` |
| `step-start`, `step-finish`, `snapshot`, `patch`, `agent`, `subtask` | dropped (internal plumbing) |
| unknown part type | ignored |

User messages keep the native message id as both `message_id` and
`delivery_id`, which is also the id `session.send` supplied as `request_id`.
Assistant messages carry the native message id as `origin_attempt`. Because
OpenCode has no history cursor or sequence, `head_seq` and cursors are
plugin-owned and opaque: clients never parse them, and after a gap or reset they
re-read history at the current baseline as the protocol requires.

### Live output

`message.part.delta` events are accumulated per `(message, part, field)` and
become `live.delta` frames; the first frame for a message emits
`live.started`, and a `message.part.updated` whose text diverges from the
accumulated text emits `live.reset` instead of appending. The attempt identity
is the assistant message id. Idle is the turn boundary: `session.status{idle}`
and `session.idle` both drive the same end of turn, so idle is authoritative
even when only one of them arrives. The plugin emits `live.ended` immediately
before `run_phase {running:false}`, keeping the protocol's turn-boundary
ordering, and the boundary is idempotent so a duplicated idle notification
cannot produce two turn ends. OpenCode has no native sequence numbers, so the
normalized live order is plugin-owned, not a native event position.

### Approvals: event-sourced, fair single-winner

OpenCode 1.19.6 has no permission list endpoint, and its declared
`permission.ask` hook is not wired. The only observable approval surface is the
event stream plus the native reply endpoint:

```mermaid
flowchart LR
    OC["OpenCode instance"] -->|permission.asked| P["Plugin approval arbiter"]
    P -->|approval.changed asked| H["WhaleRein Hub"]
    H -->|approval.decide| P
    TUI["OpenCode TUI"] -->|native permission reply| OC
    P -->|native permission reply once/reject| OC
    OC -->|permission.replied| P
```

- `permission.asked` registers a held approval in the kit's arbiter:
  `approval_id` is the native permission id, the guard is a fresh random token,
  `version:1`, `expires_at` is receipt time plus 24 hours (the native payload has
  no timestamp), and the native payload stays private. Only display-safe fields
  (`tool_name`, `call_id`, a short reason) cross the socket.
- `approval.decide` races the local TUI answer and every subscribed remote
  client. The plugin claims the single winner **before** posting the native
  reply (`once` for an approve decision, `reject` for a reject decision), so a
  second decision can only observe `already_resolved`, never a second native
  effect.
- A `permission.replied` event that matches the request resolves the item. If
  the reply is not the one the plugin posted, the local UI won and the receipt
  records `winner:"local"`; a plugin-answered request records
  `winner:"remote"`. A turn idle or abort closes a still-pending item as a
  local, terminal `cancelled` (not a TTL `expired`). Subscribers always receive
  exactly one terminal `approval.changed`.

The limitation is structural: because there is no inventory API, approvals
that were asked before the plugin started (for example during a Hub restart or
a dropped event stream) cannot be reconstructed. The plugin keeps its event
subscription for the instance lifetime and never presents a fabricated
inventory for them.

### Models: plugin-local selection

`model.list` is built from `config.providers`, grouped by provider, with the
config default as `default_selection`; OpenCode exposes only a boolean
reasoning capability, so the catalog carries no effort list. `model.read`
reports the last assistant message's provider/model, the plugin-local override
as `next`, and the config default. OpenCode's v1 SDK has no set-model endpoint,
so `model.select` stores a per-session override that the plugin applies to the
next `session.send` and reports `effect_scope:"next_message"` with
`default_persistence:"unconfirmed"`. A selection therefore never claims to have
changed durable native session state.

## Installation and health (Hub side)

Hub Desktop registers OpenCode as a product next to DSH and Codex. The Rust
adapter (`host/adapters/opencode`) is a thin `ProductSpec` over the generic
App Server engine; the engine gained a file-copy install strategy for products
whose plugins are plain files rather than packages:

- **Probe**: the `opencode` binary on `PATH` (plus the product's own override)
  and the installed plugin file's embedded metadata line
  (`// whalerein-plugin version=<v> protocol=1
  projection=whalerein/app-server/v1 product=opencode`), parsed without
  executing the file.
- **Install / upgrade**: copy the bundled
  `whalerein-opencode-app-server.mjs` from the Hub bundle to
  `<config>/opencode/plugins/whalerein-opencode-app-server.js` atomically (temp
  file + rename, `0644`; the `.mjs` → `.js` rename keeps the ESM content
  unchanged and satisfies OpenCode's extension discovery).
  OpenCode loads plugins per directory instance, so the result reports
  `restart_required` and open windows keep their current version until
  restarted.
- **Uninstall**: remove exactly that file, idempotently.
- **Health**: `Ready` (live and current), `Restart` (installed current, not
  live), `Update` (installed version differs or the file is missing while the
  binary is present), `Missing` (binary present, never installed), and
  `Unsupported` on Windows, where the product declares the platform
  unsupported. A missing binary reports not installed; platform-gated tests
  skip explicitly.

The desktop source row shows `OpenCode · <workspace>` for live instances and a
plain `OpenCode` setup row whose install state comes from the binary and
plugin-file probe, with the same install/upgrade/restart affordances as DSH. See
[Hub](hub.md#boundaries) for the product registry and
[Package README](../../host/plugins/opencode-app-server/README.md) for build and
packaging steps.

## Security and privacy

The plugin follows the protocol's privacy section literally:

- No message text, reasoning, tool parameters or arguments, approval metadata,
  prompts, tokens, attachment bytes or file paths enter logs, diagnostics or
  test artifacts. Error messages are fixed strings; the retry notice omits the
  provider error body.
- Approvals are normalized to a display-safe reason; the native permission
  payload (which may contain a full command line) never crosses the socket.
- The version probe is an unauthenticated loopback health read and is used only
  for the version gate and diagnostics.
- The endpoint is an owner-only `0600` Unix socket inside an owner-only `0700`
  runtime directory; the plugin opens no network listener and ships no
  telemetry or cloud credential.
- The end-to-end harness and unit tests assert ids, counters and record shapes,
  not conversation content, so no transcript or tool argument is committed as
  a fixture.

## Differences from the DSH plugin

| Aspect | DSH App Server | OpenCode App Server |
|---|---|---|
| Host relationship | Cordis plugin inside the DSH runtime; enabled per DSH profile | native OpenCode plugin; installed globally, one instance per workspace directory |
| Install | DSH plugin package through the DSH plugin manager, staged bundle with kit dependencies | single self-contained `.mjs` artifact copied into the OpenCode config plugins directory as `.js`, restart required |
| Profile identity | DSH profile name plus durable write-once `run/profile-id` | workspace directory plus derived `profile_id` (no persisted file) |
| Runtime dir | `<root>/dsh` with a compatibility `DSH_APP_SERVER_RUN_DIR` | `<root>/opencode` with only the generic override |
| Platform | macOS, Linux, Windows (named-pipe helper) | macOS, Linux; Windows unsupported in this release |
| Capability breadth | queue read/edit, steer, questions, attachments, waits, model select via native controller | core sessions + approvals + models (`next_message`) + fork + reply; no queue, questions, attachments or blocking waits |
| Approvals | native approval services with local/remote race | event-sourced from `permission.asked`/`permission.replied`; no inventory across restarts |
| Models | native model controller and persisted session model | plugin-local override on the next send; no effort/variant surface |
| Live tool activity | native tool events projected through the plugin | tool parts are transient; cards settle when the step/message settles |
| Source projection | `projection.js`/`history.js` over DSH events | `normalize.js`/`history.js`/`live.js` over OpenCode parts and events |

## Known limitations

- **Windows is unsupported** for this product in the current release: the
  platform is reported `Unsupported` and the affected tests are gated. macOS
  and Linux are supported.
- **No approval inventory across restarts.** A pending approval that predates
  the plugin process cannot be listed or reconstructed, and the plugin never
  fabricates one.
- **Tool cards settle per message.** OpenCode tool parts are transient and the
  protocol has no live tool notification, so a running tool appears in history
  only when the step/message settles.
- **Model selection is plugin-local.** It applies to the next send, does not
  persist in native session state, and exposes no reasoning effort/variant.
- **No queue, steer, questions or attachments.** `session.send` steering is a
  parameter error, there is no queue or question surface, and history carries
  attachment metadata with `available:false` because OpenCode 1.19.6 has no
  pull API.
- **Agent selection is create-time.** `session.create.preset` accepts a native
  OpenCode agent name (Build, Plan or a custom agent) and the plugin applies it
  to later prompts; the protocol has no mid-session mode method, so switching
  the agent of a running session remains an OpenCode-side action.
- **Cursors are plugin-owned.** OpenCode has no native history position; a
  plugin restart keeps the profile identity but clients treat cursors as
  opaque and resynchronize after a gap/reset as the protocol defines.
- **Pinned surface.** Behavior is verified against OpenCode 1.19.6. OpenCode's
  shipped types lag the runtime, so the plugin ignores unknown events and part
  types rather than assuming a newer or older shape.

## Verification

Verification consists of unit tests with coverage gates and a passing offline
real-OpenCode end-to-end harness:

- **Unit**: 96 tests pass with coverage over `src/**` of 99.72% lines, 96.05%
  branches and 97.13% functions.
- **End-to-end**: `scripts/e2e.mjs` starts the pinned real OpenCode 1.19.6
  `serve` binary in an isolated HOME/XDG tree against a local OpenAI-compatible
  SSE stub provider and passes all 19 checks. It covers the initialize
  handshake, `session.list`, `model.list`/`model.read`, a text turn
  (`run_phase:true` → live deltas → committed history → `live.ended` immediately
  before `run_phase:false`), `session.message_reply` evidence,
  `client_request_id` replay, approval approve and reject tool turns with
  `ToolActivity`, history paging, and two directory instances with distinct
  profiles and concurrent turns.

The run asserts ids, counters and record shapes only, not conversation content;
the evidence is recorded under `.local-docs/acceptance/` with the exact commands
in the [Package README](../../host/plugins/opencode-app-server/README.md).
**Phone/Hub real-device verification has not been performed in this
environment**, so the end-to-end evidence is limited to that offline run and the
unit/build suites.

## Related

- [App Server Protocol v1](../specs/app-server-protocol-v1.md) — normative wire
  contract and the implementations appendix.
- [App Server kit](../../host/plugins/app-server-kit/) — transport, identity,
  watch and approval-arbitration foundation.
- [DSH plugin](dsh-plugin.md) — the first product implementation.
- [Hub](hub.md) — discovery, product registry, identities and install states.
- [Security](../security.md) — trust boundaries and local-endpoint rules.
