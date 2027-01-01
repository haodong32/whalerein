# ACP Adapter Architecture

`host/adapters/acp` (`whalerein-hub-acp`) connects WhaleRein Hub to any local
agent that speaks the Agent Client Protocol (ACP) v1 over stdio. The first-class
agent is Google **Antigravity** (`agy acp`); an owner can add further standard
ACP agents through `<hub-data-dir>/acp-agents.json`. The crate implements the
Hub's [adapter contract](../../host/hub/src/adapter.rs) and nothing above it:
Hub owns routing, authorization, aliases and journaling
([Hub architecture](hub.md)).

## Position and scope

| Decision | Choice |
| --- | --- |
| Connection shape | One agent child process per attachment; newline-delimited JSON-RPC 2.0 over its stdio. |
| Multiplexing | None in the Hub. The agent multiplexes its own sessions over the single ACP stream; the Hub never proxies ACP and never spawns a process per session. |
| Product | One product key, `acp`, shared by the built-in Antigravity preset and every owner-configured agent. |
| Start model | `discover()` is read-only and reports `live: false`; `attach()` is the only place a process starts and the owner's switch owns that lifetime. |
| Unsupported surface | ACP defines no fork, queue, question or attachment verbs, so the adapter advertises none and returns `Unsupported` rather than emulating them. |
| Blast radius | No change to `crates/core`, the WhaleRein wire protocol, `apps/ios` or `apps/cli`. |

The crate is a workspace member registered as the `hub-acp` repo project
(`fmt`, `check`, `test`, `build`) and depends on `whalerein-hub` and
`whalerein-adapter-jsonrpc`. One `AcpAdapter` serves every configured ACP agent;
each attachment owns its child, its JSON-RPC correlation table, its history
window and its approval registry.

Hub Settings renders the `acp` product as a normal remote-control switch with
no App Server install or restart step (`appServer: false` in
`host/desktop/ui/src/lib/products.ts`). Because one product key covers several
agents, the row itself chooses the mark: a row whose label or profile names
Antigravity wears the Antigravity mark, every other ACP row wears the neutral
ACP mark.

### Hub integration

Hub registers the adapter in its single composition point
(`register_builtin_adapters` in `host/desktop/src/state.rs`), unconditionally and
beside Codex, with the Hub state directory as `data_dir` so
`<hub-data-dir>/acp-agents.json` is read from the same private directory as the
rest of Hub state. Registration is unconditional because `discover()` itself
reports nothing on a device without `agy` or a custom entry.

`host/desktop/src/products.rs` adds the `AcpProduct` extension:

| Install state | Row |
| --- | --- |
| `Installed` | Plain remote-control switch, off until the owner enables it; the adapter starts the agent lazily and reaps it on disable. |
| `NotInstalled` | `NeedsSetup`, cannot toggle: "Install Antigravity or configure an ACP agent to set up this agent." |
| `Unsupported`, `InstalledWithoutPlugin` | Unsupported, cannot toggle. |

The extension has no setup, install or restart flow, does not require live
discovery (the filesystem probe is enough to show a row), and keys the owner row
by `acp-profile:<agent_key>` so the Antigravity row and a custom agent's row
stay distinct. Because an ACP agent keeps its own login state, the extension
also turns the Hub's `SourceUnauthorized` attach failure into an actionable
hint instead of a generic error: Antigravity names its CLI
(`agy auth login` / `agy acp --login`), any other configured agent is named by
its own label. `host/desktop/Cargo.toml` depends on `whalerein-hub-acp`, and the
`hub-app` repo project depends on `hub-acp`.

## Discovery

Discovery never launches an agent. A candidate exists only when the resolved
command is a real, executable regular file and the entry's identity can be
re-proved at attach time.

### Antigravity probe

`registry::resolve_antigravity_binary` tries, in order:

1. `WHALEREIN_ANTIGRAVITY_BIN` — a non-empty value is the only path probed; an
   empty value disables the default probes entirely (used by isolated tests and
   embedding builds).
2. `$PATH`, in order; empty entries are skipped. The binary name is `agy`
   (`agy.exe` on Windows).
3. The official default install location: `~/.local/bin/agy` on macOS and
   Linux, `%LOCALAPPDATA%\agy\bin\agy.exe` on Windows.

