# WhaleRein Hub

WhaleRein Hub is a native tray application that shares several locally
running agent instances through one Host identity. It is a Rust workspace:
`host/desktop` owns the tray and utility windows, `host/hub` owns the Host
service, and `host/adapters/*` own the product connectors. The Svelte
windows consume the public `ui` package.

Build and debug commands live in the
[Hub application README](../../host/desktop/README.md).

## Boundaries

| Component | Owns |
|---|---|
| `host/desktop` | Native tray, on-demand Hub, Advanced and Pairing windows, Cloud sign-in, relay reconfiguration, local owner view, and product UI extensions (`src/products.rs`). |
| `host/hub` | Authority-scoped checked set, instance registry, opaque session and approval identities, inventory reconciliation, durable command journal, per-instance isolation and dispatch. |
| `host/adapters/codex` | Codex App Server transport, thread/turn/item mapping, approvals and questions. |
| `host/adapters/app-server` | Product-agnostic [App Server Protocol v1](../specs/app-server-protocol-v1.md) client: discovery, handshake, fencing, normalized record mapping, health and installation, parameterized by a `ProductSpec`. |
| `host/adapters/dsh` | Thin `whalerein-hub-dsh` wrapper: the DSH `ProductSpec`, Cordis plugin install/layout and compatibility re-exports. |
| `host/adapters/opencode` | Thin `whalerein-hub-opencode` wrapper: the OpenCode `ProductSpec`, binary probe, global plugin-file install layout and compatibility re-exports. |
| `host/adapters/acp` | 1:1 stdio [Agent Client Protocol v1](acp-adapter.md) adapter: first-class Antigravity preset, owner-configured agents, turn/stream/approval mapping. |
| `host/adapters/jsonrpc` | Shared bounded line framing and request correlation for the local adapter protocols. |
| `host/plugins/dsh-app-server` | Cordis bindings, DSH normalization (App Server Protocol v1 history/live records) and the local DSH App Server endpoint. |
| `host/plugins/opencode-app-server` | Native OpenCode plugin: OpenCode message/part/permission normalization (App Server Protocol v1 history/live records and event-sourced approvals) and the local OpenCode App Server endpoint. |
| `host/plugins/app-server-kit` | Zero-dependency Node/Bun library shared by every App Server plugin: transport, runtime directory, fencing, idempotency, watches and approval arbitration. |
| `host/hub/src/adapter.rs` | The only contract between the Host and a product. |

The Host never dispatches on a product key. Adapters receive one exact native
command, approval or question and return confirmed, rejected or unknown. They
cannot see grants, the journal, public identifiers or tray types.

## Identities

`AuthorityId` names one Cloud account/workspace or Standalone installation.
Grants, the checked set, store consent, session aliases, approval aliases and
the journal are namespaced by it; switching authority cannot carry state over.

The Host owns a logical Agent for each product and durable profile key in
the current authority. The SQLite `agents` table replaces `instances` and has
a primary key on `(authority_id, agent_id)` and unique constraints on
`(authority_id, product, agent_key)` and `(authority_id, name)`. It records
`product`, `agent_key`, `name`, `profile`, `locator`, `state`, `created_at`,
`started_at`, `last_seen_at`, and the current `current_instance_id` and
`current_endpoint`, plus visibility and adapter capabilities. The Host mints
a UUIDv7 for new Agents. The runtime incarnation is a verified, in-memory
connection and the row holds its current metadata only.

The `agents` row also keeps internal `registration`, `endpoint_fingerprint`,
`store_kind`, `store_id`, `store_opt_in`, `capabilities`, `checked`, and
`visibility_generation`. Those fields bind session ownership, adapter scope
and route fencing.

The one-time schema transaction backfills each legacy registration into
`agents`, assigns a collision-free name, preserves every grant's existing
permissions verbatim, and drops `instances`. Before migrating an existing
database, startup writes and checks a private SQLite backup beside the live
database. A failed backup, unsupported schema version, or failed backfill
aborts startup. The transaction leaves the prior schema intact if any
migration step fails.

