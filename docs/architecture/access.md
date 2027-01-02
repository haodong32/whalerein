# WhaleRein Access Architecture

[System overview](../architecture.md) · [Plugin](dsh-plugin.md) · [Setup](../../services/access/README.md)

Access is a Go monolith for transport authorization, pairing registration,
durable command status copies, transient query correlation, and encrypted
relay. One local SQLite database owns durable server state; the in-process
authenticated WebSocket data plane supplies transport and connection facts.
No other Access node shares either resource.

Access implements Standalone mode with installation-scoped resources and External
account mode with managed enrollment and App-session authority. Each process
owns its own data plane and SQLite state. Unknown modes fail configuration
validation. See [the deployment and identity design](access-evolution.md).

## Modules

| Location under `services/access/` | Responsibility |
|---|---|
| `cmd/server/` | Configuration, migration, wiring, listeners, workers, shutdown. |
| `internal/httpapi/` | Public/internal routes, protobuf JSON, safe errors. |
| `internal/auth/` | Credentials, grants, ACL decisions, host signatures, revocation. |
| `internal/pairing/` | Invitations, HELLO/FINISH, grant creation, host authorization. |
| `internal/requests/` | Validation, dedupe, forwarding leases/retries, result application for the durable command lane served over the WebSocket request channels. |
| `internal/ws/` | In-process WebSocket data plane, connection registry, channel authorization, presence, disconnect and opaque event routing. |
| `internal/query/`, `internal/selfstatus/` | Transient query correlation and bounded self-status relay. |
| `internal/admission/` | Grant admission and connection-admission gating shared by the WebSocket registry. |
| `internal/external/`, `internal/route/`, `internal/control/`, `internal/enforce/` | Managed enrollment, regional routing, stateless control-plane heartbeat and eviction (`internal/control`), local App-session permit verification and revocation enforcement. |
| `internal/revocations/` | The monotonic revocation cursor, local fence ordering and fail-closed freshness gate. |
| `internal/alerts/` | Bounded in-memory forwarder for desensitized Host session-alert signals to Central (`POST /api/v1/nodes/session-alerts`), per-pair coalescing that retains pending terminal transitions, bounded retry and drop/failure observability. |
| `internal/observation/` | Redacted protocol and latency observations. |
| `internal/payload/` | Node-local temporary ciphertext admission, staged write, hard expiry, reader leases, reconciliation and cleanup. |
| `internal/relay/`, `internal/s3payload/` | Deployment-fixed object-backend seam: authorization, part manifest, signed S3 upload/download plans, Complete/Abort and bounded cleanup. |
| `internal/standalone/` | Standalone Host enrollment (token minting and atomic redemption, hybrid proof verification, one-time Host WebSocket credential), the loopback admin HTTP plane and its per-client-IP enrollment limiter. Never mounted in External mode. |
| `internal/store/` | SQL, transactions, migrations, cleanup. |
| `internal/clientaddr/` | Ingress client address resolution, windowed pseudonyms, log redaction. |
| `internal/meter/` | WebSocket byte-sample ingestion, connection-counter deltas, workspace attribution and a periodic per-workspace report (`POST /api/v1/nodes/usage`) carrying a durable monotonic node sequence; host NIC counters for node cost reconciliation; durable workspace block list and Device/session kick. |
| `internal/config/`, `internal/diagnostics/` | Validated configuration, redacted logs, metrics. |

```text
httpapi -> auth, pairing, requests, payload, standalone (Standalone enrollment only)
pairing / requests -> store, ws
payload -> store, quota directory
standalone -> store (admin plane and enrollment); cmd/server adapts auth/ws for it
store -> local SQLite
ws -> in-process WebSocket registry
```

Handlers use services for state and transport operations. `cmd/server` attaches
the services to the WebSocket registry once at startup. The registry authorizes
every channel from the verified principal and live grants.

## Control plane heartbeat

In external mode, Access -> Cloud control traffic uses the stateless heartbeat
client in `internal/control` (`POST /api/v1/nodes/heartbeat`), alongside the
monotonic revocation cursor pull (`GET /api/v1/nodes/revocations`) and periodic
per-workspace usage reports (`POST /api/v1/nodes/usage`), and desensitized Host
session-alert forwarding (`POST /api/v1/nodes/session-alerts`, see WIRE).
Authority is client-delivered (signed App-session permits and enrollment
authorizations) and never pushed from Cloud.

Session alert forwarding is isolated from the data plane: the relay handler
validates the verified Host principal, relay epoch and body shape, then only
enqueues; one worker posts each signal with the node bearer. Signals coalesce
per `(host_id, route_key)` pair. `running` and attention phases are latest-state
signals (a `running` after an `awaiting_*` phase is the documented
desktop-resolved withdrawal, so a pending stale attention is not sent), while a
pending `completed`/`failed` terminal transition is never coalesced away: it is
delivered in order ahead of any newer state, and a newer terminal appends
behind it. The queue bounds distinct pairs (256) and pending signals per pair
(8); overflow drops the incoming pair or evicts that pair's oldest pending
signal. A retained pair rotates behind other pending pairs between deliveries,
so per-pair order holds without starving another session's alert. `running` is
attempted once; attention and terminal signals retry at most once on a 5xx or
timeout, and a 4xx is definitive. A timeout retry may arrive after Central
accepted the signal; Central answers it as an idempotent 2xx without a second
fan-out (see WIRE). `session_alert_sent_total`,
`session_alert_dropped_total{reason}` and `session_alert_failed_total{phase}`
carry bounded outcome labels, and drop/failure logs never carry Host, route or
event identifiers. The queue is in-memory: on shutdown the worker stops after
the in-flight request, counts still-pending signals as dropped (`shutdown`) and
logs one bounded warning; pending signals are not attempted after cancellation.

Each heartbeat reports node draining state (`WHALEREIN_ACCESS_DRAIN`), live load
telemetry (`wsConnections`, `cpuPercent`, `memPercent`), enrolled Host IDs and
active route summaries. Central responds with `evictHostIds` for Hosts that have
migrated away or been removed, plus any active workspace quota blocks; Access
evicts the durable enrollments, immediately reconciles the in-memory admission
cache so cached grants go inactive rather than surviving the admission TTL, and
closes the stale Host connections and Device Host scopes. External HostReady
readiness (direct or queued attach) refreshes that Host's admission state after
advancing enrollment, so a same-generation return can revive its preserved
grants while a higher-generation re-enrollment leaves the old grant denied.
Central stops new placement for a draining node while established routes stay
served.

An enrollment that is still `enrollment_pending` and whose current credential is
owned by a later operation (a target-node migration bootstrap, or a recovery
that has not completed `HostReady`) is omitted from the heartbeat snapshot,
together with any device-grant or revocation-fence rows for that Host. Otherwise
a periodic heartbeat between the bootstrap and the target `HostReady` would
report the Host while Central still routes it to the old node, and Central's
stale-route check would evict the migration. `HostReady` marks the enrollment
ready and triggers the immediate heartbeat only after a successful attach
(including an idempotent attach for an already-open route) or a transient
duplicate push for the exact generation already open locally. A terminal attach
refusal or a queued attach leaves the enrollment pending; if the queued attach
later succeeds in `Reconcile`,
`route.Service.OnAttached` marks readiness and triggers the heartbeat, and a
callback failure keeps the queued attach retryable.

**Pending-migration design note.** Hiding is currently inferred from a field
combination: `state = enrollment_pending`, a non-empty original `operation_id`
and a different non-empty `current_credential_operation_id`. Cloud has no
explicit `pending_migration` state, so while a target bootstrap is hidden it
can observe the Host as awaiting enrollment/missing. The inference suffices
for the current single-target handoff but couples the contract to enrollment
internals; if multi-node migration or concurrent handoff evolves, Cloud should
expose an explicit pending-migration state/flag and Access should report it
directly instead of deriving it from those fields.

## Client address

The public TLS ingress establishes the client address once and writes the
single-valued `X-Whalerein-Client-IP` header, overwriting any inbound value.
Access trusts that header only when `RemoteAddr` is inside an explicitly configured
trusted proxy prefix; an empty prefix list is a direct deployment and the header
is ignored. Access never parses `X-Forwarded-For` or `X-Real-IP`.

`internal/httpapi` resolves one identity per request and keeps the raw address in
memory only. Access records carry a windowed HMAC pseudonym (`client_ref`),
its window (`client_ref_window`), and how the address was selected
(`client_addr_status`). The log sink additionally redacts any address literal
written through it, so a later handler or library error cannot leak one. The
master key is an environment secret; without it, records still omit the address
and use the `[client]` placeholder. Self-status admission keeps per-address
limits in memory regardless of logging configuration. When no Host reply
proves the tuple is accessible, the public route returns the same bounded
`404 not_found` response. New exchanges can be refused if the replay window
is full, so unexpired challenges remain protected.

## Public control admission