A path qualifies only when it is a regular file and, on Unix, carries an execute
bit (`mode & 0o111`). The built-in entry runs `<agy_bin> acp`; it deliberately
does not pass `--process-per-session`, because one process serves every session.
The child inherits the owner's environment, so Antigravity keeps its login state
and config directory.

A device with no `agy` and no custom entry produces no ACP candidate at all,
instead of an unusable row. `keep_unavailable_candidates()` is true so an
installed agent keeps its row while the runtime is not running; an unreadable or
insecure `acp-agents.json` surfaces as a discovery error instead of a phantom
row.

### `acp-agents.json`

The optional file lives at `<hub-data-dir>/acp-agents.json` (or an explicit
`AcpConfig::agents_file`). The Hub registers the adapter with its own state
directory, so on macOS that is
`~/Library/Application Support/com.whalerein.hub/host/acp-agents.json` — the
`host` subdirectory, alongside the rest of Hub state, not the application data
root. A missing file is not an error and contributes no custom agents. The
document is one object with an `agents` array:

```json
{
  "agents": [
    {
      "id": "gemini",
      "label": "Gemini CLI",
      "command": "/usr/local/bin/gemini",
      "args": ["--experimental-acp"],
      "cwd": "/Users/alice/workspace",
      "env": { "CUSTOM_FLAG": "1" }
    }
  ]
}
```

| Field | Rule |
| --- | --- |
| `id` | Required. `[a-z0-9][a-z0-9_-]{0,31}`. It is the durable profile id; it may not repeat another entry's id or name the built-in `antigravity`. |
| `label` | Optional display label, 1–64 characters; defaults to `id`. |
| `command` | Required absolute path to the agent executable. The entry is only discovered while that path is an executable file. |
| `args` | Optional array of at most 32 strings, each at most 4096 bytes and free of NUL. |
| `cwd` | Optional absolute working directory passed to `session/new` and used as the `session/load` fallback. |
| `env` | Optional object of at most 32 string entries; keys match `[A-Za-z_][A-Za-z0-9_]{0,63}` and values are at most 4096 bytes. |

The document is refused when it defines more than 32 agents, is not a JSON
object with an `agents` array, or contains an invalid entry. Explicit
`AcpConfig::entries` replace discovery entirely (tests and embedding builds pin
an exact agent that way); otherwise discovery returns the built-in Antigravity
entry when `agy` resolves, followed by every installed custom entry.

### Security checks

The custom file is owner-authored configuration, so it is validated before a
single byte is used:

- the path must be a regular file, not a directory or a device;
- on Unix, a file that is group- or other-writable (`mode & 0o022 != 0`) or
  owned by another account is refused;
- the content must be UTF-8 JSON; malformed JSON, an invalid entry and a
  duplicate id are separate, owner-actionable errors;
- ids are restricted to the conservative alphabet above, and the reserved
  built-in id `antigravity` cannot be redefined;
- commands and `cwd` must be absolute, argument and environment strings are
  length-bounded, and NUL is rejected;
- `env` values are never logged, formatted or forwarded to diagnostics. The
  entry's `Debug` implementation prints environment *keys* only, and the values
  are applied to the child process environment and nowhere else.

The child's stderr is diagnostic only. A reader task keeps a bounded tail
(8 KiB) and a bounded excerpt (1 KiB) for owner-facing errors, and the tail
drops every line that contains a credential-shaped marker (`token`, `secret`,
`password`, `passwd`, `api_key`, `apikey`, `authorization`, `bearer`,
`credential`, `cookie`). The Hub advertises no client filesystem or terminal
capability, so it never receives user file content or terminal output from the
agent.

## Identity and registration

| Fact | Value |
| --- | --- |
| Product key | `acp` |
| Display name / endpoint label | `ACP` / `ACP stdio` |
| Profile | `Antigravity` for the built-in preset, the entry `label` for a custom agent |
| `agent_key` | `sha256("whalerein/acp/profile/v1\0" + profile id)`, where the profile id is `antigravity` or the custom `id` |
| Store | `StoreKind::Isolated` |
| Registration key | Digest over profile id, command, arguments and `cwd`; changes when the install or its arguments change |
| Endpoint | Descriptor `acp-stdio:<id>` plus a domain-separated fingerprint |
| Incarnation | `acp-incarnation:<sha256>` over the registration plus a clock/counter nonce |

The durable registration and the runtime incarnation are separate: a restarted
Hub proves a new incarnation while the Agent identity, and therefore its name
and history, stays put. Candidates report `live: false` and
`InstallState::Installed`; `can_start()` re-derives the configured entries and
requires an exact `registration_key`, `agent_key` and endpoint match, plus an
installed executable and an `Isolated` store.

