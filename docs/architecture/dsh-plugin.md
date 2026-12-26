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
normalized Messages, text deltas/resets, Attempt settlements and authoritative
turn outcomes, and state invalidations.
Native revision/index handling and cumulative/native block completion checks stay
here. Source-specific fields never require Core or CLI JSON parsing.
A committed user message can carry the same delivery ID as its send receipt.
The adapter derives it from the native submission identity and keeps the
canonical history message ID scoped to the history projection and position.

### Turn outcomes

The native `turn/end` boundary decides whether a turn completed; a per-attempt
stream settlement does not. The adapter maps DSH 0.3
`turn/end.data.reason.kind` as follows:

| Native turn-end reason | Wire outcome | Rationale |
| --- | --- | --- |
| `completed` | `Ended { committed: true }` | Normal completion. |
| `max-tokens` | `Ended { committed: true }` | The committed answer was truncated at the output-token ceiling; history already carries the `MaxOutput` notice. |
| `error`, `aborted`, `interrupted`, `blocked`, `forked`, plugin-extended or unknown reason, absent reason | `Ended { committed: false }` | No committed successful turn. `blocked`/`forked` fail closed because the live outcome is boolean and a non-failure "blocked" state would need a wire contract change. |

A bare legacy `session/interrupted` event has no completion proof and ends the
turn non-committed. The adapter emits the authoritative turn-level `Ended`
immediately before `RunPhaseChanged(false)`, using the last observed attempt
identity or a deterministic turn-scoped identity when no attempt was observed
(for example a turn that fails before its first request or a source gap drops
the attempt identity). Hub derives `completed`/`failed` from the last `Ended`
before `RunPhaseChanged(false)`, so this mapping is the remote alert and Live
Activity outcome when delivered. The outcome frame uses the best-effort live
lane; a lost failure `Ended` while the idle state arrives is still read as
`completed` (see [Hub current limits](hub.md#current-limits)).

`assistant-stream` frames settle one LLM attempt and are never the turn
outcome. An uninterrupted committed `assistant/message` emits an attempt
`Ended { committed: true }`; a failed `assistant/attempt` settlement may be
retried inside the same turn and emits no turn failure; `abandoned` emits a
non-committed attempt settlement; an unrecognized settlement or a frame outside
an observed open turn is deferred to the turn boundary. A durable assistant
message with `interrupted: true` settles its attempt as non-committed before
its history batch, carries no `origin_attempt` and has its late preview chunks
rejected; the later `turn/end` failure remains authoritative. Only
uninterrupted assistant messages keep an `origin_attempt` association.

`follow_send_operation`'s `MESSAGE_REPLY_COMMITTED` proves only that the Source
associated the exact submission with a canonical committed message; it is not
a turn-success claim. Clients read the typed turn phase and session alert for
the outcome. See [Live conversation streaming](../streaming.md) and the
[wire contract](../../proto/v1/WIRE.md#live-delivery-class).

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

The adapter owns the collection stamp. The DSH plugin gives each item a
plugin-lifetime `source_epoch` and gives each observation key (session id or the
all-sessions listing, plus the admission-normalization mode) an inventory epoch
that lasts until the bounded 512-entry inventory cache retires that key; a
retired key's next observation gets a fresh epoch. The revision advances only
when normalized inventory (ordered membership, content, guards, phase,
answerability or unavailable metadata) changes. Replacing the exact native owner
object for a session advances the batch guard and its reserved version (and so
the revision); it does not change the inventory epoch. Unchanged reads and
unrelated token/runtime output keep the same stamp. Relay-only questions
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

Access derives scoped disconnects from its in-process WebSocket registry and
exposes online/offline transitions on the Host's exact presence channel. Host
subscribes only to its own presence channel. On a connection-scoped close it
clears only that Device's observations bound to the exact connection instance;
the registry assigns that instance, and a peer cannot forge it. Concurrent HTTPS commands and query-lane
channels keep their own lifetimes. An admitted answer keeps its exact request
authority until cancellation, lease expiry or the hard request deadline.
Applicable grant/device revocation remains stronger and fences both observation
and execution. The App Server releases the native question `attachWait`; there
is no separate Hub- or Access-level answer-claim registry, renewal lease or wire
protocol claim field. The plugin does keep a per-connection in-flight answer map
for cancellation: a client may pass an `answer_id` on `question.answer` and call
`question.abort_answer` with it on the same connection, and the Host adapter
generates that token internally. That map only lets the same connection abort
its own in-flight answer and release the native `attachWait`; it is not an
authorization claim, and the Host journal and Access request lifecycle remain
the admitted command's authority.


## HTTP claim lease

One-shot CLI commands submit and read results through the Access HTTP API; they
do not depend on a renewable WebSocket lease. Liveness is exact and durable on the
request row: only the authenticated device's own
A `heartbeat` frame on the device WebSocket request channel renews that request's 10-second lease, bounded
by its original deadline, using database time. A status `GET`, another request,
another device and observation or query traffic cannot renew it. A bounded
sweep atomically expires an elapsed lease exactly once, stops forwarding and
satisfies polling with the retained state; it publishes no cancel notice. The
Host's hard request deadline (`HostRequest.expires_at_unix_ms`) is the single
cancel path: the Host aborts the request scope itself, and a lost delivery cannot
extend the command lifetime. A command lifetime is independent of any
observation and of WebSocket keepalive.

## Connection configuration

Hub configures the remote service and owns Host enrollment and transport
credentials. The DSH profile controls the local App Server settings, including
its endpoint, queue capabilities and approval mode. See [WhaleRein Host](../../host/README.md)
and the [App Server configuration](../../host/plugins/dsh-app-server/README.md).