Public control routes — pairing invitations and claims, Host revocation, relay
attachment fence, Standalone enrollment, session proof, authority relay,
enrollment and credential replacement, and enrollment proof status — admit
concurrent work behind one node-wide pool of 32 slots, acquired before a
request body, signature or portable authorization is checked. The pool stays
bounded for distributed abuse, and each resolved client address may hold at
most 8 of those slots at once, so one caller parking incomplete or slow bodies
cannot deny control traffic from other sources.

The source key is the same resolved identity used for access records and
Standalone enrollment: a direct deployment uses the TCP peer and ignores
`X-Whalerein-Client-IP`, while a trusted proxy uses the ingress-established
header; a trusted peer that omits a usable header shares one fail-closed
bucket. Per-source accounting exists only while a slot is held and is removed
at zero, so it is bounded by the pool and needs no expiry sweep. Global or
per-source exhaustion answers the existing `429 rate_limited` error with
reason `admission_limit` and `Retry-After: 1`; an HTTP/1.x rejection also
closes the connection so an unread body is not drained before the response is
flushed. Slots are released on handler return, body error or cancellation,
and panic. Existing per-route and Standalone per-client rate limits still
apply.

## Client TLS trust

Core exposes two mutually exclusive trust modes to its HTTPS and the WebSocket data plane
transports. The decision is made once from configuration and the same
`rustls::ClientConfig` shape is used for both connections:

| Mode | Configuration | Trust set |
|---|---|---|
| System (default) | no CA configured | Apple/Windows platform verifier; elsewhere the platform certificate files, or the portable Mozilla roots when the platform exposes no store. A client that must extract the platform store itself (Android) supplies those anchors to Core as construction data instead of a process-global path |
| Custom | explicit `ca_pem` / `ca_file` | exactly the supplied CA bundle; it replaces the platform roots |

Custom mode follows the `--cacert` convention used by curl, Git, Go and
requests: importing a private CA is a replacement, not an addition. A client
that needs public and private roots trusts an explicit bundle containing both.
There is no silent fallback from system verification to custom roots.

## Persistence

| Local SQLite table | Contents |
|---|---|
| `hosts` | Host identity, protocol metadata, pinned hybrid authorization public key, Standalone directory metadata, the Standalone fail-closed `disabled_at` marker and the SHA-256 of the one-time per-Host WebSocket credential (`relay_credential_hash`). |
| `standalone_host_enrollment_tokens` | Operator-minted Standalone Host enrollment tokens: token id, SHA-256 hash, total/remaining uses, expiry, created/last-used timestamps. |
| `external_enrollments` | Current generation, keys, transport credential hash, operation and disabled state. |
| `external_removals` | Generation-scoped removal target, frozen revocations and enforcement receipt. |
| `external_foreign_host_removals` | `host_removed` targets observed while the Host was served by another node: removal operation, host/workspace, original enrollment operation and revision. Fences a delayed target bootstrap and is retained for audit. |
| `external_device_revocations` | Generation-scoped client revocation fences (and `generation = 0` foreign tombstones for unenrolled Hosts); never cleared by a re-add, only by an explicit `device_cleared` rotation entry for the listed Host. |
| `device_sessions` | Verified Cloud App-session permits bound to `(workspace, device, session)`; in external mode, workspace authorization checks `device_sessions` and revocation fences directly without per-Host `grants` rows. |
| `devices` | Pinned device identity; credentials have a single authority in `device_credentials`. |
| `device_credentials` | Independently issued transport-token hashes for a device. |
| `pairing_operations` | Opaque HELLO reply, FINISH digest, token-free receipt and committed grant generation. |
| `pairing_outcomes` | Retained FINISH identity, grant binding and verified COMMIT confirmation metadata. |
| `schema_migrations` | Applied migration names and SHA-256 checksums. |
| `grants` | Host/device authorization, enrollment generation, revocation and replay acknowledgement. |
| `pairing_tokens` | Invitation hash, expiry, use marker, failure count. |
| `requests` | Durable command bodies/status, relay epoch, inline or opaque reference representation, command identity/digest, forwarding lease/retries, exact client-lease state/deadline, pending cancellation replay and durable notice intent. Ordinary queries create no row here. |
| `temporary_ciphertext_objects` | Node-owned temporary ciphertext reservation, scope, state, exact length/digest, hard expiry, reader count, cleanup retries and grant fence revisions. |
| `temporary_ciphertext_leases` | Idempotent reader leases that keep capacity charged until close. |
| `object_download_charges` | Idempotent `(object, Device)` S3 download charge inside the presign TTL; expired rows may be replaced. |

Application tables use one checksummed, apply-once SQLite schema plus
append-only migrations `002`-`010`. Migration
`007_standalone_host_enrollment.sql` adds the `standalone_host_enrollment_tokens`
table and the two additive `hosts` columns (`disabled_at`,
`relay_credential_hash`). Migration `008_pairing_cleanup_indexes.sql` adds the
indexes for bounded `pairing_evidence` cleanup and `pairing_outcomes`
reconciliation by COMMIT request. Migration `009_revocation_sync_latch.sql` adds
the durable `revocation_cursor.ever_synced` latch (backfilled for existing rows
with a non-zero cursor or freshness timestamp). Migration
`010_standalone_grant_authority_disabled_host.sql` recreates `grant_authority` so
a generation-0 grant is inactive while its Host row is disabled, leaving
External generation and tombstone rules unchanged. Released
migrations keep their pinned checksums, so an existing node upgrades in place by
applying the pending migrations once. A changed checksum or a database with an
unknown newer migration prevents startup. One
serialized writer, WAL, foreign keys and full synchronous commits keep local
transactions short. A busy or full disk is a retryable failure. The server
runs SQLite migrations directly: each migration and its `schema_migrations`
row commit in one transaction, so a failed statement or lost ledger write
rolls the migration back and a restart replays it (the baseline schema's
connection PRAGMAs run before that transaction because SQLite forbids changing
`synchronous` inside one). Released migrations that an older node could have
applied partially before recording the ledger (003, 004, 007 and 009) are recognised
from the schema and completed idempotently, including the backfills, in the
same transaction as the ledger row. A ledger entry for a migration this binary
does not embed is refused with an upgrade-or-rebuild instruction; that check
also enforces the unknown-newer-migration rule. Historical PostgreSQL
migration fixtures use an isolated adapter, while the shared SQL still passes
through the SQLite compatibility layer.
A partial unique `(host_id, device_id, command_id)` index enforces control dedupe.
Forwarding work stays on the request row; revocation replay stays on the grant.
In `access-http` mode, temporary ciphertext capacity is charged from reservation
until successful file deletion: partial, ready and pending-cleanup bytes count
against per-object, per-host and per-node limits, and only a committed object is
readable. In `s3` mode the same SQLite lifecycle governs provider parts and the
object, with no local payload file.
Migrations remove the former fixed `local` workspace table and the duplicate
`devices.auth_hash`; no account/tenant model is pre-installed in Standalone mode.

### Storage envelope

Access opens one SQLite connection with a bounded busy timeout. WAL keeps reads
from blocking a committed write, and the single writer serializes pairing,
revocation and request transitions. Pairing and authentication share that
connection budget; the design accepts serialized control writes rather than
running a second database backend. Disk-full, locked and corrupt conditions are
reported as typed retryable failures, and a snapshot is taken only with
`VACUUM INTO` while the process is stopped.

An external enrollment is a stable Host id plus a generation. Removing a
generation disables it and revokes its grants; a fresh approval may re-enable
the same id only with a strictly higher revision, the same workspace and the
same Host keys. Old credentials, grants and device revocation fences remain
bound to the removed generation. A grant records its enrollment generation and
the authority view refuses a grant whose generation is not the current ready
one. Standalone grants use generation zero.

`HeartbeatSnapshot` reads enrollments and the same Host's device-grant and
revocation-fence rows in one read-only transaction. SQLite ignores
`TxOptions.ReadOnly`, so `BeginRead` sets `PRAGMA query_only=ON` for the
transaction and resets it before returning the sole pooled connection; `Exec`
is also rejected, so read paths cannot write or clear the session-authority
row. Resetting before finalization prevents a waiting writer from inheriting
query-only mode; a context cancellation that ends the transaction early is
cleared best-effort on the pooled connection.

Pairing operation receipts are durable. Transient transport correlation, presence
caches and signature replay windows remain in memory. A still-valid host signature
can be accepted again after restart. On reconnect the WebSocket registry re-derives presence from the live
connections, which repairs Hosts and devices whose transitions were missed
during the restart. There is no HTTP/REST presence lookup.

## Traffic quota blocks

Quota is enforced from two sources, and both are live today. Access keeps its
own per-workspace UTC-minute meter windows and durable block list, so a local
threshold or an operator block takes effect immediately; independently, Access
periodically reports per-workspace byte deltas to Central
(`POST /api/v1/nodes/usage`), scoped by a durable random node incarnation so a
node database rebuild cannot collide with Central's retained dedupe window, and
Central books them against the monthly quota
and sends `workspace_block` commands when the booked total crosses a threshold.
The report path reconciles cost and can block later; it does not replace the
local immediate enforcement described below.

