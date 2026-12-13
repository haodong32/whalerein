# WhaleRein for DSH Architecture

[Overview](../architecture.md) · [Host](../../host/README.md) ·
[Contract](harness-contract.md) · [DSH App Server](../../host/plugins/dsh-app-server/README.md)

## DSH App Server

[`@whalerein/dsh-app-server`](../../host/plugins/dsh-app-server/README.md) is a
standalone, zero-dependency Node.js 26 LTS Cordis plugin exposing DSH sessions,
watches, models, pending queues, approvals, interactive questions and chunked
attachment reads over one local duplex NDJSON JSON-RPC 2.0 stream (`8 MiB` frame
limit).

- **Discovery & transport**: owner-only `0700` non-symlink runtime directory
  (macOS `~/.dsh-as/*.sock`, Linux `${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as/*.sock`,
  Windows `%LOCALAPPDATA%\dsh-app-server\run\*.pipe` backed by an Owner-DACL
  named pipe helper; overrideable via `DSH_APP_SERVER_RUN_DIR`). Each live
  process binds its own `0600` endpoint; opt-in loopback TCP requires an
  owner-only bearer token.
- **Handshake & fencing**: `initialize` (`protocol_version = 1`) returns durable
  `profile_id`, ephemeral `incarnation_id`, `profile_dir`, `dsh_home` and live
  `capabilities`. Mutating RPCs accept `expected_incarnation_id`; `ping` checks
  liveness.
- **Isolation & arbitration**: each client owns a bounded watch buffer (overflow
  emits `session.gap` only for that client; control responses evict watch events
  before dropping the socket), fair approval arbitration races local UI against
  all subscribed clients with `(guard, version)`, disconnect cleans up only the
  departing client's resources, and attachment pulls stream bounded chunks with
  last-offset retry and terminal SHA-256.

See the [package README](../../host/plugins/dsh-app-server/README.md) for
installation and Windows packaging. [WhaleRein Hub](hub.md) describes Host
identity, consent and runtime ownership.

## Source and Host boundaries

The DSH App Server binds the native Cordis services. The Rust DSH adapter
discovers it, fences operations to its current incarnation, and maps source
replies into the Hub adapter contract. The Rust Hub owns Access and WebSocket
connections, grants, public identities and the command journal.

DSH remains authoritative for its sessions. The adapter listens to committed
`session/event` and transient `agent/assistant-stream` independently. It emits
normalized Messages, text deltas/resets, Attempt outcomes and state invalidations.
Native revision/index handling and cumulative/native block completion checks stay
here. Source-specific fields never require Core or CLI JSON parsing.
A committed user message can carry the same delivery ID as its send receipt.
The adapter derives it from the native submission identity and keeps the
canonical history message ID scoped to the history projection and position.

Archive state is a source fact, not a Session record field. The DSH adapter reads
the workspace registry's `archivedSessionIds` when it lists Sessions and marks
the normalized summary's `archived` flag. That flag belongs to the
harness-neutral summary contract: another adapter maps its own default-hidden
state into it, and a source without the concept reports false. Core transports
and caches the flag without filtering, so a client can hide archived Sessions by
default and still offer an explicit archived view. The Host listing never drops
them, and `archived` never stands in for deletion or inaccessibility.

Native history positions remain inside the adapter. ReadHistory pins a source cut,
budgets encoded Messages and advances across filtered internal records. A native
regression changes the view and live epoch; old cursors require a new snapshot.
Normal snapshot reads do not allocate new IDs for existing Messages. Approval and
runtime state are read separately and do not receive synthetic history positions.

The current native history API may materialize a source snapshot. Byte-bounded
pages bound protocol messages, not that native allocation. Incomplete snapshots
fail explicitly; retained delta ranges are accepted only when proven available.
A snapshot stages complete passive pages pinned to one cut; it no longer slices a
fixed 5,000-event tail. When the page safety cap makes a snapshot incomplete, its
retained lower bound comes from the actual staged range, not a synthesized tail.
State refresh uses the native live head directly when available rather than
materializing conversation content on every heartbeat.

Questions stay source-owned. Reading, listing, observing or editing a question
never acquires a native answer claim; only an explicit answer submission claims
a live handle for the duration of that answer. A session interrupt releases that
claim and settles only the in-flight answer, so a later question is never
permanently `conflict`.