The DSH App Server supplies a profile-shared `profile_id` as `agent_key` and a
per-process `incarnation_id`. The generic [App Server
adapter](../specs/app-server-protocol-v1.md) discovers endpoints (Unix sockets or
Windows named-pipe pointers) in the product's runtime directory, identifies the
product, profile and home from `initialize` (which also pins the expected
`projection`), and multiplexes RPCs, watches, approvals and attachments on one
connection; closing the connection or failing heartbeat takes the incarnation
offline as a unit. The DSH and OpenCode plugins normalize native events into App
Server Protocol v1 records before they reach this connection, so the adapter
relays normalized conversation, live and turn-outcome frames rather than
interpreting native payloads. Hub can install or repair
`@whalerein/dsh-app-server` via the DSH plugin manager, accepts independent
protocol-v1 installations, and withholds sharing if a legacy approval plugin
conflicts with it. Switching from the legacy plugin creates a new durable
`profile_id` (and therefore a new logical Agent). Codex derives `agent_key` from
its durable profile root. Unverified profiles report `identity_unstable` locally
and cannot be shared. See [DSH App Server](dsh-plugin.md#dsh-app-server) and
[OpenCode App Server](opencode-plugin.md#opencode-app-server).

OpenCode derives `agent_key` from the canonical workspace directory it serves:
the OpenCode plugin is installed once into the global OpenCode config directory
and runs once per directory instance, so each open workspace is its own Agent
(`OpenCode · <workspace>`). The Hub copies the plugin file during install and
upgrade (no package manager or profile store), reports that an OpenCode restart
is required, and declares the product unsupported on Windows in this release.
The Hub never launches OpenCode: the Agent is online exactly while an OpenCode
directory instance is running. OpenCode has no native permission inventory, so
its approvals are event-sourced from the moment the plugin starts and an
approval raised before that is not recoverable. See
[OpenCode plugin](opencode-plugin.md#known-limitations).

ACP is one product with a 1:1 stdio connection: the Hub owns exactly one agent
child per attached ACP profile, and the agent multiplexes its sessions over that
single stream. The adapter derives `agent_key` from the durable profile id (the
built-in `antigravity` preset or the owner's `acp-agents.json` id) and reports
profile `Antigravity` or the entry label. The adapter is registered
unconditionally and starts nothing until the owner enables the switch; the child
belongs to the connection (`kill_on_drop`), and a device with neither `agy` nor a
configured entry has no ACP row. See [ACP adapter](acp-adapter.md).

Agent names are `DSH · <profile>`, `OpenCode · <workspace>`,
`Codex · <display label>` or `ACP · <profile>`. The Host removes control
characters, collapses whitespace, limits each display segment to 64 characters,
and uses `default` for an empty segment. Existing names keep
their collision suffix when another Agent is disabled or explicitly forgotten.
Disabling or restarting retains the Agent ID and established name. An
explicit owner forget removes the mapping after sharing is disabled.

When a different incarnation attaches for the same Agent key, the Host probes
the prior connection before replacing it. More than one confirmed-live
incarnation produces `conflict`, suspends selection and routing, and closes
remote watches for that Agent. One confirmed-live survivor restores `ready`
with the original Agent ID. Each session records its owning Agent. Public
session, approval, and question IDs remain opaque Host-generated aliases.

The remote catalog projects `agent_id`, `name`, `product`, `profile`,
`status`, `conflict`, `sessions`, `clients`, `last_seen_unix_ms`, and the
optional `current_instance_id`. The conflict flag is derived from the Agent
state. The local owner can see the current incarnation's endpoint kind and
observation start time. The application supervisor refreshes session inventory
for checked, connected Agents after attachment and every 15 seconds. Each
refresh is scoped to an Agent and its visibility generation, with bounded
concurrency and retention of the last complete inventory on read failure.
Partial pages add or refresh the rows they observed and keep prior unobserved
rows marked stale; only a completed page replaces membership.

Clients send `agent_id` on `CreateSession`, `ListModels`, and
`GetHostCapabilities`. An empty Agent ID returns `invalid_argument`, an
unknown one returns `not_found`, a conflicted Agent returns `conflict`, and
an offline Agent returns `unavailable`. Queries and creation stay scoped to
the named Agent. A preferred session for creation is an existing public ID
on that Agent. Hub checks it against the current visible inventory before
passing its native ID to the adapter. DSH decides whether the existing
session is eligible for reuse and can return a new session instead. An
adapter without preferred-ID support rejects that request before creating
anything. The transport wire rules are in [Wire contract](../../proto/v1/WIRE.md).
Codex has no workspace selector on `thread/start`, so a `CreateSession`
carrying `workspace_id` is rejected as `unsupported` at the adapter boundary
rather than silently ignored or reinterpreted as a `cwd`; see the
[Codex App Server adapter](../codex-app-server.md). ACP has no workspace,
preset or preferred-session concept either, so a request that carries one is
rejected the same way.
`SelectSessionModel.instance_id`, when present, must name the Agent that owns
the session: a checked but different Agent is a scope denial, while an unknown
or unchecked Agent is unavailable. A matching or absent selector keeps the
session-target behavior.

DSH committed events use the Source cut produced by the DSH plugin (App Server
Protocol v1 `history.batch` cursors) as their cursor boundaries. The plugin
publishes its opening cut as `session.watch.baseline_seq` and sends
`history.batch` frames that advance from the previous cursor. A reverse history
read at that cut echoes the same position and returns a separate token for the
next older page. Hub asks Core for a fresh snapshot when a forward range cannot
be established, so recovery does not try to interpret a live cursor as an
older-page token.

## Admission order

For a routed operation, the Host checks:

1. protocol and routing version;
2. the device grant and the operation's classified right;
3. the checked instance and its visibility generation;
4. the adapter's advertised capability;
5. the session alias, scope proof and incarnation.

For a control operation whose result is needed for recovery, lifecycle or a
receipt, the Host then durably admits the operation, re-checks the incarnation
fence and invokes the adapter once. A transport loss after invocation is
recorded as unknown and is never retried; reconciling an admitted row after a
restart returns unknown. A post-invocation failure to persist the terminal
outcome is likewise reported as unknown/unavailable—never a definite
failed/rejected result and never a fabricated in-progress state—because the
native effect may already have been applied; a Fork in that state surfaces the
`UNKNOWN` lifecycle receipt with its parent reconcile key, and the admitted row
remains the duplicate fence. After such a failure the row stays `admitted`, so a
later duplicate submission or `GetCommandResult` reports `host_accepted` (not
`unknown`) until a restart or explicit recovery promotes it; a client that lost
the immediate uncertain reply and only polls should rely on its bounded retry
budget rather than treating that lookup as a terminal answer. On open, while
holding the single-writer state lock
and before authority activation or any dispatch, the Hub reconciles every
durable `admitted` row to `unknown` with the restart detail. The same startup
pass releases approval and question alias reservations taken by an interrupted
admission (`decision`/`outcome`/`decided_at`, `answered_at`/`outcome`), so a
still-pending native request is listed and answerable again; the adapter still
re-checks its private native guard before applying a new decision. A Fork
recovered as unknown through
`GetCommandResult` carries the same `NATIVE_OUTCOME_UNCERTAIN` lifecycle receipt
and stored parent reconcile key as the original reply; an uncertain Create stays
generic because it has no parent identity. The durable result allowlist is
limited to content-free
control metadata: `CreateSession`, `Fork`, `Send`, `Interrupt`, `SetModel`,
`Approve`, `AnswerQuestion`, queue edits and attachment open/close handles.
The shipped `OpenAttachment` request is routed as a query to
`HostRouter::attachment_open`; `OperationKind::AttachmentOpen`/`Close` journal
rows are reachable only through programmatic `Hub::dispatch`, not the current
query path.

Safe query/read operations — history pages, message-reply evidence, runtime and
model state, catalogs, pending queue snapshots and attachment pulls — are not
journaled. They run against the source and return their result on the correlated
reply channel; a retry after channel loss re-executes the read, including with
the same `request_id`/operation id, instead of replaying stored conversation,
queue or attachment content. Rejections return their canonical receipt without
creating a durable row. Recovery and command-result reads ignore legacy
non-control journal rows, and schema migration 14 scrubs any legacy
content-bearing results while preserving control recovery rows.

Attachment sends (`session.send` with uploaded, inline or remote files) are
journaled under a pre-resolution request digest over the canonical wire
`SendMessage`, so a retry recovers its committed receipt before re-fetching
relay objects or re-resolving workspace paths. Rows written by an N-1 Hub
instead store `operation_digest` over the resolved `Deliver` payload. On a
digest mismatch the Host reconstructs that deterministic legacy payload from
wire and staging metadata without fetching uploads or writing staged bytes and
recovers the same committed receipt when it matches; when the legacy payload
cannot be reconstructed it falls through to normal resolution and compares the
resolved digest. A payload that matches neither the new nor the legacy digest
is still `payload_digest_mismatch`, and no recovery path re-invokes the adapter.
Rollback direction: an N-1 Hub cannot verify a `hub-send-request/v1` row and
answers `payload_digest_mismatch` for retries of those sends; rolling forward
to the current Hub recovers the row without replay. Do not roll the Host Hub
back while new-style attachment-send retries may still arrive.

A duplicate command reports the durable journal state through an explicit
nonterminal result: an `Admitted` row answers outer `host_accepted` with error
`conflict` and detail "operation is still in progress", while an `Unknown` row
answers outer `unknown` with error `unavailable` and detail "operation outcome
is uncertain". The distinction lets Access defer the still-executing duplicate
(and keep its bounded retry lifecycle) while persisting a genuine terminal
unknown. `GetCommandResult` returns those states inside a successful outer
`HostResult`: an `Admitted` row's inner `CommandResult` carries
`status=host_accepted` and error code `unspecified`, while an `Unknown` row
carries `status=unknown` and `unspecified` (keeping `unspecified` lets Core
recognize a found unknown outcome instead of Host-unavailable). The
`conflict`/`unavailable` codes and detail text apply to duplicate-submission
replies, not to this lookup. Older Hosts use `unavailable` for both
duplicate cases, so Access treats their in-progress duplicate as terminal
unknown; a newer Host paired with an older
Access node records `host_accepted` as an intermediate state. Upgrade Access
and Host together for the in-progress duplicate behavior.

Approvals are bound to one instance, incarnation, public session and native
request. The Host Hub verifies the `whalerein/v2/approval` digest and expected
version over public ids and reviewed facts before admitting a decision; the
adapter keeps and rechecks its private native guard.

## Cloud sign-in and relay lifetime

Hub starts with Cloud selected. It opens the system browser for an OIDC
authorization-code request with PKCE. A temporary listener on an assigned
IPv4 loopback port validates the callback state. Hub exchanges the code
through the Account Service and stores the resulting Cloud App session in
the OS credential store by installation and environment. Cloud enrollment and credential replacement use the
[direct Hub contract](external-account-protocol.md#direct-hub-enrollment).
The Account Service must implement that contract before this client can
enroll against it.

An authority change stops the previous WebSocket task and fences it before
starting another. The Hub process, local Agent adapters and SQLite registry
survive the transition. Standalone uses the explicit server profile saved by
enrollment; no relay address and no process environment is involved.
Sign-out stops Cloud transport before requesting Host disable. When
disable cannot be confirmed, Hub clears its local credentials and shows
a native warning. The stored Cloud credential is deleted first: if the OS
credential store refuses deletion, sign-out returns that error before any
in-memory, transport or remote state changes, so the owner stays signed in and
can retry after unlocking the store.

## Tray lifetime

Closing a window destroys its WebView. Quitting Hub stops remote admission,
detaches watches and releases the Host state lock. Independently owned agent
processes keep running; Hub never stops or restarts them on exit.

The tray exposes **Keep awake while sharing**. While it is enabled, the selected
service is ready (Cloud account signed in or Standalone server enrolled) and at
least one Agent is checked and shared, Hub holds an idle-system sleep assertion
(macOS `PreventUserIdleSystemSleep`; Windows process-scoped
`PowerRequestSystemRequired`) and marks the tray tooltip. Display sleep and
manual sleep are unaffected. Toggling the preference off, signing out, unsharing
or unenrolling, quitting, or dropping the last shared Agent releases the
assertion. The preference is saved before it is applied; a failed save leaves
memory and OS state unchanged.

Hub posts native owner notifications for shared-Agent faults (`conflict` or
`identityUnstable` after a 2.5 s debounce, once per episode, re-armed after
recovery or unshare). Pairing has no approval queue to notify: the Pairing
window itself admits the scan while it is displayed. Reopening the app opens
Settings. Notification permission denial is cached for the run.
The Agent section of the tray menu always ends with **Refresh agents**, in both
the inline list (up to four Agents) and the submenu form, so discovery can be
re-run from the tray regardless of how many Agents are currently known.
See the [Hub application README](../../host/desktop/README.md#tray-behavior).

Damaged identity or state files are preserved rather than silently regenerated;
startup failures that can be represented without aborting setup surface through
the Settings error state (an interactive launch opens Settings while autostart
stays in the tray). Recovery choices are documented in the
[Hub application README](../../host/desktop/README.md#damaged-state-and-startup-errors).

Hub discovers Agent profiles, but enabling sharing does not launch every Agent
instance. The selected DSH profile owns its lifecycle, including loading its
App Server at startup; enabling a DSH Agent only attaches to the endpoint the
profile already exposes.

### Local Codex App Server

Codex has no shared daemon requirement. Hub uses the user's own profile
(`$CODEX_HOME`, falling back to `$HOME/.codex`) and, when the owner turns the
Codex switch on, lazily starts its own private
`codex app-server --listen stdio://` child with that home. The child belongs to
the Hub connection (`kill_on_drop`): turning the switch off releases the live
connection and reaps the process, a child that exits makes the connection
closed and the runtime supervisor attaches a fresh one for an enabled Agent,
and quitting Hub leaves no child behind. Nothing is started before the switch
is enabled.

Hub Settings shows Codex exactly like DSH: a normal remote-control switch with
no setup wizard. A missing or too-old `codex` binary reports the install state;
a profile that exists but is not signed in reports a prompt to run
`codex login` or sign in to Codex Desktop. Existing Agent IDs and display names
remain durable because the profile identity is derived from the Codex home,
which is stable across the first login.

Inventory and history reads never resume a thread: session inventory and
history use
`thread/list`/`thread/read`/`thread/turns/list`, so the child never takes over a
thread Codex Desktop or the Codex CLI is using over the same profile.
`read_state` (including model selection) and writes
(send, interrupt, fork) resume the thread on demand and rely
on the protocol's own busy rejection instead of inspecting private rollout
files. Approvals and questions on this private child were triggered by Hub
turns, so the Hub answers them without cross-client ownership filtering.

An explicitly configured external `unix:`, `ws://` or `stdio:` App Server
remains an advanced owner configuration with its account pin and user-private
socket checks. See the [Codex App Server adapter](../codex-app-server.md) for
the protocol surface, settlement ordering and known gaps.

## Relay transport

`host/hub/src/transport/` implements the Host half of the relay (see
[Wire contract](../../proto/v1/WIRE.md)):

- one outbound WebSocket connection (no inbound listener) for `HostReady` (with
  Ed25519 authorization key and signed directory summary), requests, self-status
  and `HostResult` replies;
- Noise XX handshakes with pinned device keys, split-key channels, request/event
  AAD and replay windows;
- encrypted query/command dispatch into `Hub` (catalog, canonical
  `RuntimeSnapshot`, sessions, history, models, approvals, questions, watches,
  durable command recovery);
- ciphertext relay objects for oversized requests/results and attachments
  (`access-http` or `s3` with signed Host fetches);
- post-`FINISH` standalone pairing approval and generation-fenced revocation.

Outbound delivery uses two bounded per-connection lanes: a reliable 512-frame
control FIFO (`Event` watch/catalog events and `SessionAlert` signals) and a
dedicated best-effort live lane for previews (64 pending frames; a full lane
drops the oldest pending preview; text deltas are coalesced in the watch layer
before enqueue). The connection writer drains control first, so a preview never
queues a control frame behind it and a preview burst cannot fill the control
queue; previews are held until `HostReady` and any carried alerts are queued, so
a reconnect still writes `HostReady` first. Control-queue overflow is recorded
once as a bounded
`transport_outbox_overflow` transport diagnostic (log component `transport`,
event `outbox_overflow`, with no Host, device, route, session or payload field)
and recycles the connection; the `svc/alerts` lane keeps its own retention and
carry rules below. Other Host recycle causes (publish retry exhaustion, the
unacknowledged byte budget, ping/writer/publish-enqueue failures and keepalive
timeout) likewise record their own bounded `transport_*` diagnostics before
reconnecting (see [Current limits](#current-limits)).

The transport is composed from one persisted service profile:

- **Cloud** - the enrolled `RelayCredential` supplies the `wss://` endpoint, the
  Host bearer and the authority public key. The credential file is scoped to the
  Cloud environment and workspace, and the Cloud journey keeps its 100% HTTPS
  rule.
- **Standalone** - `service.json` stores the `StandaloneServerConfig`: the
  Access origin, the advertised `ws(s)://.../v1/ws` endpoint, the Host id Access
  registered, the display name, the opaque authority id, the one-time relay
  credential and an optional CA bundle path. The WebSocket client sends
  `Authorization: Bearer host:<hostId>:<relayCredential>`. The relay credential is
  redacted from every projection, log line and diagnostic export; only the
  owner-only `service.json` (`0600`) holds it. When a self-signed deployment
  imports a CA, the bundle is written to a generation file
  `standalone-ca-<hex>.pem` in the private state directory and `service.json`'s
  absolute `caPemPath` names it (profiles from older builds may still point at
  the legacy fixed `standalone-ca.pem`). Only `service.json` references the
  random generation filename, so back up or restore the whole Host state
  directory (or resolve `caPemPath`) rather than a fixed CA filename. An older
  binary reads `caPemPath` generically and still loads generation-backed
  profiles.
- **Un-enrolled Standalone** - Standalone is selected but no server is bound: the
  relay stays idle and pairing refuses instead of minting a local link.

No `WHALEREIN_HUB_*` value configures the transport. A `service.json` written by
an older release (a `host:port` `standalone_relay`, optional env fallback) is
read back as a re-enrollment hint (`legacyStandaloneRelay`); the owner pastes a
new enrollment code, and the legacy field is dropped when the profile is saved.

## Session activity alerts

The Hub derives one desensitized session phase independently of any Device
watch and publishes a `SessionAlertSignal` to Access on every phase change, plus
a low-frequency `running` keepalive while a turn keeps running (see WIRE).
Detection is enabled only when the Cloud relay is composed; a Standalone Host
opens no background adapter watches. While Access is disconnected the
monitor releases its adapter watches, and on reconnect it opens a fresh silent
baseline rather than replaying transitions that happened during the outage.

For each active session of a checked, live Agent (online or stale), the monitor
opens its own adapter watch and installs an opening inventory baseline. If that
baseline read fails (or the run-phase read times out), the monitor retries it on
the 1 s tick until it succeeds; the recovered baseline is installed silently
unless a transition was already observed. A `Gap` re-baseline that fails is
retried on the same tick: while a previously announced attention alert is
pending the recovered inputs still pass through `observe` so an expiry or
resolution withdraws it, and otherwise the recovered baseline is installed
silently. The same tick reconciles the watch set with the session list and
refreshes pending approval/question inventory while attention is pending or
after a failed inventory read, because approvals and questions can expire by
TTL without a native event. A failed read is unknown, not zero, so it never
fabricates a withdrawal; the next tick retries it. Phase derivation follows the
client Core order: actionable approvals, then answerable questions, then a
running turn, then the last terminal outcome. The Codex adapter and the DSH
plugin emit one turn-level `live.ended` (committed or not) immediately before
`run_phase { running: false }`; the generic adapter relays those frames, and
`completed`/`failed` is derived from that last `live.ended` (a run phase that
ends without any `live.ended` is treated as `completed`). Per-attempt
settlements are not turn outcomes. See [DSH turn
outcomes](dsh-plugin.md#turn-outcomes) and [Codex App
Server](../codex-app-server.md).

`running` is emitted on a phase change and then refreshed by a low-frequency
keepalive: while the derived phase stays `running` with no pending attention,
the monitor re-emits the same phase every 25 minutes (below the one-hour Live
Activity stale window) from its existing 1 s tick, with a fresh `event_id` and
the next per-session sequence, and without any extra adapter read. A fresh
transition into `running` within 15 seconds of the last one is coalesced; a
`running` signal after an attention phase is the desktop-resolved withdrawal
and bypasses that window. Attention and terminal transitions are published
immediately. `pending_count` counts unexpired
approvals and, when the adapter supports question batches, answerable batches
whose content fits within `QUESTION_DETAIL_BYTES` (matching Core's
`ConversationStore`); legacy adapters without batch support fall back to
counting unexpired question items.

Signals enter the reliable 512-slot control outbox; live previews travel on a
separate bounded best-effort lane and cannot occupy control slots (see Relay
transport). When the transport is connected but its control outbox refuses a
signal because the queue is full (or closing), the transport recycles the
connection and the monitor retains the refused transition (bounded at 64) and
delivers it on the replacement connection, in order; an alert already accepted
by a recycled connection's outbox is likewise carried to the replacement
connection (bounded at 512) instead of being discarded with the old queue. An
alert handed to the connection writer but still queued behind a failed socket
write is returned to the carry buffer in order; the alert whose own write
failed stays at-most-once. An alert dequeued while an overflow is already
pending is carried rather than written to the connection being recycled. A
transition observed while no outbox is installed (the transport is already
disconnected) is not replayed; on reconnect the retained and carried
transitions are delivered first, then fresh watches install a silent baseline.
Rather than enter either buffer, a `running` keepalive is best effort: it is
dropped when no outbox is installed, when a real transition is already retained
ahead of it, or when the outbox refuses it, because a stale keepalive has no
value and must never displace an approval or terminal alert. A dropped keepalive
is not counted as a dropped transition.
While a retained transition waits, later transitions queue behind it so
per-session order is preserved. The retained-alert flush and a watch task's
direct enqueue share one queue lock across the remove→non-blocking-enqueue
step, so a newer transition cannot overtake the last retained signal while it
is being flushed. Access then forwards through its bounded per-pair queue,
which retains pending terminal
transitions ahead of newer state and retries attention/terminal deliveries once
(see WIRE and [Access](access.md#control-plane-heartbeat)). Central accepts a
signal at its durable `(workspace, event_id)` claim, so a timeout retry after
acceptance is an idempotent duplicate without a second fan-out; the fan-out
itself is at-most-once and not ordered per binding (see WIRE).

The overflow reconnect is recorded once as a bounded `transport_outbox_overflow`
transport diagnostic. `/metrics` exposes Host-side alert-lane counters with a
closed `disposition` label and no identifier:
`whalerein_hub_session_alerts_total{disposition="retained"|"carried"|"replayed"|"dropped"}`
(retained in the monitor buffer, carried in the transport recycle buffer,
handed to a replacement connection, lost to buffer eviction or a transport
gap, or writer-unattempted alerts discarded unsent by graceful shutdown —
the last plus transport carry, queued control outbox and monitor-retained
alerts, counted per alert and reported once with a bounded
`transport_shutdown_alerts_dropped` warning; the alert whose own write
failed remains at-most-once and is not counted as dropped) and
`whalerein_hub_session_alert_target_refresh_failures_total`. A failed
eligible-session read is logged and recorded as
`session_alert_targets_unavailable` (component `session_alert`, event
`targets_unavailable`); the existing release-then-reopen watch policy is
unchanged.

The wire has no idle or withdrawn phase, so a resolved or expired attention
alert on an idle session that never observed a terminal emits no withdrawal;
removing or unsharing a session also emits no withdrawal; and a transition
observed while the transport is disconnected or hidden by a source gap is not
replayed after reconnect (a transition observed while connected is retried
across the overflow reconnect, as above). See Current limits for these contract
gaps.

## Self-hosted Standalone enrollment

`whalerein-access enroll-host` mints a one-line
`whalerein://enroll?v=1&access=<origin>&token=<base64url-32-bytes>` code. The
Hub enrolls in three measured steps so a failure names its cause:

1. **transport** - the absolute origin answers HTTP and its TLS certificate is
   trusted. A self-signed deployment is reached with the CA bundle the owner
   imported during enrollment; that bundle extends the platform roots for
   enrollment, pairing invitations and the relay handshake. Certificate
   rejection is `tls_untrusted`, a timeout on a local-network address is
   `lan_timeout` and any other timeout is `connect_timeout`.
   The server address must be a bare `http(s)` origin (no credentials, path,
   query or fragment); see the
   [Hub application README](../../host/desktop/README.md#url-and-origin-validation).
2. **token** - one real `POST /v1/standalone/hosts/enroll` with the hybrid
   signature over `whalerein/v1/standalone-host-enroll-v1`, the 1984-byte hybrid
   public key and the fingerprint of that key. Access maps the failure to
   `token_invalid`, `token_expired`, `token_used`, `rate_limited` or
   `invalid_request`; the Hub re-derives the response `authorityId` from the
   origin, checks the echoed Host id and origin, refuses a plaintext WebSocket
   advertised for an HTTPS origin (`insecure_downgrade`) and validates the
   one-time relay credential before persisting anything.
3. **ws** - a real Host WebSocket handshake against the advertised relay with
   the issued bearer credential. Access rejects an unenrolled or disabled Host
   at the handshake; a reverse proxy that drops `Upgrade` answers plain HTTP.
   Both are `ws_upgrade_failed`, distinct from TLS and connection failures.

Only a fully passed run persists the profile and starts the relay. An enrollment
code is single-use and never persisted: a token step consumes it even when the
WebSocket check fails, so the operator mints a new code after fixing the proxy
or certificate. The enrollment modal is the single entry point for a server
address and a CA certificate; there is no separate CA-only command.

The selected mode is authoritative across the Cloud/Standalone switch. A
Standalone enrollment is a one-time server-issued secret, so switching to Cloud
keeps it dormant instead of deleting it, and switching back reuses it without a
new code. Renaming the Hub updates the persisted display name shown by the Hub
windows, and updates the live router directory so the next `HostReady` summary
carries the new name; Access persists the updated Host directory name. The
Settings UI validates input against the canonical 64-byte UTF-8 limit
(`DISPLAY_NAME_MAX_BYTES`), and the backend whitespace-normalizes, clamps to
the 64-byte `ENROLL_DISPLAY_NAME_LIMIT` on a UTF-8 character boundary and trims
any whitespace left at that boundary before persisting, showing locally, sending
in the enrollment request or reporting on `HostReady`. Local settings and the
Access directory therefore agree, including for legacy profiles clamped on
load; the UI shows the canonical value after a save. There is no separate
rename HTTP route. Disconnecting clears the binding, stops the relay and
removes the deployment CA bundle, leaving Standalone selected but un-enrolled.

## Presence and Standalone owner actions

The local-only owner view (`OwnerSnapshot`, visible in Hub Settings and Pairing
windows, refreshed while open and on focus) projects:

- **Agents**: summary counts of enabled Agents and connected devices, per-Agent
  name/profile/state/client count, and details with copyable stable `agent_id`,
  current `incarnation_id`, endpoint kind and start time.
- **Connections & paired devices**: live channels grouped by `device_id` with
  device-reported `display_name` and `platform` (stored on the grant), earliest
  open channel, latest activity, Agents, distinct session count and live watch
  count; the paired-device list also includes offline and revoked grants.
  Switching authority clears live channels and watches.
- **Disconnect vs Revoke**: disconnect closes active channels and watches while
  keeping the grant. Standalone revocation commits a local tombstone and
  generation fence *before* closing channels and clearing attachment handles,
  then durably retries a `(grant_id, grant_generation)`-signed
  `HostGrantRevocation` to Access so delayed retries never revoke a newly
  re-paired grant. Revocation stops a queue mutation if its adapter is still
  waiting on preflight. An in-flight mutation interrupted before the Host can
  record its receipt remains unknown. Host refuses re-pairing while an active
  local grant exists.
  Standalone has no account recovery; resetting Host state requires re-pairing
  all devices.

The Host persists `agent_count`, `connected_clients`, `summary_at_unix_ms` and
`route_generation` in `host_ready_summary` to keep signed `HostReady` summaries
monotonic across restarts. Access and Central evaluate freshness using their own
observation clocks.

Standalone pairing invitations are requested from the Access origin of the
persisted self-hosted profile with the deployment CA; the Hub refuses to begin
pairing while no server is bound or its relay is not composed, so it never
displays a local invitation that current clients cannot redeem. While that
window is open it registers the single-use invitation token hash with the
router; a verified Noise `FINISH` whose claim matches it is admitted
immediately as `approved_pending_commit` with the reserved `grant_id` (storing
scoped IDs, public key, credential/FINISH/invitation hashes, device
name/platform, expiry, state and generation), and the router tells the window
which device paired. Closing the window, cancelling or minting a new invitation
clears the registered hash; a `FINISH` for any other invitation is fenced with
`pairing_fenced` and creates no claim row, so no approval queue can fill up. A
Host composed without an owner UI keeps the manual path: `FINISH` stages a
`pending_approval` claim that the owner API approves or rejects. Admission
lets Access replay `COMMIT` across a temporary disconnect or Host restart;
rejection and expiry are terminal. Existing grants retain their permissions
verbatim through migration.

Privacy invariants: remote snapshots and directory responses carry counts only;
owner-local client identities and fingerprints never enter diagnostics or remote
summaries; Access sees ciphertext digests only for relayed objects; active and
rotated logs, SQLite and its pre-migration backup are owner-only (`0600`) inside
the private Host state directory.

## Current limits

- Codex App Server 0.130.0 has no authoritative pending-queue verbs. The
  0.172.0 schema was also checked: it stores queued items and emits a
  `ThreadQueueChangedNotification` but exposes no queue request methods, so an
  upgrade alone does not unblock AC-32. Its approval auto-review payloads are
  explicitly unstable and are not a review contract.
- Windows packaging and process-lifetime behavior are not verified.
- Host display names: the Settings UI validates against the canonical 64-byte
  UTF-8 limit (`DISPLAY_NAME_MAX_BYTES`), and the canonical name persisted,
  shown in the Hub windows, sent in the Standalone enrollment request and
  reported on `HostReady` is normalized, clamped to the 64-byte
  `ENROLL_DISPLAY_NAME_LIMIT` on a UTF-8 character boundary and trimmed of any
  whitespace left at that boundary; `HostReady`/Access apply the same trim.
  Local settings and the Access directory therefore agree for Standalone and
  Cloud (Cloud OS machine names are clamped to the same budget at
  `host_name()`/`enroll_display_name`, so Cloud enrollment, HostReady
  directory, Windows fallback and Cloud settings agree, and a long OS hostname
  is no longer rejected at Cloud enrollment). Codex session titles are
  separately truncated to 160 characters by the adapter.
- `Hub::recover` is not reachable from the transport: only tests call it.
  Startup reconciliation covers a crash or restart, but an in-process aborted
  approval/question dispatch followed by an explicit `recover` would still
  leave the alias reserved, because the journal row does not store the
  approval/question public id. Aligning `recover` with alias state needs the
  journal to carry that identity (schema follow-up).
- An uncertain approval/question outcome keeps the alias decided: an adapter
  timeout or unknown result records `outcome='unknown'` but leaves
  `decision`/`answered_at` set. If the native request is still pending,
  `Hub::approvals`, `Hub::questions` and `Hub::question` skip the alias and
  `sessions_needing_confirmation` ignores it until expiry or a later native
  event that resolves it; startup reconciliation clears only `admitted`
  reservations, not uncertain outcomes. The native guard makes a retry safe;
  whether an uncertain decision should reopen the card is a retry-policy
  decision.
- Legacy question fallback (adapters with `question.list` but no native
  question batches) emits a `question_stamp` with `revision: 0`, which WIRE
  treats as invalid for an available descriptor. `Hub::questions` and
  `Hub::question` expose only unexpired, unanswered, unresolved aliases, so a
  natively resolved or Hub-answered alias no longer reads back as open and
  answerable. The current Codex adapter and DSH plugin use the native batch path; a
  monotonic legacy revision needs a durable or reservation counter.
- Approval aliases follow the same pending-view and admission rule:
  `Hub::approvals` skips an alias with a recorded `outcome` (including a native
  resolution that leaves `decision` empty), and approval/question dispatch
  guards plus the atomic admission SQL refuse a stale decision or answer once
  `decision`/`answered_at` or `outcome` closes the alias. `Hub::approval` keeps
  a known stale card readable for the terminal projection. `GetApproval`
  projects, in order: a definitive non-confirmed settlement (`rejected`,
  `denied`, `failed_before_dispatch` or `resolved`) as `UNAVAILABLE` with an
  `UNSPECIFIED` decision even when a device decision was recorded, so a native
  call that refused or did not honour the request never reports the requested
  `APPROVED`/`REJECTED`; otherwise a recorded `approve`/`reject` decision as
  `APPROVED`/`REJECTED` (this includes `confirmed` and in-flight `admitted`
  outcomes, `unknown`, legacy rows without an outcome, and a decided row whose
  wall-clock expiry has passed); otherwise another terminal outcome as
  `UNAVAILABLE`; otherwise an expired alias as `EXPIRED`; otherwise `PENDING`.
  A recorded decision still wins after expiry or an `unknown` outcome when no
  definitive settlement was recorded; whether that should become terminal
  expiry is an owner decision.
- If the previous process applied an approval or question decision natively but
  stopped before recording the journal outcome, startup release reopens the
  alias as pending while the native request is gone. `Hub::approvals` lists
  only native pending requests, but `sessions_needing_confirmation` counts the
  alias until expiry or an unrelated native event; a native reconciliation
  pass would close this phantom-alias window.
- **Session-alert withdrawal has no idle phase.** An idle session that never
  observed a terminal has no derived phase, so resolving or expiring its
  attention alert emits no `SessionAlertSignal`. When a prior terminal was
  observed, resolution instead re-emits that stored terminal phase, which Cloud
  treats as a fresh completion/failure event and can notify again. A
  `SessionWithdrawn` event, target removal or unshare also emits no withdrawal
  (target removal aborts the watch; no shipped adapter currently emits
  `SessionWithdrawn`, so removal/unshare is the reachable path). A remote card
  or alert then stays until another transition or the Cloud binding expiry (the
  iOS stale hint is one hour; the binding expires after eight). There is no
  clean Hub-only fix inside the current wire: emitting `running` for
  attention-to-idle leaves an active-turn card, and emitting a terminal for
  removal fabricates a completion/failure notification (Cloud alerts on every
  non-running phase and ends the Live Activity only for a terminal phase). The
  fix is a proto + WIRE + Access + Cloud + Hub decision: add an explicit
  idle/withdrawn (activity-ended) signal or an `end`/`withdraw` flag that clears
  the attention state and ends the Live Activity without an APNs alert, and have
  Hub emit it when a previously announced attention phase derives idle, on
  `SessionWithdrawn`, and on target removal/unshare.
- **Transitions observed while disconnected or hidden by a source gap are not
  replayed.** The monitor detaches watches when Access disconnects and starts
  fresh watches from a silent baseline on reconnect; transitions retained or
  carried from an overflow reconnect are delivered before that baseline (see
  Session activity alerts), but a transition that happened while disconnected or
  missed in a gap is not announced. A failed `Gap` re-baseline is now retried on
  the monitor tick, and a previously announced attention alert still withdraws
  from the recovered state. An approval raised during the outage gets no alert,
  and a withdrawal during it is not sent, so the card can remain until another
  transition or binding expiry. Reconnect reconciliation (persist the last
  delivered phase and emit a reconciling signal, or re-raise current attention)
  is an owner decision.
- **Terminal outcome rides the best-effort live lane.** `LiveUpdate::Ended`
  reaches the Host as a live frame. If a failed turn's `Ended` is lost while
  `RunPhaseChanged(false)` still arrives, the tracker sees no non-committed
  outcome and derives `completed`; a reliable turn-terminal outcome (or a
  safe Host-side terminal marker) is a cross-slice design follow-up. The DSH
  and Codex adapters emit the authoritative turn-level `Ended`, but delivery
  of that frame is best effort, so this remains a known loss mode.
- **`running` keepalives are 25 minutes and best effort.** A continuous turn
  changes phase once, so the monitor now re-emits the announced `running` phase
  every 25 minutes from its own 1 s tick; that stays below the one-hour Live
  Activity stale window while Cloud's 15 s update throttle keeps the fan-out
  bounded. The interval is `SessionAlertConfig.running_heartbeat` and zero
  disables it. A keepalive is never retained: when the transport is gone, a real
  transition is retained ahead of it, or the control outbox refuses it, the
  keepalive is dropped rather than replayed, so it cannot crowd out an approval
  or terminal alert; dropped keepalives are not counted as dropped transitions.
  Cloud still never alerts for `running` and Access coalesces it per pair, so
  the remaining exposure is a keepalive lost between two ticks, which just
  delays the next refresh by one interval. [WIRE](../../proto/v1/WIRE.md)
  records the same keepalive: the signal shape, phase enum and
  `relay_version` are unchanged, so only the emission cadence differs.
- **Session-alert transport residual.** A signal refused by a full or closing
  control outbox is retained by the monitor (bounded at 64) and a signal already
  queued in a recycled outbox is carried by the transport (bounded at 512), both
  delivered on the replacement connection; the oldest is dropped with a bounded
  warning and counted as `dropped` if a bound is reached. An alert whose socket
  write was attempted but unacknowledged when the connection drops is not
  retransmitted (WIRE at-most-once; Access keeps no payload copy and the alert
  lane has no durable application identity); an alert still queued behind that
  failing write is recovered from the writer queue and carried (bounded at
  512), and a transition observed while no outbox is installed is not replayed
  (counted as `dropped` when a watch still observes one before the monitor
  releases it). The overflow reconnect is recorded as a bounded
  `transport_outbox_overflow` diagnostic and the alert
  lane now exposes retained/carried/replayed/dropped counters on `/metrics` (see
  Session activity alerts); Access's `session_alert_dropped_total` remains the
  only counter for signals that reached Access. Graceful shutdown closes the
  monitor-owned 64-entry retained buffer and drains carried alerts, alerts still
  queued in the control outbox and alerts the writer never attempted, counts
  each as `dropped`, and logs one bounded
  `transport_shutdown_alerts_dropped` warning; the alert whose own write failed
  and alerts already written to the socket remain at-most-once and are not
  counted, and process shutdown has no replacement connection. Only graceful
  shutdown drains and counts the monitor-owned retained buffer; non-graceful
  exits (fatal credential rejection, abort or crash) report no shutdown
  disposition. Resolving the failed-write alert's ambiguity needs a durable
  Access ledger or receiver-side acknowledgement (design follow-up), and a
  router whose retained queue was closed by graceful shutdown must not be
  reused for a new alert-enabled transport (desktop relay restarts construct a
  fresh router). A failed eligible-session read still releases and reopens
  watches instead of keeping them; retaining the current watch set on a failed
  read would risk announcing transitions for unchecked or removed sessions, so
  keep-then-revalidate is an owner decision (follow-up).
- **Live preview delivery is best effort.** Previews travel on a dedicated
  bounded lane (64 pending frames, oldest dropped) and the writer drains control
  first, so preview pressure can no longer fill the control outbox, queue
  previews ahead of control or cap the size of the watch queue. The lane is
  bounded by frame count only (64 frames, each up to the profile frame budget);
  there is no separate byte cap. Previews are dropped
  oldest-first with no warning (WIRE's live class), text coalescing happens in
  the watch layer (40 ms window) rather than in the transport lane, and
  previews still queued when a connection is recycled or shut down are
  discarded. A slow socket can still delay a queued control frame by at most the
  one preview already being written (the writer is bounded by `WRITE_TIMEOUT`),
  and [WIRE](../../proto/v1/WIRE.md#live-delivery-class) now documents the
  dedicated lane, the oldest-preview bound and control-first writer; the
  best-effort and frame-count limits above remain.
- **Oversized watch events reset instead of recycling the relay.** The watch
  task seals its `EventPayload` before queueing, and an encoded payload above
  `MAX_FRAME` minus reserved envelope/frame headroom would make the writer's
  `Frame::encode` fail and recycle the whole relay connection, dropping every
  active device watch. Only such an oversized event is replaced by a small
  reliable `Reset` (`source event exceeds the transport budget`) so the client
  resynchronizes through bounded history reads; events below the bound travel
  unchanged. Adapters still own bounding routine tool output and the caller's
  `max_bytes` history budget — this is a last-resort transport guard, not a
  substitute for those budgets.
- **Transport recycles are diagnosed.** Each reconnect cause that recycles a
  connection emits one bounded warn log and one Transport diagnostic (no
  identifiers, no new metric labels): `transport_outbox_overflow`
  (control queue, once per overflow reconnect), `transport_publish_retry_exhausted`
  (ACK retry exhaustion), `transport_pending_budget_exhausted` (HostReady,
  carried alerts, outbound, result, presence and revocation budget refusals),
  `transport_publish_write_failed` (carry/outbound/result/presence writer
  enqueue), `transport_ping_write_failed`, `transport_writer_failed` and
  `transport_keepalive_timeout`. `transport_ready_publish_failed` and
  `transport_connection_failed` remain separate diagnostics, and credential
  rejection remains terminal. No recycle cause is silent.
- **The pending-inventory refresh runs every second per pending session.** Each
  session waiting on an approval or question issues adapter inventory reads on
  every 1 s monitor tick, with no backoff, so a TTL expiry or recovered read is
  visible promptly. That steady-state adapter cost is a deliberate product/ops
  trade-off; a slower pending cadence or bounded backoff can be layered on
  without changing transition semantics.
- **Codex `tool_activity` covers the mapped tool items.** The adapter sets
  `SourceFeatures.tool_activity = true` for `commandExecution`, `fileChange`,
  `mcpToolCall`, `webSearch`, `dynamicToolCall`, `collabAgentToolCall`,
  `imageView` and `imageGeneration`. Review-mode and context-compaction items
  project as notices, and `hookPrompt` fragments plus dynamic-tool image
  outputs are deliberately unprojected prompt plumbing. See
  [Codex App Server adapter](../codex-app-server.md#item-mapping)
  for the pinned item shapes.
- **Remote alerts are Cloud-only.** Standalone Hosts have no official push
  channel; session-alert detection and owner push registration run only against
  a Cloud account.
- **The OpenCode product is narrower than DSH.** It has no pending-approval
  inventory (approvals are event-sourced and a pre-start approval is not
  recoverable), no queue, steer, questions or attachment transfer, plugin-local
  model selection, tool cards that settle per message, and no Windows support in
  this release. Its plugin is installed as one global file and requires an
  OpenCode restart. See
  [OpenCode limitations](opencode-plugin.md#known-limitations).
- **The ACP product is narrower than DSH and Codex.** It advertises no
  attachments, fork, queue, questions or composer catalog, and inline images are
  refused rather than dropped. ACP is strictly version 1: a different
  `protocolVersion` is refused at the handshake. History is an in-memory window
  per connection (500 rows, 64 sessions) reconstructed by `session/load` replay,
  so an agent without `loadSession` exposes no older history. See
  [ACP adapter](acp-adapter.md#current-limits).