Cloud decides workspace quota and delivers `workspace_block` state in the
control-plane heartbeat response. Access persists one row per `(workspace, meter)` with its
`blocked` flag, reason, absolute `until` and revision. Revisions are fenced per
row, so an interleaved or delayed command for another workspace cannot hide a
valid block. A `blocked=false` command lifts the block and keeps the row's
revision so a delayed clear cannot revoke a newer block. Expired rows are
dropped on the enforcement tick; an expired entry is never enforced even when
Cloud is silent.

For an active `relay` block the enforcement worker:

- applies the block to the in-process admission set for the affected Devices
  and managed sessions, and withdraws it when the block lifts or expires;
- closes the workspace's live Device and managed-session WebSocket connections
  with close code `4410` (`quota_exhausted`), a retryable quota close that is
  distinct from revocation (`4403`); a valid REAUTH from a blocked principal
  also closes with `4410` rather than a policy violation, and Hosts are never
  kicked;
- reloads the active set after an Access restart, and picks up a new Device
  enrollment or managed session on the next tick (default every two seconds).

A Device request for a relay-blocked workspace is refused at the HTTP surface
with status `429` and this stable document:

```json
{"code":"quota_exhausted","reason":"quota_exhausted","meter":"relay","resetAt":"2030-01-02T03:04:05Z"}
```

`GET /v1/hosts/{host_id}/authority` and the WebSocket durable command channels
(`command`, `read`, `heartbeat`) use that refusal; a blocked publish is refused
with a `503` receipt carrying `reason=quota_exhausted` and the meter reset as the retry
hint on the request lane. Control-plane calls stay available so a user can
always sign out or remove a Device: Device removal and revocation, host
enrollment, credential replacement, pairing and Host listing are exempt. A
quota check error fails open: the block list is cost protection, never an
authorization input. A blocked WebSocket handshake is refused with `429` before
the upgrade; an established connection is closed with the retryable quota
close rather than reported as revoked.

An active `object` block refuses new relay object reservations (`POST
/v1/relay/objects`) and S3 download plans (`GET /v1/relay/objects/{id}` in `s3`
mode) with the same document, `meter` set to `object`. `access-http` bytes flow
through Access and belong to the `relay` meter, so that mode never charges the
object meter and never returns a plan. An already-issued signed S3 URL keeps its
remaining presign TTL after a block appears; Access only refuses new plans.

The `object` window counts the stored ciphertext length once per `(object,
device)` inside the presign TTL. `object_download_charges` keeps that idempotent
key; a repeated plan inside the TTL is not charged and an expired row may be
replaced. The meter's hourly retention ticker prunes expired rows in bounded
batches, never on the charging path. Uploads (`Reserve`/`Finish`) are observed
and logged but never charged. Access enforces
`external.meter.max_inflight_objects` (default 8, 1..1024) per workspace in
`Reserve`: the durable live-reservation count is serialized per workspace, a
reservation leaves it on `Finish` or `Cancel`, and an elapsed reservation is
excluded at expiry. A full cap is an explicit
`429` with reason `too_many_inflight_objects`, never a silently dropped
reservation.

## Forwarding

```text
HostRequest -> authenticate grant -> validate -> dedupe
            -> offline: persist host_offline, do not publish
            -> online: persist received/pending -> lease -> WebSocket publish
HostResult  -> validate channel host -> conditionally update the same request
```

Leases use `FOR UPDATE SKIP LOCKED`. Publication happens outside the transaction.
A crash between send and recording success can repeat delivery; the receiver's
message-id dedupe prevents repeated execution. `published_once` prevents an uncertain delivery from
being reported as never forwarded after retry exhaustion.
Forwarding requires a live client lease at claim, requeue and immediately
before publish; an elapsed lease is left to the expiry sweep instead of being
forwarded and finalized by a Host rejection.

A receipt is bound to its request identity: frame correlation equals
`request_id`. A duplicate `command_id` submitted under a different
`request_id` is rejected for that new identity rather than replaying the
earlier receipt under a new correlation; a retry with the same `request_id`
returns the durable receipt. Callers recover a rejected duplicate by
`command_id`.
A request that was already published, or that is retrying after an earlier
attempt that may have written the frame, is not finalized `host_offline` when
the Host is offline: it keeps its bounded retry schedule. An ambiguous attempt
records `unknown` when the budget is exhausted, while an already-published row
stays `received`; a later authenticated Host result can still settle either.
An ambiguous send error can occur after Access wrote the frame; exhausting
retries without a confirmed publication therefore leaves the result `unknown`.
Under the existing wire contract, a later authenticated `succeeded` or `failed`
result can settle it; a late `host_accepted` or `rejected` does not. The latter
may describe a duplicate delivery rejected before Host command deduplication,
so it does not prove an earlier delivery had no effect. A definitive
transport preflight rejection applies only when a database-locked request has
known forwarding history, no recorded publication, and exactly one lease;
legacy history and overlapping or retried leases remain `unknown`.
Internal pairing COMMIT outbox entries continue retrying through transport
preflight failures until their deadline, independently of the normal retry budget.
A legacy `PAIRING_AUTHORIZE` row in the generic requests table follows the same
offline rule: a first claim that finds the Host offline is retried rather than
finalized `host_offline`.

A Host answers a duplicate command whose first execution is `Admitted` with
explicit `host_accepted` (in progress) and content-free detail "operation is
still in progress". Access defers that nonterminal result: the first execution
may still be in flight, and an immediate publish retry can reach the
reconnected Host after the original ACK was lost, so the command row stays in
its bounded retry lifecycle and a later duplicate can recover the confirmed
journal result. If the retry budget exhausts without confirmation, an
unpublished row still records `unknown`, while an already-published row stays
`received` for a later authenticated result.

A duplicate whose journal is already `Unknown` answers outer `unknown` with
error `unavailable` and detail "operation outcome is uncertain". Access
persists that as terminal `unknown`; a later authenticated `succeeded` or
`failed` result can still upgrade it where supported.

Rolling compatibility: older Hosts answer `unavailable` for both duplicate
cases, so Access treats their in-progress duplicate as a terminal uncertain
outcome (the pre-fix behavior). A newer Host paired with an older Access node
records `host_accepted` as an intermediate state; upgrade Access and Host
together to get in-progress deferral and terminal-unknown persistence.

Expired handshake/query records are deleted in batches of 2,000 after a 24-hour
grace. Command and pairing-activation identities are excluded from that sweep;
their dedupe/recovery metadata remains even after body cleanup. This deliberately
retains small control tombstones rather than weakening uncertain-outcome safety.

Final statuses cannot be overwritten; `unknown` may become succeeded/failed.
A later authoritative result that is retained replaces the stored representation
pair together: a new inline `result_body` clears any earlier `result_reference`,
and a result carrying neither representation clears both, so `RequestState`
never carries two representations. A non-retained late result cannot restore
content. Expiry cleanup removes bodies but retains identity, digest, and status.
Late results cannot restore expired bodies. Access never generates DSH success.

## Query admission

The query lane is transient. A Device publishes one `HostRequest` on
`host/{host}/device/{device}/query` on the reliable lane with the fixed
`host/{host}/device/{device}/reply` response channel, the `request_id` in the
frame correlation, its deadline in `deadline_unix_ms` and the registry-derived
connection identity. Access admits it only when the relay epoch, channel and
body scope, reply channel, correlation, deadline, connection reference and
current grant/enrollment all match. It then forwards the same request on
`host/{host}/request` with `HostRequest.connection_ref`,
`grant_generation` and `enrollment_generation` filled, and keeps one in-memory
waiter keyed by Host, Device and request ID. The waiter retains the admitted
connection and grant through completion. No durable request row is written.
Once the caller and grant are verified, a known offline Host receives no
dispatch. Access returns a correlated `host_offline` status on the requesting
connection. An unreconciled presence view returns `unavailable`. A malformed or
unauthorized request has no reply path.

The Host replies on `host/{host}/result`. Access matches and removes the waiter
in one step. A reply without a Device ID requires a unique Host and request ID
match. Access checks any referenced result object against the original scope and
current grant, marks it issued, and publishes the reply on
`host/{host}/device/{device}/reply` with the same correlation and the remaining
deadline. `HANDSHAKE` and `QUERY` kinds are the only kinds admitted on this
ingress; `COMMAND` keeps its durable HTTPS path. A `HANDSHAKE` body is relayed
opaquely: Access does not decode the Cloud-signed `ScopedAuthority` in Msg 1
or the `SessionProof` in Msg 3, and the Host verifies both before it installs
the channel.

## Self-status bootstrap

A Device that lost the last grant-revocation receipt can submit one bounded
status exchange at `POST /v1/hosts/{host_id}/self-status` on the existing
verified HTTPS ingress. The route needs no bearer token, App session, Cloud
login, renewable ticket or ordinary transport admission. It is not a submission
path: the JSON body is a `HostRequest` whose `kind` must be
`REQUEST_KIND_SELF_STATUS`, whose inline `body` is one `SelfStatusRequest`, and
whose routing, identity, reference, transport and generation fields must be
absent. Access re-encodes the decoded `SelfStatusRequest` into a fresh envelope
with its own single-use correlation id, the bounded HTTP trace id, a
five-second expiry and `relay_version=6`, so a caller cannot supply an identity
or an ordinary request.

