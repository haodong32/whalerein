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
| `host/adapters/dsh` | DSH App Server discovery, protocol client, Host operation mapping, and per-profile installation. |
| `host/adapters/jsonrpc` | Shared bounded line framing and request correlation for the two local adapter protocols. |
| `host/plugins/dsh-app-server` | Cordis bindings and the local DSH App Server protocol. |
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
per-process `incarnation_id`. The adapter discovers sockets (or Windows named
pipe pointers) in the user's DSH App Server runtime directory, identifies the
profile and `DSH_HOME` from `initialize`, and multiplexes RPCs, watches,
approvals and attachments on one connection; closing the connection or failing
heartbeat takes the incarnation offline as a unit. Hub can install or repair
`@whalerein/dsh-app-server` via the DSH plugin manager, accepts independent
protocol-v1 installations, and withholds sharing if a legacy approval plugin
conflicts with it. Switching from the legacy plugin creates a new durable
`profile_id` (and therefore a new logical Agent). Codex derives `agent_key`
from its durable profile root. Unverified profiles report `identity_unstable`
locally and cannot be shared. See [DSH App Server](dsh-plugin.md#dsh-app-server).

Agent names are `DSH · <profile>` or `Codex · <display label>`. The Host
removes control characters, collapses whitespace, limits each display segment
to 64 characters, and uses `default` for an empty segment. Existing names keep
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
`SelectSessionModel.instance_id`, when present, must name the Agent that owns
the session: a checked but different Agent is a scope denial, while an unknown
or unchecked Agent is unavailable. A matching or absent selector keeps the
session-target behavior.

DSH committed events use the Source cut from the opening snapshot and the
previous delivered batch as their cursor boundaries. The watch publishes
its opening cut in `WatchReady`. A reverse history read at that cut echoes
the same position and returns a separate token for the next older page. Hub asks
Core for a fresh snapshot when a forward range cannot be established, so
recovery does not try to interpret a live cursor as an older-page token.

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
restart returns unknown. On open, while holding the single-writer state lock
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

A duplicate command reports the durable journal state through an explicit
nonterminal result: an `Admitted` row answers outer `host_accepted` with error
`conflict` and detail "operation is still in progress", while an `Unknown` row
answers outer `unknown` with error `unavailable` and detail "operation outcome
is uncertain". The distinction lets Access defer the still-executing duplicate
(and keep its bounded retry lifecycle) while persisting a genuine terminal
unknown. Older Hosts use `unavailable` for both, so Access treats their
in-progress duplicate as terminal unknown; a newer Host paired with an older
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
a native warning.

## Tray lifetime

Closing a window destroys its WebView. Quitting Hub stops remote admission,
detaches watches and releases the Host state lock. Independently owned agent
processes keep running; Hub never stops or restarts them on exit.

Hub discovers and connects to existing Agent endpoints. Enabling sharing
does not launch Agent instances. The selected DSH profile owns its lifecycle,
including loading the App Server at startup.

### Shared local Codex App Server

Hub discovers the current Codex profile's private Unix socket without checking
which client is installed or running. By default it checks
`~/.codex/app-server-control/app-server-control.sock` (or the equivalent
under `CODEX_HOME`). `WHALEREIN_CODEX_SOCKET` selects an absolute custom
socket for Hub. The previous `WHALEREIN_CODEX_DESKTOP_SOCKET` setting remains
a fallback. App Server must report the same local Codex profile on
initialization. Existing Agent IDs and display names remain durable.

In Hub Settings, **Connect Codex** checks the socket and shares the source
if it is already available. For the standard socket on macOS, inline
setup offers an owner-triggered Desktop restart or a new Codex CLI terminal.
The confirmed action prepares the daemon with Codex's idempotent native
command. Desktop receives a normal quit request before reopening with the
shared endpoint. An existing terminal CLI must be closed by the owner.
Hub connects and shares only after the requested socket is available.
For custom sockets, the inline setup provides manual commands.

Start App Server independently of Hub, then open whichever Codex client you
normally use. Both clients can use the same private socket:

- **Codex CLI:** point the terminal client at the profile's socket.

  ```sh
  socket="${CODEX_HOME:-$HOME/.codex}/app-server-control/app-server-control.sock"
  codex --remote "unix://$socket"
  ```
- **Codex Desktop on macOS:** after quitting all existing Desktop processes,
  use the experimental socket override:

  ```sh
  socket="$HOME/.codex/app-server-control/app-server-control.sock"
  open --env "CODEX_APP_SERVER_WS_URL=ws+unix://${socket}:/rpc" '/Applications/ChatGPT.app'
  ```

Background discovery never launches the server or either client. A missing
or unreachable socket leaves the source offline. Owner sharing grants paired devices access to
history and live observation. Turn submission, control, and approvals remain
with the native clients.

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
  owner-only `service.json` (`0600`) holds it.
- **Un-enrolled Standalone** - Standalone is selected but no server is bound: the
  relay stays idle and pairing refuses instead of minting a local link.

No `WHALEREIN_HUB_*` value configures the transport. A `service.json` written by
an older release (a `host:port` `standalone_relay`, optional env fallback) is
read back as a re-enrollment hint (`legacyStandaloneRelay`); the owner pastes a
new enrollment code, and the legacy field is dropped when the profile is saved.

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
windows and tray, and updates the live router directory so the next `HostReady`
summary carries the new name; Access persists the updated Host directory name
(the directory summary is truncated to 64 bytes, while the local owner name may
be up to 120 characters). There is no separate rename HTTP route. Disconnecting clears the binding, stops
the relay and removes the deployment CA bundle, leaving Standalone selected but
un-enrolled.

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
displays a local invitation that current clients cannot redeem. Only a verified Noise `FINISH`
creates a pending request in `standalone_claims` (storing scoped IDs, public
key, credential/FINISH/invitation hashes, device name/platform, expiry, state,
grant ID and generation). The owner reviews device-reported name, OS and key
fingerprint before approving or rejecting. Approval atomically records
`approved_pending_commit` with the reserved `grant_id` so the Device can keep
polling and Access can replay `COMMIT` across a temporary disconnect or Host
restart; rejection and expiry are terminal. Existing grants retain their
permissions verbatim through migration.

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
- The Hub's `source_capabilities` mapping
  (`host/hub/src/transport/router/helpers.rs`) fills only the operation-derived
  subset: history, resumable history, live text, interrupt, approvals, delivery
  modes, live reasoning, tool activity, conversation notices, attachments,
  model selection/catalog/read, pending queue, fork and create. It never sets
  `history_page`, `history_exact`, `send_followup`, `questions_read`,
  `questions_answer_open` or `questions_answer_continued`, although adapters
  serve the underlying question and paged-history operations. Under the wire
  rule that an absent flag means unsupported, Core's capability projection and
  the CLI summary report those facets unsupported. Filling the flags from
  adapter support is an open follow-up; no contract change is implied.
- Codex `state.deltas` (`host/adapters/codex/src/connection.rs`) accumulates
  per-item provisional text for diagnostics only: no code reads it, the map is
  cleared only after 256 items, and one entry's text is not bounded. It affects
  no protocol output or history state; remove it or bound it in a follow-up.
- Host display names are clamped asymmetrically for Standalone owner renames:
  the local Hub accepts up to 120 characters (`DISPLAY_NAME_LIMIT`) and
  `update_standalone_display_name` pushes that name to the live router, while
  HostReady/Access truncate the directory summary to 64 bytes; a long
  Standalone name can therefore differ between local settings and the Access
  directory. Cloud-mode machine names are now clamped at their source:
  `host_name()` applies the 64-byte `ENROLL_DISPLAY_NAME_LIMIT`
  (`enroll_display_name`), so Cloud enrollment, HostReady directory, Windows
  fallback and Cloud settings all agree, and a long OS hostname is no longer
  rejected at Cloud enrollment. Codex session titles are separately truncated
  to 160 characters by the adapter.
- `Hub::recover` is not reachable from the transport: only tests call it.
  Startup reconciliation covers a crash or restart, but an in-process aborted
  approval/question dispatch followed by an explicit `recover` would still
  leave the alias reserved, because the journal row does not store the
  approval/question public id. Aligning `recover` with alias state needs the
  journal to carry that identity (schema follow-up).
- An uncertain approval/question outcome keeps the alias decided: an adapter
  timeout or unknown result records `outcome='unknown'` but leaves
  `decision`/`answered_at` set. If the native request is still pending,
  `Hub::approvals` skips the alias and `sessions_needing_confirmation` ignores
  it until expiry or a later native event that resolves it; startup
  reconciliation clears only `admitted` reservations, not uncertain outcomes.
  The native guard makes a retry safe; whether an uncertain decision should
  reopen the card is a retry-policy decision.
- Legacy question fallback (adapters with `question.list` but no native
  question batches) emits a `question_stamp` with `revision: 0`, which WIRE
  treats as invalid for an available descriptor, and `Hub::questions` filters
  only expiry, not outcome, so a natively resolved alias can still list as
  open/answerable. Current Codex and DSH adapters use the native batch path; a
  monotonic legacy revision needs a durable or reservation counter.
- If the previous process applied an approval or question decision natively but
  stopped before recording the journal outcome, startup release reopens the
  alias as pending while the native request is gone. `Hub::approvals` lists
  only native pending requests, but `sessions_needing_confirmation` counts the
  alias until expiry or an unrelated native event; a native reconciliation
  pass would close this phantom-alias window.