`attach()` rejects a candidate from another product, a non-isolated store, a
registration that no longer matches a configured entry, a changed identity or an
executable that disappeared. Launches are serialized by one adapter mutex so a
supervisor reattach and an owner toggle cannot spawn two agents for the same
profile at once. The child starts in the entry `cwd` or the adapter's configured
default directory when either is an existing directory, and the handshake must
complete within the launch timeout (20 s).

## ACP v1 ↔ Hub mapping

### Handshake

The adapter sends `initialize` with
`protocolVersion: 1`, `clientInfo.name = "whalerein-hub"`,
`clientInfo.title = "WhaleRein Hub"`, the crate version, and client capabilities
that advertise neither filesystem read/write nor terminal support: the agent
keeps ownership of its own file and terminal access and answers those methods
itself.

The agent's answer must report `protocolVersion == 1`. A missing or different
version is an `AttachmentRejected` before any session exists; there is no
downgrade or upgrade negotiation. An authentication-shaped JSON-RPC error maps
to `Unauthorized`. `agentCapabilities` (`loadSession`, `promptCapabilities`,
`sessionCapabilities.list`) is kept for the connection's decisions;
`agentInfo` and `authMethods` are decoded tolerantly but do not change routing
or admission.

### Methods

| Hub call | ACP verb | Behavior |
| --- | --- | --- |
| `discover` | none | Local probe and `acp-agents.json` only. |
| `attach` | `initialize` | Spawn, handshake, version gate, incarnation. |
| `list_sessions` | `session/list` | When the agent advertises `sessionCapabilities.list`: one page of at most 200 sessions, newest first, and the agent's own `nextCursor` is forwarded with `Completeness::Partial` so the Hub keeps paging until the page is complete. A `-32601` answer falls back to the local inventory; a closed transport is a `Transport` error, and an auth or other RPC error fails the read. Otherwise the local inventory of sessions this connection created or observed is returned, newest first. |
| `create_session` | `session/new` | `{ cwd, mcpServers: [] }` with `cwd` from the request, then the configured default, then `$HOME` (`%USERPROFILE%`). A non-empty workspace or preset is `Rejected(Unsupported)`; `preferred_session` is `Unsupported`. The created session is marked loaded and created by this runtime, and its models/config options are cached. |
| `read_history`, `read_history_at` | none | `ensure_session_loaded`, then the local bounded window and its cursor algebra. |
| `read_state` | none | Cached phase (`idle`/`running`/`cancelling`), current turn, and the selected model qualified as `<profile>/<model>` (the Hub projects a bare selection as `provider/model`, so the prefix keeps its fallback view consistent with the catalog) plus the effort. |
| `watch` | none | `ensure_session_loaded`, then an opening empty `HistoryBatch` pinned at `seq:<head>` and a live forwarder over `SourceEvent`. |
| `watch_activity` | none | Forwarder over the connection-wide `ActivityEvent` broadcast. |
| `execute(Send)` | `session/prompt` | Lazily loads, rejects `Busy` while a turn runs, commits the user message, returns a receipt, and runs the prompt in the background. |
| `execute(Interrupt)` | `session/cancel` notification | Requires a running turn; sets the session cancelling so the settling prompt commits the partial turn as not committed. |
| `execute(SetModel)` | `session/set_config_option` (model selector), then the effort selector | ACP v1 has **no** `session/set_model`: a model is a session configuration option. The adapter resolves the option whose `category` is `model` (or whose id is `model`/`model_id`/`modelId`) and sets it with `session/set_config_option`. Only when the agent exposes no model selector does it try the legacy `session/set_model` verb; `-32601` there is `Unsupported`. The effort uses the option whose category/id is `thought_level`, and its `-32601` is tolerated because the model change already succeeded. |
| `models` | none | Cached model catalog: the canonical model selector's `options` (with the thought-level `options` as the effort list and their current values as defaults), or a legacy `models` array from `session/new`/`session/load`. `Unsupported` when the agent exposes neither. |
| `approvals` | none | Unexpired entries of the permission registry. |
| `resolve_approval` | replies to `session/request_permission` | Guard/version CAS, then a single JSON-RPC response. |
| `probe_live` | none | The stream and child are alive; never an optional verb. |