Access publishes that envelope on the private service channel
`host/{host_id}/svc/self-status/request` with the correlation and the exact
`host/{host_id}/svc/self-status/reply` response channel. The addressed Host is
the only subscriber; only that Host may publish the reply. Access subscribes to
the service reply lanes. Devices are never authorized for either channel by
durable policy or the fixed channel matrix, so a Device cannot address the lane
even with an active grant. Access never subscribes to the request channel and
never publishes the reply.

A reply is accepted only when the channel Host, `request_id`, `grant_id` and
challenge all match the one live waiter that created it. A match settles the
waiter in one step and the reply is returned as the Host-produced `SelfStatus`
(`grant_id`, `challenge`, `active`, `revoked_at_unix_ms`). Access never
synthesizes a status. `HostResult.status=rejected` maps to the same
indistinguishable `404 not_found` answer as an unknown Host or foreign tuple;
every other non-success reply maps to a bounded `503 unavailable` pending
answer. A stale, duplicated, foreign or malformed reply is dropped without a
second answer and without changing the waiter.

The lane is transient and bounded: at most 256 in-flight exchanges per node, 32
per Host and 8 per caller; a 12.5 KiB (12,800-byte) decoded frame inside a
20 KiB JSON envelope; a 16–64 byte challenge; a 128-byte grant claim; a
five-second exchange timeout; and a 10-minute challenge replay set of 4,096
entries (32 distinct exchanges per caller). Reusing a challenge inside that
window is `409 conflict`; a frame that never reached the Host does not consume
the challenge. Access restart drops every waiter, and the caller retries as
pending.

The Host contract is the security boundary this lane depends on. Access forwards
one `HostRequest{kind=SELF_STATUS, request_id=<Access random>, host_id=<path>,
body=SelfStatusRequest{grant_id, challenge}, expires_at_unix_ms=<now+5s>,
protocol_version=1, relay_version=6, trace_id=<bounded HTTP trace>}` with no
`device_id`, command id, channel id, reference or transport metadata; the Host
resolves the device from its retained grant row. The Host must treat the service
channel as purpose-only, bind the fresh challenge to the device-possession proof
it authenticates, match the proven device key against that row, answer only the
exact tuple, and expose no session, grant-edit, enrollment, ticket-renewal or
escalation operation from this dispatcher. A successful reply is one
`HostResult{request_id=<echo>, host_id=<Host>, status=succeeded,
result_body=SelfStatus{grant_id, challenge, active, revoked_at_unix_ms}}`; a
tuple the Host will not disclose is `status=rejected` with no body. Access
cannot verify device possession or Host authorship of the status bytes; it only
enforces the purpose, the tuple correlation, the bounds and the private channel. A
Host that answers without those checks would make the relay an oracle.

## Exact request liveness and cancellation

A non-terminal one-shot request owns one client lease on its existing request
row. Only an explicit `heartbeat` frame on the device request channel, from the
exact authenticated device and session, renews it. The `read` channel, result
reads, observation traffic, sibling heartbeats and foreign devices never renew
it. Renewal uses database time, cannot pass the original `expires_at`, and
cannot revive a terminal or elapsed lease. A non-renewal returns the typed
error in the `heartbeat-ack` frame error code, never a silent success. A lease
that is absent on a historical row is unknown, not expired.

A bounded sweep atomically moves one elapsed live lease to an irreversible
`expired` state and stops forwarding. Lease expiry stops local forwarding and
polling; the Host's hard request deadline (`expires_at_unix_ms`) is the only
cancel path. Access neither publishes a cancel notice nor tracks delivery
state. A late read may return the recorded outcome but cannot reopen execution.
Authorization revocation remains independent and stronger than transport or
lease liveness.

## Object transport

Relay epoch 6 has exactly one deployment-fixed object backend for every relayed
payload and attachment object: `access-http` or `s3`. `storage.backend` is
required and persisted in SQLite at startup. There is no client selector, no
runtime fallback and no mixed-mode object. When any object row is live or
pending cleanup, a different configured backend is rejected; with no rows, the
binding is updated. An operation on an object whose recorded backend differs
from the running mode is `backend_mismatch` (`409 conflict`). SQLite remains
authoritative for authorization, reservation, quota, publication, completion,
abort and cleanup in both modes.

### access-http

Access streams ciphertext in one authorized request. The object directory uses
one dedicated quota directory per Access node. SQLite records the opaque object
id, owning node/owner, complete scope (host, optional device/session/channel,
exactly one request, message or event identity, purpose and part), the request,
the admission grant's enrollment generation for every reservation, and the
registry connection reference for a query-scoped result, grant fence revisions,
state, charged and exact bytes, SHA-256 digest, hard expiry, reader count and
bounded cleanup retry state. Capacity is charged
from reservation until the file is deleted: partial, ready and expired bytes
all count against per-object, per-host and per-node limits plus object and
active-upload counts.

Admission reserves atomically under node- and host-scoped advisory locks and
also checks actual filesystem headroom against the configured reserve. A body
is staged in a same-volume temp file, capped at the reserved length, digest
verified, fsynced and atomically renamed before the metadata commit to `ready`.
A reserved object is never readable, and only a committed object can be opened.
Opening records an idempotent reader lease; the charge survives expiry and
active readers and is released once after file deletion. Expiry is fixed at
reservation and can only be shortened by the parent deadline or retention cap;
retries and fetches never extend it.

Startup reconciliation repairs stale reservations, publishes a verified file
that was renamed before a metadata commit, fences ready rows whose file is
missing, and removes orphan files without live metadata in bounded batches.
Cleanup failures remain charged and retry with a bounded backoff; a pass
without a backend byte-deletion hook also fails the claimed object instead of
releasing its charge. The package emits bounded aggregate metrics only; object
ids, paths, content and credentials never appear in logs or metrics.

Every reservation records the admission grant's enrollment generation; a later
Host re-enrollment fences the old object. A legacy row with no recorded
generation matches only the standalone generation or the initial managed
enrollment and is fenced by any superseding generation.

A Host attachment object may additionally bind to a conversation scope. A Host
scope fence advances that scope's generation: fetch, verify and finish reject an
older object with `403` (access-http upload preparation is refused too), while
same-scope delete remains allowed for cleanup and returns no contents. Objects
reserved after the fence record the new generation and remain readable.

Fence rows are bounded and age-pruned: one Host keeps at most 4,096 scopes
(oldest `updated_at` evicted first, except rows still referenced by a live
object), and cleanup deletes rows older than `storage.fence_retention` (30 days
by default). Deleting a fence row is safe only once every object that could
reference it has expired, so configuration requires the effective
`fence_retention` to exceed `storage.retention` (a zero value selects the
30-day default before comparison), and both eviction paths refuse to delete a
row still referenced by a live (`reserved`/`ready`, unexpired) temporary
ciphertext object. Reading a missing row back as generation zero would
otherwise make Host-fenced ciphertext readable again.

### s3

Access returns per-part signed upload grants, validates the ordered part
manifest (`part_number`, exact `part_bytes`, MD5), and owns the provider
Complete/Abort lifecycle for the confirmed effect. The same authorized object
`GET` returns a short-lived `RelayObjectDownloadPlan` JSON instead of a stream;
the caller reads the signed URL directly and still verifies whole-object length,
SHA-256 and AEAD. A wrong response shape for the deployment, an expired plan or
a manifest mismatch is a typed transport error with no retry through the other
backend.

Provider settings are validated before any listener opens: bucket, region,
credentials, a printable prefix without a leading `/`, `..`, empty segments or
backslash, an HTTPS endpoint (plaintext HTTP is accepted only for a loopback
test endpoint), and a positive presign lifetime at most 7 days. The client owns
the ordered part split; Access validates that it sums exactly to the reserved
length, has at most 10,000 parts and stays within the configured object limit,
so there is no separate part-size setting. The payload quota directory is not
required and is never created or checked in `s3` mode; SQLite still records
object/upload identity, lifecycle and quota. Revocation fences new authorization
and future plan issuance, but an already-issued S3 URL remains usable only for
ciphertext until it expires; supported receivers reject late results whose
authorization was revoked.

## Pairing and revocation

Invitations accept only a Host signature checked against the key pinned from
authenticated HostReady. The Host sends no bearer token; an `Authorization`
header is never accepted, and a well-formed invitation request that carries one
is rejected with `401 unauthorized` before signature verification. Only token
hashes are stored.