The adapter owns the collection stamp: an observation epoch that changes when
its incarnation or exact native owner object/session changes, and a revision
that advances only when normalized inventory (ordered membership, content,
guards, phase, answerability or unavailable metadata) changes. Unchanged reads
and unrelated token/runtime output keep the same stamp. Broker-only questions
participate even without a committed Message, and native question insertion,
removal, phase/local resolution and root replacement invalidate the inventory.
A question page certifies the complete inventory it was sampled from and is
complete only on its final page; the stamp is not answer authority.
The Host seals question list cursors with a key derived from its durable identity
and binds each continuation to the grant and source session. Each page skips
already delivered batch IDs, including when an answer removed the last batch
from the previous page. If the inventory changes between reads, the new page
carries the current stamp so a watch can restart its staged read. A cursor from
an older Host key yields `snapshot_required` and the reader starts from page one.
The Host keeps each batch whole, dedicating a page to any batch larger than the
page content target. It reads large detail in bounded App Server chunks under
the same source guard and delivers eligible large pages through the encrypted
relay object path. If the full detail exceeds the logical relay budget, the
page preserves the batch identity and marks it unavailable. An attempted
answer reports `payload_too_large` before taking a source claim.

Model selection is a session mutation with the same command deadline as queue and
answer controls. Re-selecting the session's effective model is a no-op at the CLI
and DSH source level, a selection never rewrites another session's model, and
the next turn is observed through the source's `last_used` projection rather than
the receipt echo.

Hub owns Host credentials and its authority-scoped state. It keeps product
session content in DSH and uses redacted diagnostics for connector health.
See [Hub identities](hub.md#identities) for durable Agent keys and runtime
incarnations.

## Production capabilities

Model catalog/read/select, pending-queue read/edit/remove/steer, session create,
fork, wait, question read/open/continued and delivery queue/steer are advertised
by default. Advertisement is feature detection: the real adapter inspects the
native services bound to its Cordis context and advertises an operation group
only when the corresponding native service support is present. It is not tied
to an allowlisted DSH package version or platform. Missing native support
reports `unsupported_capability`; it never silently degrades to another
operation or fabricates a result.

Set `pendingQueueEnabled: false` in the App Server's profile configuration to
omit remote queue listing and mutation capabilities. Set `approvalMode: delegate`
to keep decisions in the local DSH UI. Question capabilities follow the services
available in the attached profile.

Queue and steer delivery are advertised whenever the native prompt service is
callable. The exact-runtime check is no longer an advertisement condition and
does not select a fallback delivery mode; the adapter advertises the modes the
native source actually provides.

The Host preserves the requested delivery mode in its operation journal.
`start-if-idle` samples native state before sending and rejects a turn already
observed running. If native work starts after that sample, DSH can queue the
prompt. `steer` uses DSH steering placement and can wake an idle session.
Completed sends are recovered by their original command identity.

Model selection still uses the native controller and returns its selected value
with the source-default save attempt marked unconfirmed. The Host journals
command results and never retries a possibly executed selection as a new action.

The pinned Linux [integration tests](../../tests/integration/README.md) exercise
the DSH runtime and the Rust Host together. Release validation covers the intended
runtime, platform, credential store and deployment.

## Presence and claim release

Access applies ordered Broker lifecycle events and a sequence-bounded snapshot
to derive scoped disconnects, and exposes them on the Host's presence topic.
Host subscribes only to its exact presence topic. On a connection-scoped close it
clears only that Device's observations bound to the exact Broker connection
reference. A device Will is not a presence source and cannot identify the
connection instance it replaced. Concurrent HTTPS commands and query-lane
channels keep their own lifetimes. An admitted answer keeps its exact request
authority until cancellation, lease expiry or the hard request deadline.
Applicable grant/device revocation remains stronger and fences both observation
and execution. The App Server releases the native question
`attachWait`; there is no separate claim registry, lease, token or protocol
claim field.


## HTTP claim lease

One-shot CLI commands submit and read results through the Access HTTP API; they
do not depend on a renewable WebSocket lease. Liveness is exact and durable on the
request row: only the authenticated device's own
`POST /v1/requests/{id}/heartbeat` renews that request's 10-second lease, bounded
by its original deadline, using database time. A status `GET`, another request,
another device and observation or query traffic cannot renew it. A bounded
sweep atomically expires an elapsed lease exactly once, records retryable
cancellation metadata on the same row, stops forwarding a closed request, and
publishes a bounded exact-scope `request_stale` notice on the Host's presence
topic. Publication alone is not proof of native release; pending notices replay
after restart or broker failure. Host validates the exact
host/device/request/command/digest/deadline binding, fences a not-yet-admitted
request through its command journal, and cancels only that execution. The hard
request deadline remains the final fallback. Notice handling may share the Host's
WebSocket connection owner, but a command lifetime is independent of any observation
and of WebSocket keepalive.

## Connection configuration

Hub configures the remote service and owns Host enrollment and transport
credentials. The DSH profile controls the local App Server settings, including
its endpoint, queue capabilities and approval mode. See [WhaleRein Host](../../host/README.md)
and the [App Server configuration](../../host/plugins/dsh-app-server/README.md).