Selector ids are never assumed: both the model and the thought level are found
by their canonical `category` first and by a familiar `id` second, so an agent
that names its options `model_choice` and `reasoning_effort` works unchanged.
An agent that exposes no `thought_level` option cannot apply an effort
selection, and that absence is tolerated because the model change already
succeeded.

### `session/update` projection

Every committed row gets a monotonic `seq`; ACP carries no message id, so the
adapter owns identity (see [History window and cursors](#history-window-and-cursors)).

| `sessionUpdate` | Projection |
| --- | --- |
| `user_message_chunk` | Only folded into history during a `session/load` replay. A live echo is dropped because `Send` already committed the bubble. |
| `agent_message_chunk` | Live `LiveUpdate::Delta { kind: Text }` with block id `acp-block:<attempt>:<index>`, appended to the turn's aggregate text. During replay it folds into an assistant history block. |
| `agent_thought_chunk` | Same as text with `kind: Reasoning`. |
| `tool_call` | Appends a `ToolActivity` revision row with id `acp-tool:<session>:<call_id>`, role `tool`, stages `Preparation` and `Execution`, and publishes it immediately as a `HistoryBatch` with an advancing cursor so a phone sees the card during a long turn. The summary comes from the first content part, then an allowlisted `rawInput` key (`path`, `command`, `file_path`, `query`, `url`, `name`), then the first location path, bounded to 2 KiB. |
| `tool_call_update` | Merges the update into the cached card (name, outcome, result parts) and appends a new revision with the same message id. The cursor advances, while a page read collapses revisions to the newest content at its newest position. Status maps `completed`/`succeeded`/`success` → succeeded, `failed`/`error` → failed, `cancelled`/`canceled`/`interrupted` → interrupted, anything else → unspecified. |
| `session_info_update` | Updates the cached title and timestamp and emits `SessionUpserted`. ACP v1 sends `updatedAt` as ISO 8601 text; the adapter parses it (and still accepts a millisecond number for older agents). |
| `config_option_update` | Updates the cached selection for the option's own `category` (`model`/`model_config`, `thought_level`, `mode`) and emits `SessionUpserted`. |
| `current_mode_update` | Updates the cached session mode (a mode is not a model) and emits `SessionUpserted`. |
| any other tag | Ignored. ACP is extensible and a newer agent must not break the stream. |

Malformed `session/update` notifications are dropped rather than tearing down
every watch on the connection. An agent-initiated request other than
`session/request_permission` (for example a client filesystem or terminal call
the Hub never advertised) is answered with JSON-RPC `-32601` and left
outstanding.

## Turn state machine

```mermaid
stateDiagram-v2
  [*] --> Idle
  Idle --> Running: Send accepted
  Running --> Running: session/update\nsession/request_permission
  Running --> Cancelling: Interrupt
  Running --> Idle: session/prompt answers
  Cancelling --> Idle: prompt settles\ncommitted = false
```

### Send

`Send` is the only path that starts a turn. It runs in this order:

1. Reduce the turn input to plain prompt text. Inline images are
   `Rejected(Unsupported)` instead of being dropped; staged files and remote
   references are appended as `@path` mentions the agent reads itself; empty
   text is `Rejected(InvalidRequest)`; the text is clamped to the message
   budget.
2. `ensure_session_loaded` (see below).
3. Reject with `Busy` when the session already has a running turn. Otherwise
   reserve the turn, clear the streaming blocks and tool cards, and mark the
   session running.
4. Commit the user message with `delivery_id = request_id`, the deterministic
   id `acp-msg:<session>:<ordinal>`, and the attempt id
   `acp-turn:<session>:<seq>`.
5. Publish the committed `HistoryBatch`, `Live::Started`,
   `RunPhaseChanged(true)`, the activity-level run phase and `SessionUpserted`.
6. Spawn `session/prompt` in the background and return
   `Confirmed(Receipt)` with native receipt `acp-prompt:<seq>` and
   `message_id`/`source_locator`/`projection_id` set from the committed user
   message.

The hard contract is that the receipt's `message_id` is exactly the committed
user message's id, and that `Send` never waits for the agent turn: it blocks
only long enough to reserve the turn and publish the user bubble, while a
background task writes the prompt frame and awaits the answer. A Hub RPC budget
is therefore unrelated to how long an agent runs.

### Turn sealing and `stopReason`

When `session/prompt` answers, the turn is sealed exactly once.

Settlement is **queued onto the connection's own dispatch loop** rather than run
on the task that awaited the response. The reader task and the dispatch loop run
concurrently, so a prompt response can resolve while earlier `session/update`
frames are still queued; sealing first would publish `Live::Ended` ahead of the
last chunks and drop them from the committed message. Posting the settlement to
the same FIFO queue makes it observe every frame that preceded the response.
(The real-agent probe caught exactly this: a two-chunk turn lost its second
chunk before the fix.)

The seal itself:

1. The turn's aggregate text and reasoning become one assistant history row
   carrying `origin_attempt = <attempt>`, emitted only when the turn produced
   at least one block.
2. A stop-reason notice is appended when the reason truncated or failed the
   answer.
3. `Live::Ended { committed }` and `RunPhaseChanged(false)` are published, then
   `TurnEnded` and the activity run phase.
4. Any approval still pending for the session is settled as `cancelled`, and
   `ApprovalResolved` plus `AttentionChanged` are published.

| `stopReason` | Committed | Notice |
| --- | --- | --- |
| `end_turn` | yes | none |
| `max_tokens` | yes | category `max_output`, state `reached`: "The agent stopped at its output token limit." |
| `max_turn_requests` | yes | category `turn`, state `reached`: "The agent stopped after reaching its turn request limit." |
| `refusal` | yes | category `turn`, state `reached`: "The agent declined to continue this turn." |
| `cancelled` | no | none |
| missing or unrecognized | yes | none — the agent answered the prompt request, so the attempt is no longer live |

A failed prompt still seals the turn with a readable notice and
`committed: false`, so a client is never left in "working…": a JSON-RPC error
reports "The agent rejected this turn." (or the sign-in hint for an
authentication error), a closed or broken transport reports that the connection
ended, a deadline reports that the agent did not answer in time, and a protocol
error reports its detail. A user interrupt forces `committed: false` even when
the agent reports `end_turn` for partial output.

### Lazy session loading

`read_history`, `read_history_at`, `watch`, `Send`, `models` and `SetModel` all
call `ensure_session_loaded` first, so no RPC is aimed at a session this
connection has not loaded or created:

- a session created on this connection is already loaded;
- when the agent does not advertise `loadSession`, the local window is the only
  truth and the session is marked loaded without an RPC;
- otherwise one `session/load` runs per session per connection under a
  per-session `load_lock`, with the `cwd` the agent itself reported (falling back
  to the configured default, then `$HOME`/`%USERPROFILE%`);
- replay chunks fold into history silently — they never emit `Live` updates —
  and are committed in order as user, assistant and tool rows;
- `session/load` answering `-32601` also falls back to the local window instead
  of failing every later read, and an authentication error maps to
  `Unauthorized`.

### History window and cursors

The window is bounded per connection: at most 500 retained rows per session and
64 cached sessions, with the least recently used idle session evicted first; a
running session is never evicted. Every text field (message text, reasoning,
tool summary, notice summary, tool result text) is clamped to 64 KiB at a
character boundary and marked `…[truncated]`.

A repeated tool update appends a new row that reuses the tool card's message id.
The cursor therefore always advances (the watch layer deduplicates batches by
cursor), while a page read collapses the history to one row per message id: the
newest content at its newest position.

Cursor grammar:

| Cursor | Meaning |
| --- | --- |
| `seq:<n>` | The newest committed ordinal of a cut; the watch baseline and the head of every page. An empty session is `seq:0`. |
| `acp:<cut>:<before>` | An exclusive older bound used to page backwards inside one cut. |
| `history-start` | Sentinel: read forward from the oldest retained row. |
| `history-end` | Sentinel: read backward from the newest retained row. |

A forward read at `cursor = seq:k` with `cut = seq:c` returns the rows with
`k < ordinal <= min(c, head)`, oldest first, a `head_cursor` of `seq:<c>` and a
`next_cursor` of `seq:<last>` while more rows remain. A read with no cursor (or
`history-end`) returns the newest `limit` rows and an
`acp:<cut>:<before>` cursor while older rows remain; `complete: true` and no
`next_cursor` mean the oldest retained row was reached. A cut is clamped to the
current head, and an invalid cursor is a `Protocol` error. The adapter never
emits `HistoryReset`: committed history only grows or is paged, so
`SourceFeatures.history_exact` is true.

### Live tool activity

`tool_call` and `tool_call_update` publish a `HistoryBatch` immediately, not at
turn end, so a long-running tool is visible while it runs. The card is one
message id per native `toolCallId`, delivered as a `HistoryMessage` with role
`tool` and a `HistoryBlock::ToolActivity` block; Core merges revisions by that
id. The native stage list is `Preparation` then `Execution`, and the outcome is
`Unspecified` until a status settles it.

### Interruption

`Interrupt` requires a running turn; on an idle session it is a definite
`Rejected(Conflict)`. It sets the session cancelling and writes the
`session/cancel` notification; pending permissions of that session are answered
`cancelled` *immediately* (ACP v1 requires it, and waiting for the prompt would
deadlock an agent blocked on the reply); the agent then settles the outstanding
`session/prompt` request with `cancelled`, and the normal sealing path commits
the partial turn as `committed: false`. A failure to write the notification is
`Unknown`, because the native effect may or may not have begun.

## Approvals

`session/request_permission` registers one pending entry before the owner is
told anything. The entry holds the upstream JSON-RPC request id, a monotonically
increasing `version`, the session and turn, the tool name and call id, a
`native_guard` digest over session/call id/native id/version, the agent's
options, and an expiry (24 h by default). Its Hub-facing `native_id` is
`whalerein/acp/approval-id/v1:<digest>`.

- `approvals` returns the unexpired entries, optionally scoped to one session,
  oldest version first.
- `resolve_approval` is single-winner: it removes the entry and replies to the
  upstream request only when the guard and version match. A second submission,
  a stale view or a foreign request is `Rejected(Conflict)`; an entry past its
  TTL is dropped and reported as `Rejected(Expired)`.
- `Decision::Approve` selects the first `allow_once` option, then the first
  `allow_always` option, and is `Rejected(Conflict)` when the agent offered
  neither. `Decision::Reject` selects `reject_once`, then `reject_always`, and
  replies with the `cancelled` outcome when neither exists.
- When a turn ends, its remaining pending entries are settled with the
  `cancelled` outcome, publishing `ApprovalResolved` and `AttentionChanged`.
  Dropping the connection settles the whole table the same way as a best-effort
  background write. A permission request that arrives during a `session/load`
  replay is answered `cancelled` immediately and never entered in the table (a
  replayed turn is history; asking the owner to approve a tool that already ran
  would be a lie).
- Expiry is separate from settlement: an entry past its TTL is dropped by the
  next pending read (or by a late decision, reported as `Rejected(Expired)`),
  and expiry does not itself send the agent a reply. An entry still registered
  when its turn ends or the connection drops is settled as `cancelled`.

## Capabilities and feature advertisement

The connection advertises eleven operations:

`ListSessions`, `CreateSession`, `ReadHistory`, `ReadState`, `Watch`, `Send`,
`Interrupt`, `ListModels`, `ReadModel`, `SetModel`, `Approve`.

`ReadHistory` is advertised even when the agent cannot replay a persisted
session, because the local window still answers it truthfully. Deliberately not
advertised: `ListInstances`, `Fork`, the `Queue*` mutations, `AnswerQuestion`,
the `Attachment*` operations, `ListComposerCommands`, `ReadMessageReply` and
`Wait`. ACP has no such verbs, and the adapter returns `Unsupported` from
`execute` for every command it does not implement instead of fabricating a
result.

`SourceFeatures` describes the projection rather than the transport:

| Feature | Value |
| --- | --- |
| `live_text`, `live_reasoning` | true |
| `tool_activity` | true |
| `conversation_notices` | true |
| `history_exact` | true (deterministic ids and cursors, no resets) |
| `attachments` | false |
| `questions_read`, `questions_answer_continued` | false |

Consequences: an inline image send is a definite `Rejected(Unsupported)`, a
file or remote reference becomes an `@path` mention rather than an uploaded
object, a steer is delivered as an ordinary prompt (and still hits `Busy` while
a turn runs), and `models()` returns `Unsupported` when the agent exposes no
model list.

## Failure classification

| Condition | Result |
| --- | --- |
| Agent is not signed in (handshake, `session/new`, `session/load`, `session/list`, `session/set_config_option`/legacy `session/set_model`) | `AdapterError::Unauthorized` |
| Agent is not signed in during `session/prompt` | Turn notice "Sign in to the agent before sending a message.", `committed: false` |
| Launch, handshake, protocol-version gate or missing working directory fails | `AdapterError::AttachmentRejected` |
| Agent lacks an optional verb | `session/list` and `session/load` fall back to the local window; a missing model selector falls back to legacy `session/set_model`, then `Unsupported`; a missing `thought_level` option is ignored |
| A turn already runs on the session | `Rejected(Busy)` |
| Interrupt on an idle session, second approval resolution, approve without an allow option | `Rejected(Conflict)` |
| Approval past its TTL | `Rejected(Expired)` |
| Unknown session | `Rejected(NotFound)` |
| Empty prompt | `Rejected(InvalidRequest)` |
| Inline images | `Rejected(Unsupported)` |
| Fork, queue or attachment command | `AdapterError::Unsupported` |
| `CreateSession` with a workspace or preset, or with `preferred_session` | `Rejected(Unsupported)` or `Unsupported` |
| Stream closed, IO failure or a request deadline | `AdapterError::Transport` with the redacted stderr excerpt, except a turn, which seals with a failed notice |
| Malformed or unknown frame | `AdapterError::Protocol`, or the stream closes |
| A cancel notification or approval reply cannot be written | `Unknown`; never retried automatically |

Ordinary requests use a 30 s budget, the launch handshake 20 s and a
`session/load` replay 120 s. A prompt has no adapter deadline by default,
because an agent turn is bounded by the owner rather than by the transport; the
Hub can configure one. A request deadline fails only that request: it does not
close the stream, and its correlation entry is discarded so a late answer is
dropped instead of surfacing on a later request.

A crashed agent closes the stream and fails its outstanding prompt almost
simultaneously. `watch` and `watch_activity` therefore keep forwarding for one
second after the stream closes, so the sealing events (`HistoryBatch`,
`Live::Ended`, `RunPhaseChanged(false)`) reach the client instead of being
swallowed by the very failure that produced them. After that grace the watch
ends, `is_closed()` reports the closed stream, `probe_live()` is false and
ordinary calls fail fast with `Transport`.

The child is spawned with `kill_on_drop(true)`. Dropping the connection closes
the correlation table, best-effort settles outstanding approvals as `cancelled`
and reaps the process, so disabling the owner's switch, detaching or quitting
the Hub never leaves an orphan speaking ACP.

## Verification

Unit suite (the repo gate enforces 90% per crate):

```sh
./repo test hub-acp --coverage
./repo check hub-acp
```

The unit tests in `host/adapters/acp/src/tests.rs` cover the Antigravity probe
order (environment seam, `$PATH`, official install directory, Windows
`%LOCALAPPDATA%` and `.exe`), non-executable paths, the built-in profile
identity, the custom-file schema and permission refusals, protocol decoders and
every `session/update` variant, tolerant field shapes, stop-reason commitment
and notices, authentication-error recognition, history cursors and paging, the
500-row window and 64-session LRU, text truncation, approval option mapping and
guards, expiry and draining, JSON-RPC correlation, timeouts, malformed frames,
stderr redaction and a real child round-trip over stdio.

`host/adapters/acp/tests/contract.rs` drives the real `AcpAdapter` against
`tests/fixtures/fake_acp_agent.rs`, a real ACP v1 child process speaking
newline-delimited JSON-RPC over real stdio. Nothing inside the adapter is
mocked; the fixture logs method names and non-content parameters only, never
prompt text. The ten product paths are:

1. **Discovery and lazy start** — `discover()` reports Antigravity with
   `live: false` and starts nothing; `attach()` spawns the child and completes
   one `initialize` handshake; a device with no `agy` and no custom file has no
   ACP row.
2. **Session creation and `cwd` passthrough** — `create_session(cwd)` sends
   `session/new` with that `cwd`, the session appears in the inventory, and a
   client workspace is refused as unsupported.
3. **Send, streaming and no duplicate bubble** — `Send` returns a confirmed
   receipt, text and reasoning deltas arrive, the assistant turn is committed,
   `RunPhaseChanged(false)` closes it, and the receipt's `message_id` equals the
   committed user message id.
4. **Incremental catch-up and backward paging** — a real `seq:<n>` baseline read
   returns the new rows with no `HistoryReset`; one-message backward pages
   reconstruct the same ids with no duplicates or gaps; sentinels and cuts
   behave as documented; an invalid cursor fails.
5. **`session/load` replay and `ensure_session_loaded`** — an unloaded old
   session loads exactly once with the agent-reported `cwd`, the replay emits
   no `Live` update, ids are `acp-msg:<session>:<ordinal>`, later reads and
   `SetModel` do not load again, and a second connection replays the same ids.
6. **Approval (approve)** — the request reaches `watch` and `approvals()`,
   approval replies `allow_once`, the tool card settles as succeeded, and a
   second resolution is a conflict.
7. **Approval (reject) and partial stop reasons** — rejection replies
   `reject_once` and empties the pending list; `max_tokens` and `refusal` commit
   readable notices.
8. **Busy protection and interrupt** — a second send during a live turn is
   `Busy`; `Interrupt` sends `session/cancel` and ends the turn as
   `committed: false`; interrupting an idle session is a conflict.
9. **Model selection and the activity stream** — the catalog comes from the
   canonical `category: model` selector with the thought-level efforts,
   `SetModel` sets the model selector and then the effort selector with
   `session/set_config_option`, state reflects both, and `watch_activity`
   reports run phase, attention and turn end. A legacy agent without a model
   selector is covered by a separate case that asserts `session/set_model`.
10. **Subprocess crash and cleanup** — a crash mid-turn seals the turn as not
    committed, a closed transport fails fast instead of hanging, and dropping
    the connection reaps the child.

Four additional paths pin the edges: an unauthenticated agent maps to
`Unauthorized`; an agent without `session/list` falls back to the local
inventory; an agent without `session/load` keeps an empty local window; and
unsupported commands, inline images and empty prompts are refused.

The contract suite never contacts a real Antigravity installation; the fixture
speaks the same wire protocol. `examples/real_agent_probe.rs` is the manual
tool for a real agent: it drives discover, attach, inventory, create, an
optional turn and optional approval resolution (`allow`/`reject`/`none`),
printing structural facts only. Three real agents have been exercised with it:

| Agent | Verified |
| --- | --- |
| **Gemini CLI 0.74.1** (`gemini --acp`, signed out) | handshake and capability decoding, `sessionCapabilities.list` absent, `-32601` inventory fallback, `-32000` → `Unauthorized`, `kill_on_drop` reaping within ~400 ms |
| **ACP reference agent** (canonical Rust SDK example) | a complete turn: create, send, streamed chunks, `end_turn`, committed assistant row, no chunk lost, deterministic seeding when `loadSession` is absent |
| **Canonical-SDK permission agent** (small agent written on the official SDK) | `session/request_permission` round trip: our reply is accepted by the SDK's own deserializer for both approve (`allow_once`) and reject (`reject_once`), then the turn seals committed |

A full real turn with **Antigravity itself** still needs a signed-in `agy`
release; the design's Antigravity preset remains unexercised on this machine.

## Current limits

- **ACP v1 only.** A different `protocolVersion` is refused at the handshake
  rather than tolerated, so a future protocol major version needs an adapter
  update.
- **Narrow product surface.** No attachments, fork, queue or questions, no
  composer catalog, and inline images are refused. Host-staged files and remote
  references become `@path` mentions, not uploaded objects.
- **History is an in-memory window per connection.** 500 rows per session and 64
  sessions are retained; a Hub or adapter restart starts empty and relies on
  `session/load` replay. An agent without `loadSession` exposes no older history
  at all.
- **No server-side message ids.** ACP `session/update` carries none, so the
  adapter assigns `acp-msg:<session>:<ordinal>`. The ids are stable across
  replay of the same conversation but are not shared with another ACP client.
- **Prompts have no adapter deadline by default.** An agent that never answers
  keeps the turn running until the child dies or the Hub configures a
  `prompt_timeout`.
- **`session/list` pages through the agent's cursor, but one page is capped.**
  At most 200 sessions are projected per page; the agent's `nextCursor` is
  forwarded so the Hub continues paging.
- **Approval expiry has no native reply.** A pending permission is answerable
  for 24 hours by default. An entry pruned after its TTL is never answered
  natively; the next `approvals()` call publishes `ApprovalResolved` so a
  watching client drops the prompt instead of leaving it on screen., so that agent request stays open until the child exits; a later
  decision reports `Expired`. Entries still registered when the turn ends or the
  connection drops are settled as `cancelled`.
- **Windows behavior is unverified.** The probe understands
  `%LOCALAPPDATA%\agy\bin\agy.exe`, but the Unix permission checks are
  Unix-only and Windows process-lifetime and packaging behavior share the
  general Hub gap listed in [Hub architecture](hub.md#current-limits).