HELLO checks invitation and host presence and saves the opaque reply. Core
creates a random transport credential, binds its SHA-256 into encrypted FINISH,
and saves the confirmed FINISH and Host pin in SecretStore before transmission.
The Host verifies the forwarded credential hash against FINISH and durably stages
its exact replay binding. FINISH/AUTHORIZE stage Host peer metadata. Access
atomically consumes the invitation, writes the pinned device/grant, persists a
token-free operation receipt and queues an idempotent COMMIT in the SQLite
outbox. The grant's
monotonic `grant_generation` increments in that transaction; direct delivery and
the durable COMMIT carry exactly that generation. Failed repair
never revokes a previously active grant as compensation. The Host activates only
after COMMIT; revocation also removes pending activation state. Bounded exact
pairing receipts handle response loss without persisting plaintext credentials.
Repair pairing with a rotated device key is generation-fenced: a device ID can
take a new public-key fingerprint only when every unrevoked grant for it belongs
to a superseded enrollment generation (rows left in place by eviction), while a
live grant for the current generation or Standalone (generation zero) still
refuses a different key.
Access marks Host confirmation only after validating the persisted COMMIT and
Host result under the device fence. The retained COMMIT-binding proof is derived
from the database transaction, not an independent signature. Completed COMMIT
outbox evidence is drained after the pairing retention window once its proof is
durable or no timely succeeded Host acknowledgement can still confirm it; a
timely ACK whose committed grant is revoked/superseded or whose App session is
terminal is drained as well. The retention pass LEFT JOINs evidence, so
evidence-backed outcomes are promoted without waiting for a Device poll. A
legacy active outcome without verifiable COMMIT evidence remains unconfirmed; observation
does not delete its credential or rewrite the historical confirmation flag.
`operation recover` reuses the original FINISH and credential after client or
Access restart. Recovery checks the exact request, expiry and active grant generation; it cannot
revive a revoked or superseded grant. Restarting a pre-FINISH Noise exchange may
require a new attempt; no Noise private state is stored by Access.

Cloud Device pairing uses `POST /v1/enrollments/devices/pairing` with
`authorization` and `claim` objects. The signed authorization binds the issuer,
regional audience, workspace, region, enrollment revision, Host keys, Device
Noise key, and operation ID. The claim ID equals that operation ID. Account
bearer credentials do not authorize Access operations. The Cloud Noise prologue
uses the lowercase hex SHA-256 of these newline-delimited values in order:
`whalerein/v1/cloud-pairing`, issuer, audience, workspace ID, region ID,
enrollment revision, Host ID, Device ID, operation ID, lowercase hex Host Noise
key, and lowercase hex Device Noise key.

Cloud and Standalone pairing records have separate hash namespaces. Access and
the Host match the Device key against the Noise transcript. Cloud grant
admission remains closed until the persisted COMMIT has an authenticated Host
acknowledgement. Recovery presents the same FINISH and current authorization
for the same scope. A conflicting operation does not replace an existing grant.

Cloud device and session revocations travel through the monotonic
`revocation_log` pulled by `GET /api/v1/nodes/revocations`. When a device
revocation arrives for a Host that is not currently enrolled on this Access node
(for example, before an idle migration arrives), Access persists a
`generation = 0` foreign revocation tombstone in `external_device_revocations`
so any subsequent enrollment of that Host still refuses the revoked Device.
Client-key rotation emits `device_cleared` for each Host the installation was
paired to; Access removes that Host's Device tombstone rows for all
generations, including `generation = 0` foreign tombstones, under the Host
lock so the rotated installation can re-pair. A Host enrolled under another
workspace is left untouched and a repeat clear is an idempotent no-op. A store
failure stalls the cursor rather than reporting a fence cleared; older Access
nodes skip the unknown kind and retain the tombstone, so upgrade Access nodes
before relying on rotation re-pair.

The revocation client re-reads a bounded 100-entry overlap behind its durable
cursor so a lower sequence committed after a higher one is not missed.
`host_removed`, `device_revoked` and `device_cleared` are state-changing
commands and are not replay-safe once the target state advances: a Host can be
re-added and a rotated installation can re-pair inside that window. Access
therefore records each applied command sequence in a durable ledger after its
mutation succeeds and before the cursor advances. Overlap re-reads skip
recorded sequences, while an unrecorded late-committing lower sequence is
still applied once; sequences below the overlap floor (`cursor - 100`) are
pruned on the next sync because the cursor only moves forward and they can
never be re-read. A crash between a command's mutation and its ledger write
replays the command rather than skipping it; same-state command replay stays
idempotent. A compaction gap below the durable cursor still fails closed and
advances neither the cursor nor the ledger floor.

Cursor `0` is ambiguous: it is both the initial state of a brand-new database
and the proven-current state of a node whose last sync saw an empty log before
it admitted grants or sessions. `revocation_cursor.ever_synced` records whether
this node ever completed a sync (backfilled for existing nodes that had a
non-zero cursor or a freshness timestamp). A node that never synced treats the
compaction watermark as its baseline so a fresh deployment is not wedged, while
a previously synced zero cursor that missed purged entries fails closed like
any other compacted cursor. Clearing freshness on a gap never clears the latch,
so a restarted node cannot bootstrap past the gap; recovery needs a rebuilt node
database. A retained entry below the watermark is still applied during the
fresh-node baseline sync.

A `host_removed` entry for a Host not enrolled on this node persists a foreign
removal tombstone in `external_foreign_host_removals`, keyed by removal
operation with the host/workspace and the removed enrollment operation and
revision. Target bootstrap refuses a delayed recovery authorization whose
original enrollment operation matches the tombstone or whose numeric revision
is equal or lower; a provably newer re-add (a different original operation and
a higher numeric revision) is allowed without deleting the tombstone. Coverage
also checks local `external_removals`, so a Host removed locally and later
evicted remains fenced. After writing the tombstone the removal handler runs
the removal once more, closing the race where a bootstrap commits between the
initial not-found result and the tombstone write. Legacy bodyless or
unparseable-revision tombstones keep the recovery target-bootstrap fail-closed
rule above; regular `EnrollHost` ignores bodyless rows so the documented
fresh-higher-revision re-add path remains available, but it does enforce
explicit-target tombstones in the candidate workspace for both a fresh insert
and a disabled-to-pending re-enable. Tombstone rows are retained (no cleanup
job). The foreign-removal and coverage calls are required `external.Store`
methods, not optional capabilities, so a store that omits either fails to
compile rather than silently skipping the fence.

A `host_removed` entry whose frozen target names an older generation of a
Host that is locally enrolled in the same workspace under a strictly higher
numeric enrollment revision *and a different original enrollment operation*
is a provably newer re-add superseding the removal, not a divergence. The
current enrollment is left untouched so the approved re-add is not undone; the
old target is persisted as a foreign tombstone so a delayed bootstrap for that
generation stays fenced even if the newer enrollment is later evicted; and any
newer removal row with its enforced receipt is preserved. The entry is
reported applied so the cursor advances. This covers a node whose cursor
lagged past a re-add (including a node that only ever held the newer
generation), a retry after a durable removal whose live enforcement failed and
whose retry raced a re-add, and a re-add racing the post-tombstone retry.
After the tombstone write the handler retries the removal once, so a target
generation that enrolled while the old target was being classified or while
its tombstone was being written is still disabled rather than left live.

The symmetric future-target case is also a tombstone, not a divergence: when
the frozen target is in the same workspace, carries a nonempty different
enrollment operation, both numeric revisions parse, and the target revision is
strictly higher than the local one, the entry names a pre-minted generation
that has not exchanged yet. Access records the target as a foreign tombstone,
reports the entry applied, and leaves the current enrollment untouched so a
future entry alone never disables a live generation; no local
`external_removals` row or revocation count is created for a future-only
tombstone. After the tombstone write the handler retries the removal once:
a target enrolled between the mismatch and the tombstone write is matched and
disabled by the retry, and an evicted current enrollment is fenced by the
tombstone. Regular `EnrollHost` and recovery target bootstrap refuse a later
bootstrap at or below the tombstoned operation/revision while a fresh re-add
with a different operation and strictly higher revision remains allowed. The
current/observed generation's own removal entry still disables a live local
enrollment; an entry order of current-then-future and future-then-current both
converge to disabled current plus fenced future generations.

A target generation can also enroll between the initial `RemoveHost` mismatch
and the classification reload. The reload then sees the current enrollment
exactly matching the frozen target (same workspace, original operation and
revision). This is a normal removal, not an equal-revision divergence: Access
retries normal removal once; if that retry still mismatches, classification runs
once more and fails closed on a divergent, still-matching or previously retried
mismatch instead of looping. The divergent classification path performs the same
reload/retry before failing, so a target that appears after the first read is not
left live by a stale divergence decision.

Legacy bodyless entries carry no target and cannot be classified as superseded,
future, or divergent by generation. They retain fail-closed legacy semantics:
a bodyless `host_removed` that reaches a node holding the Host disables the
current enrollment, even if that enrollment is a higher-revision re-add, because
the entry provides no generation identity that could prove it belongs to an old
generation. A bodyless entry on a node without the Host persists a target-less
foreign tombstone; recovery target bootstrap keeps its fail-closed rule for every
generation, while regular `EnrollHost` ignores target-less rows so a fresh
higher-revision re-add remains possible. Operators should drain legacy bodyless
entries before relying on targeted re-adds; no guard may silently reinterpret a
bodyless removal as an old-generation tombstone.

Every other target mismatch still fails the page and stalls the cursor (the
node fails closed): another workspace, an equal revision, the same original
operation at a higher revision or a missing operation id (not proven to be a
re-add), an unparseable or zero revision, an operation conflict, or a tombstone
write that conflicts with an already recorded local removal. One removal
operation id binds one immutable target across `external_removals` and
`external_foreign_host_removals`: a local removal suppressed by a conflicting
tombstone, or a tombstone rejected by a conflicting local removal, fails
closed without changing either row. After a superseded or future removal
writes its tombstone, the ordinary target-bootstrap rule above applies to that
target: candidate revisions equal to or lower than it stay fenced, while a
strictly newer re-add with a different original operation remains allowed.

Idle-Hub migration bootstraps an enrollment on a target node that has never
held the Host. A targeted `host_credential_recovery` authorization must carry
the original approved enrollment operation id in its signed `precondition`
(non-empty and distinct from the fresh recovery operation id); Access fails
closed otherwise, verifies the signed scope and Host proof, refuses a
tombstone-covered bootstrap before consuming proof or admitting the operation,
and creates the target enrollment with `operation_id` from `precondition` while
the fresh recovery operation owns the credential generation. The
`BootstrapHostCredential` write transaction re-checks removal coverage and
records a raced refusal as `refused`/`host_removed`. Same-node recovery ignores
an empty precondition but requires a non-empty precondition to match the local
enrollment operation and keys; older Access nodes ignore precondition. The full
flow and its refusals are in `external-account-protocol.md`.

Global device revocation (`DELETE /v1/devices/{device_id}`, administrator
bearer or the device's own bearer) covers a live managed session-only device as
well as a paired device. It answers `204` when the device has a live
`device_sessions` row even without a local `grants` or `devices` row; repeated
administrator deletion stays `204`, while an unknown device or a device whose
only managed session has already expired still answers `404`. In one
transaction it commits all affected grants, revokes every managed
`device_sessions` row of that device, removes all device credential hashes and
advances the durable `devices.revocation_generation` fence. For a session-only
device this materializes a `devices` row with an empty fingerprint and
generation 1; an existing fingerprint is preserved. Session-only ciphertext
authority is fenced by the same device generation, so old objects become stale
for cleanup and fetch. ACK sets `replayed_at`; pending grant notices replay on
HostReady, followed by the final batch that opens the host handshake gate.
Host-signed revocation removes only that host's grant and attempts the same
incarnation-bound notice when online. It preserves credentials for other live
grants; revoking the last grant removes the credentials. Local settings cleanup uses the generation
observed before its HTTP request, so it cannot remove a concurrently repaired peer.

A device-wide revocation holds a provisional in-memory device fence while the
durable write commits and the device's connections close; enforcement releases
its own duplicate fence when its close work finishes, and the caller releases
the provisional fence when the revocation returns. Before releasing it, Access
installs a persistent scoped admission denial for every Host that was
authorized for the device at revocation time (frozen grant scopes and
session-only fallback Hosts). The provisional fence does not outlive the
completed revocation, so a later confirmed repair pairing for the same device
ID is admitted without an Access restart. The durable
`devices.revocation_generation > 0` fence, revoked `device_sessions` and
per-Host denials do remain: session-only fallback, session-only ciphertext
authority and request fallback stay fenced, and a new Cloud-signed login
session for a session-only device is admitted to `device_sessions` but not
authorized (`ActiveDeviceSession`/`AuthorizeHost` deny with the existing
`session_revoked`/`grant_revoked` vocabulary and the device's existing WS
connections are closed) until a confirmed repair pairing writes an active grant
for that Host. The repair lift is host-scoped: an active grant for
`(host, device)` re-admits that Host's session, while session-only sibling
Hosts in the same workspace stay fenced and each needs its own active grant.
Repair still rotates credentials; old tokens are not restored, and a
self-revoked credential retry answers `401 unauthorized`. No wire status,
failure reason or error code is added.

A session-only pair has no `grants` row, so it produces no `RevocationNotice`
and no grant-outbox row, and its Host is not part of the enforcing Host scopes
for a device-wide notice (declared RV-A-005 residual). Access-side HTTP,
WebSocket and relay authorization still denies the revoked device, and Host
policy projection (`ListHostGrants`/`ListHosts`) excludes the pair; a
session-only Host must rely on Access denial and policy reconciliation rather
than a `RevocationNotice`.

The in-process grant admission cache stores active grants; inactive or absent
lookups are not negatively cached. An authorization decision for a pair that
is not already covered by a persistent denial therefore performs one bounded
authoritative store read (`LoadTimeout`, default 250 ms; concurrent cold loads
coalesce per key). With a healthy store the allow/deny answers and the existing
terminal reasons are unchanged, and a renewed or newly admitted live session
recovers immediately without waiting for the admission TTL or a second Host
reconcile. `Reconcile`/`ReconcileHost`
install persistent denials only for authoritative inactive grant rows or
existing local/device fences; `ReconcileHost` evicts cached keys absent from
its authority snapshot instead of turning one snapshot into a sticky denial.
If the bounded read fails or times out, `AuthorizeHost` returns the existing
retryable `503 authority_unavailable` denial for a pair that was already
authoritatively inactive, where a previously cached inactive entry returned
the terminal `403 grant_revoked`; Host control-event routing authorizes through
the same check and, on such a load error, drops the event, increments
`event_route_dropped_total`, logs `event admission load failed` and returns an
error instead of a silent known-denied drop. The non-blocking `Check` path
treats an inactive cached observation as unknown and starts a bounded
background load. No new status or reason is introduced; operators should
expect additional `grant_admission_loads_total`,
`grant_admission_denied_total` and `grant_admission_load_errors_total` activity
and `grant load failed` / `event admission load failed` warnings for
stale-device traffic.

Revocation notices and ACK updates are bound to each device's grant generation,
not a shared batch timestamp. Host revocation watermarks survive re-pairing;
old notices preserve newer peers and old COMMIT retries cannot restore revoked
incarnations. Existing grants migrate as generation zero.

A revocation freezes one enrollment, grant or device scope. Access keeps the
durable pending/enforced state and retries the same scoped operation until the
WebSocket registry confirms the matching fence. The registry re-checks the receiving
connection, target and current policy at final delivery, including queued
bytes, so a superseded enrollment or grant cannot publish, subscribe, receive
queued data or fetch protected objects afterward. A grant-scoped cleanup also
drops the Device's auto-subscribed `presence/{host_id}` lane and any explicit
Host-to-Device presence subscription; a device-wide revocation drops and fences
every Host subscription gated by that Device without closing the Host for its
other Devices. Access closes only
connections that serve the revoked scope, and a delayed enforcement pass
cannot affect a newer connection or grant under the same stable ID. Bytes
already handed to transport may still arrive; no positive release decision is
cached.

Presence in the Host directory comes directly from the in-process WebSocket
registry. Access applies `connected`/`disconnected` transitions once per
principal; a transition for a superseded connection instance is stale. Presence
never authorizes grants. A Host is online while connected and ready on the
current WebSocket session. A device-only network loss changes that Device's
local connection state, not the Host directory status. There is no last-will
presence fallback.

A Host holding an active Device grant may subscribe to
`presence/device/{device_id}`. It observes its own per-(Host, Device)
online/offline edge even while the Device stays globally online through another
Host: a subscribed Host receives the per-Host edge whenever the global feed did
not deliver the same transition to its connection. The subscription is
grant-gated, and a Device connection ending on the bound Host can therefore
release that Host's channels without waiting for global offline.

A Device bound to a Host (`?host_id=<id>` at the handshake) also observes that
Host's own presence on `presence/{host_id}`. The channel is part of the fixed
device subscription set, so it costs no SUBSCRIBE round trip, and Access pushes
a one-byte snapshot (`1` online, `0` offline) immediately after registration,
ordered with the connect/disconnect transitions through the same presence
sequencer. A client can therefore tell "my relay to Access is subscribed" from
"the Host itself is online" instead of inferring one from the other. Presence
frames are server-published only: a client cannot publish there and forge
liveness.

## Standalone enrollment and Host whitelist

Standalone Access has no account plane, so an operator mints a registration URI
on the node and a Desktop Hub redeems it once. The wire contract is:

```text
whalerein://enroll?v=1&access=<percent-encoded origin>&token=<base64url 32 bytes>
```

The token is `crypto/rand` output; Access stores only its SHA-256 in
`standalone_host_enrollment_tokens`. `public_url` supplies the origin (its path,
query and fragment are dropped; credentials are rejected). Minting and
redemption are exposed as follows:

| Surface | Route | Notes |
|---|---|---|
| Admin listener (`admin_listen`, loopback only, Standalone only) | `POST /v1/standalone/host-enrollment-tokens` | Admin bearer. Defaults `maxUses` 1 (cap 20) and `ttlSeconds` 600 (cap 86400). Returns `tokenId`, `token`, `enrollUri`, `accessOrigin`, `maxUses`, `expiresAtUnixMs`. |
| Admin listener | `GET /v1/standalone/hosts` | Host directory plus `online` (WebSocket registry), `deviceCount` (active grants), `disabledAtUnixMs` and `updatedAtUnixMs`. Never returns credential material. |
| Admin listener | `POST /v1/standalone/hosts/{host_id}/revoke` | Idempotent `disabled_at` write, then closes the Host's live WebSocket connections. |
| Admin listener | `GET /v1/standalone/devices?hostId=` | Host-scoped paired devices. Access stores no device display name/platform in Standalone, so those fields are empty; `revoked`/`online` come from the grant row and registry. |
| Admin listener | `DELETE /v1/devices/{device_id}` | Reuses `auth.Service.RevokeDevice`; answers `204`. |
| Public port | `POST /v1/standalone/hosts/enroll` | The only public `/v1/standalone/*` route. No bearer; the token is the credential. Per resolved client IP limiter. |

External account mode starts no admin listener and registers no
`/v1/standalone/*` route on the public handler, so every admin path answers
`404` there. `internal/standalone.EnrollmentService` owns the business rules;
`internal/httpapi` maps its typed failures to the contract bodies:
`401 token_invalid`, `409 token_used`, `410 token_expired`,
`429 rate_limited` (with `Retry-After`) and `400 invalid_request`.

The enrollment transcript signed by the Hub is exactly (UTF-8, one field per
line, each following line prefixed with `|`):

```text
whalerein/v1/standalone-host-enroll-v1
|{access_origin}
|{host_id}
|{fingerprint}
|{hybrid_public_key_standard_base64}
|{signed_at_unix_ms}
```

Access verifies the hybrid signature with `pkg/identity.Verify`, requires the
public key to decode to exactly 1984 bytes, requires the submitted fingerprint to
equal `identity.Fingerprint(key)`, and bounds `signedAtUnixMs` to a five-minute
window. Verification runs before redemption so a forged submission cannot
consume a token. Redemption is one atomic `UPDATE ... WHERE uses_remaining > 0
AND expires_at > now RETURNING ...`; only the winner upserts the `hosts` row.

The success response adds a one-time `relayCredential` (32 random bytes,
base64url). Access stores only its SHA-256 and returns it once; the Hub persists
it in its owner-only `service.json` and presents it as the WebSocket bearer
password. The response also carries `hostId`, `accessOrigin`, `wsUrl` and an
opaque `authorityId` derived from the deployment origin.

The whitelist is fail-closed. `auth.Service.AuthenticateHost` in Standalone mode
(`RequireHostWhitelist`) reads `hosts.relay_credential_hash` and
`hosts.disabled_at`, rejects a missing row, a disabled row and a mismatched
credential with the same `401`, and never calls `EnsureHost` or accepts
`host_provisioning_token`. `store.HostAuthorizationKey` additionally requires
`disabled_at IS NULL`, which fails closed every Host-signed request path
(invitations, grant revocation, readiness) after a revoke; managed rows leave
the column `NULL`, and evicting a managed enrollment clears any pinned hybrid
key so the removed enrollment cannot fall back to the Standalone key path; a
returning Host re-pins on its next verified HostReady. A WS reconnect after a
revoke is rejected at the handshake.

Disabling a Standalone Host also makes its generation-0 device grants inactive:
migration `010` makes `grant_authority` treat generation-0 grants as inactive
while their Host row is disabled, so Device HTTPS/WS authority is denied and the
admin Host directory's `deviceCount` counts only active grants (a disabled Host
reports zero) even though the grant rows stay unrevoked. A fresh operator enrollment
token re-enrolls the same Host id: same-key re-enrollment clears `disabled_at`
and replaces the relay credential while preserving those unrevoked generation-0
grants, whereas re-enrollment with a rotated hybrid identity revokes them, so
previously paired Devices must pair again. External (generation > 0) grants are
unaffected.

## WebSocket listeners and flow control

Every WebSocket connection is authorized in-process: the registry derives the
allowed channels from the verified principal and live grants, and publish,
subscribe and delivery decisions never call out to another process. Presence
comes from connection transitions in the registry, with HostReady as the
readiness gate. Active disconnect closes the matching WebSocket connections
after the durable fence commits, using the connection registry. Access tracks
no authority delivery state: a fresh managed channel carries the Host-verified
`ScopedAuthority` in SIGMA-I Msg 1 (`ChannelHello.scoped_authority`) and the
App-session proof in Msg 3 (`ChannelFinish.session_proof`), and an established
channel renews through the authority relay route. See
[WebSocket transport](transport.md).

A connection registers only while the revocation epoch captured before its
handshake authentication is unchanged. A revocation or enforcement action that
lands in that interval makes registration fail closed with a retryable 1013
close before any subscription exists, so a handshake authorized against the
pre-revocation state cannot join the fenced scope.

Standalone connection-test clients use username `probe:<host_id>` and a random client ID
`whalerein-probe-<32 lowercase hex digits>`. Access validates the same provisioning
token as host authentication, but returns a distinct `probe` principal, calls no
host-registration storage operation, and denies every publish and subscribe on
every channel. Presence ignores probe usernames and client IDs, including
callbacks that supply only one of them. This convention must ship with the
transport probe client. Successful login proves credential acceptance, not the
normal host's channel permissions or protocol execution.

`/healthz` reports liveness; `/readyz` requires the local SQLite write probe and
the subscribed WebSocket transport; `/metrics` exposes bounded labels and
requires the Access admin bearer. In Standalone mode a separate loopback
`admin_listen` server (default `127.0.0.1:8081`) serves the enrollment/admin
routes and is shut down with the same budget as the public and metrics
servers. Public routes are defined in
[`server.go`](../../services/access/internal/httpapi/server.go); encoding is
defined by the [wire contract](../../proto/v1/WIRE.md).

See the [wire contract](../../proto/v1/WIRE.md#channels) for the complete-frame
relay. Access relays one binary frame per application message and requires
`relay_version=6` on every request, result, event, query request/reply,
readiness proof and receive advertisement it handles; a direct preview enforces
the same epoch at its Host publisher. A hop sends a frame inline when it fits
the minimum of the local profile, the configured `ws.max_frame` ceiling and the
receiver advertisement. An oversized durable body is staged as exact ciphertext
and sent only as an exact reference after staging completes; a reference that
cannot itself fit fails explicitly with no send. (The current Access publish
path does not yet retain peer budgets or invoke the stager; see
[Known gaps](#known-gaps-and-open-decisions).)

Reliable channels (`/request`, `/result`, `/event`, `/query`, `/reply`, `/ack`,
`/notice` and `svc/self-status/*`) carry a `message_id` and require an
ACK. Because WebSocket runs over one ordered TCP stream, Access does not run a
same-connection retry loop or a 10-minute receiver dedupe cache: it delivers
each frame once per connection, tracks in-flight ACKs under a byte-bounded
pending-ACK budget, and disconnects a slow or unresponsive consumer with `4408`
(or `4409` on keepalive timeout) rather than buffering without bound. Durable
command retries live in the `internal/requests` outbox across reconnects. There
are no application fragments, reassembly buffers or transfer receipts.

`/live` channels are best-effort and carry no `message_id`. The Host publishes
each preview directly on the granted Device's `.../live` lane; Access neither
stores nor retries a preview, adds no durable row or outbox entry, and never
waits for an acknowledgement. A dropped preview affects derived display state
only and never blocks control or query traffic.

## Durable request notices

The transaction that applies an authoritative status change also writes a
notice intent on the same request row. Publication happens only after that
commit. A bounded `FOR UPDATE SKIP LOCKED` worker claims due intents, coalesces
intermediate transitions into the latest stored state and publishes one
packet-sized `RequestStateNotice` with the request/command identity, status,
update time and — only while the exact result object is readable — an opaque
`result_reference`. A terminal transition stays pending until it is published,
and a publication failure is retried with capped backoff from durable state.
Duplicate notices are harmless, a stale notice never reopens an expired request
or a closed execution, and no request/command identity, reference or content is
logged. `/metrics` exposes only the pending count, oldest intent age and retry
count.

Channel authorization follows the principal: a Device publishes only its own
`device/{device_id}/query` requests; it subscribes to its own event, notice,
reply and live lanes and never publishes an acknowledgement. A Host publishes
its own result and event lanes and the direct `device/{device_id}/live` preview
for granted Devices. Access publishes the request, device event, device notice
and device reply lanes and subscribes to results, events and device queries.
Device previews travel only on `/live` and are best-effort; control and query
lanes are reliable and require an ACK. The channel name decides the delivery
class, so Access, Host and Core select it by channel. The service-only
self-status subtree is never projected to a Device: only Access publishes its
request and only the
addressed Host publishes its reply. Per-connection receive advertisements are
keyed by the registry connection instance, so a sibling reconnect never clears
another receiver's budget; a grant or App-session revocation fences all of
them.

Conversation payloads remain opaque to Access. The typed v1 Harness contract changes Host/Core domain handling, not grant ownership or server session authority. Bulk data-plane admission waits within bounded count/byte/context limits; controls bypass bulk admission.

Catalog invalidation follows the same opacity rule. A Host marks a
`catalog_changed` Control `EventEnvelope` with `catalog_changed=true`, and Access
relays that envelope byte-for-byte without interpreting the marker. Core
classifies `DeliveryClass::Control` plus the marker and never inspects
`trace_id` for routing. Hosts keep the stable diagnostic `trace_id="catalog"`
on those events so pre-marker clients that still special-case it keep working;
old readers ignore the additive field. A pre-marker Host omits the marker and a
current client tolerates its absence as ordinary Control, not catalog changed.
The wire contract owns the full compatibility row; Access still gates delivery
on `ChannelHello.catalog_changed_events`, so an old or uninterested channel
receives no catalog event at all.

A valid epoch-6 HostReady re-establishes transport capability after an Access
restart even when the Host stayed connected. Access answers it with one
`REQUEST_KIND_ACCESS_READY` request carrying Access's own receive advertisement
and refreshes it only when the effective budget or connection generation
changes.

A Host also publishes signed directory summaries on its HostReady heartbeat.
The signature binds the opaque authority scope, Host display name, Agent count,
connected client count and Host timestamp to that route generation. Access
checks it with the enrolled Host key in managed mode and the pinned Host key
in standalone mode. Access records its own receipt time and forwards the exact
Host signature through the authenticated route attachment channel. Retries
preserve the receipt time and expire after the summary freshness window.
The directory reports only the two counts and their server-observed freshness.

In standalone pairing, a verified Noise `FINISH` never commits from the Device's
proof alone. When the local Hub owner is displaying the matching invitation in
the Pairing window, the Host admits the claim immediately and returns
`approved_pending_commit`, so Access continues with `AUTHORIZE` and `COMMIT` in
the same round trip. A `FINISH` for any other invitation (closed window, newer
invitation, stale QR) is fenced with `pairing_fenced` and stages nothing. A Host
composed without an owner UI keeps the manual path: `FINISH` returns
`pending_approval` until the owner API decides or the claim expires. Once
approved, Host persists `approved_pending_commit` and replays `COMMIT`
idempotently through Access if transport drops before activation. Host-origin
revocations (`HostGrantRevocation`) bind `(grant_id, grant_generation)` in the Ed25519 signature; Access treats
delayed retries for a superseded grant generation as idempotent no-ops so a
newly re-paired grant stays active.

## Known gaps and open decisions

- **Eviction leaves node-local grant rows in place (open question).** The
  eviction callback (`cmd/server/server.go` `OnEvictHosts`, implemented by
  `cmd/server/eviction.go`) calls `EvictEnrollments`, which deletes
  `external_enrollments`, `external_operations` and the managed Host's pinned
  hybrid authorization key while retaining the Host row for re-pinning;
  `grant_authority` (the
  `grants` rows), `device_credentials` and `pairing_outcomes` survive. The
  callback then reconciles the in-memory admission cache (mirroring the admin
  Host-revoke path), so cached active grants for the evicted Host are
  invalidated immediately rather than admitting it for the admission TTL, and
  closes the Host connections and Device Host scopes. External HostReady
  readiness (direct or queued attach) then reconciles the returned Host's
  admission so a same-generation return revives its preserved grant while a
  superseded generation stays denied. Admission and listing use the
  `grant_authority` view, which fences a managed grant by the current ready
  enrollment generation, so an evicted Host's grant is inactive and a
  re-enrolled Host (higher generation) does not revive the old grant. Cloud
  grant snapshots/status, device-session pairing outcomes and late confirmation
  previously read raw `grants` without that fence and reported superseded
  grants as ready under the new revision; they now apply the same generation
  fence. The owner decision remains whether eviction must delete these rows or
  whether retaining them (inactive by generation) is intentional.
- **`pairing_evidence` retention is bounded; `pairing_device_sessions` has no
  cleanup (follow-up).** `DeleteExpiredPairingTokens` now also deletes a
  bounded batch of expired `pairing_evidence` rows whose proof flags are durable
  or that lack a timely succeeded ACK, and it drains timely-ACK evidence whose
  committed grant was revoked/superseded or whose App session is terminal.
  `reconcilePairingOutcomes` LEFT JOINs `pairing_evidence`, so evidence-backed
  outcomes are promoted/cleaned rather than waiting for a Device poll, and
  per-row malformed legacy outcomes (`ErrConflict`) no longer wedge cleanup.
  `pairing_device_sessions`
  rows are still never deleted; the operation endpoint returns pending/ready/
  terminal for known operations and 404 for unknown ones, so deleting them needs
  either reconstruction from `pairing_outcomes`/grants (additive schema) or an
  explicit aging-to-404 decision. `pairing_outcomes` rows are retained
  independently and never deleted either (one small row per pairing); their
  growth belongs to the same retention decision. A malformed/unparseable timely
  ACK for a live grant/session still retains evidence (SQL cannot express
  validation; needs ingress validation or schema).
- **`ErrClaimBusy` is retryable in Access but terminal in Core (open question).**
  `internal/pairing` documents the caller may retry and no durable state
  changed, but `internal/httpapi/errors.go` maps it to `409 conflict`; Core's
  pairing poll treats only transport/unavailable and
  `pairing_committed_unconfirmed` as retryable, so a non-polling HELLO or FINISH
  that collides with the in-process claim serialization fails terminally.
  WIRE (`pairing_recovery` section) explicitly requires `409 conflict` for a
  claim that cannot take the invitation serialization, so Access is following
  the protocol; Core's `await_standalone_approval`
  (`crates/core/src/api/core/pairing_recovery.rs`) and its `409 => Conflict`
  mapping (`crates/core/src/access/http.rs`) should retry `conflict` for pairing
  claims with bounded backoff, or WIRE needs a retryable code. Decide the
  ownership and cutover; Access should not diverge from WIRE alone.
- **Duplicate grant-current predicates.** `grant_authority` owns the current-
  grant rule, but several raw `grants` queries in `cloud_pairing.go`,
  `device_sessions.go`, `operations.go` and `writePairedDevice` re-derive it.
  The raw-read class is fixed, as are `writePairedDevice`'s fingerprint guard
  and `PairingOperation.Active`; a shared SQL fragment/view would prevent the
  same drift from recurring. The generation fence must remain the authority for
  every grant read.
- **Peer receive budgets are advertised but not consumed on the Access-to-Host
  hop (follow-up).** Access validates `HostReady.receive` and emits its own
  `ReceiveAdvertisement` (now with a named profile, transfer timeout and the
  shared transport relations), but it does not retain the Host's advertised
  budget, and `internal/ws/publish.go` does not rewrite an oversized inline body
  into a reference: `relay.Stager.Stage` has no publish caller. The stock Host
  similarly ignores `REQUEST_KIND_ACCESS_READY` and derives its result inline
  threshold from the packaged default profile. The default profiles agree
  today, so no live failure is known; before relying on non-default profiles or
  oversized inline bodies, wire the staged rewrite and the advertised minimum
  on both hops.
- **`requests.max_ttl` can exceed `storage.retention` (owner decision).**
  Configuration accepts a request TTL longer than the object retention, while
  `relay.validateReserve` rejects an object expiry beyond `now + storage.retention`.
  A long-TTL request is fine while its bodies and results stay inline, but a
  staged object for it (`upload_reference` uses `request.expires_at_unix_ms`)
  would be refused. Current Core uses a 30 s request TTL, so the default path is
  unaffected; the owner must validate `max_ttl <= retention`, clamp the staged
  expiry, or document that long-TTL requests must stay inline.
- **A presigned S3 URL can outlive its reported expiry (accepted residual).**
  The reported `part_expires_at_unix_ms` never exceeds the object reservation,
  but a provider signs with its own clock at call time, so an issued URL can
  outlive the reported expiry and reservation by at most the presign call
  duration (bounded by the provider read timeout). Access refuses to serve an
  expired object and cleanup aborts the upload, so this is a metadata residual
  rather than a data-access window; no safety margin is added (see the
  [Access README](../../services/access/README.md#stable-identity-and-complete-packet-relay)).
- **Admin listener vocabulary, audit and path residuals (report-only).** The
  Standalone admin listener verifies its admin bearer before routing and its
  admin routes follow a fixed method matrix, but it uses the `{error,message}`
  body with `400 invalid_request` for a malformed or >64 KiB POST body and
  accepts a missing `Content-Type`, rather than the public `415`/`413`
  `ErrorResponse` vocabulary. Successful admin mutations other than device
  revocation (enrollment-token mint, Host disable) are not access-logged or
  metered because the admin listener bypasses the public `observe` middleware;
  errors are logged through `h.logError`. The admin mux can also issue a `307`
  HTML redirect for `//`, `/.` or `..`; the public router rejects `//` and
  trailing slashes with JSON `404` but likewise `307`s on dot segments. Whether
  the admin plane should inherit the public body/path contract and
  observability is an owner decision; no authentication, scoping, CSRF or
  method-matrix defect was found. The exhaustive admin and operator method
  matrices are pinned by tests (`internal/standalone/admin_method_test.go`,
  `internal/httpapi/operator_methods_test.go`).
