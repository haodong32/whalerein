# WhaleRein Access Architecture

[System overview](../architecture.md) · [Plugin](dsh-plugin.md) · [Setup](../../services/access/README.md)

Access is a Go monolith for transport authorization, pairing registration,
durable command status copies, transient query correlation, and encrypted
relay. One local SQLite database owns durable server state; the pinned
Mosquitto 2.1.4 line (with the WhaleRein broker plugin) supplies transport and
connection facts. No other Access node shares either resource.

Access implements Standalone mode with installation-scoped resources and External
account mode with managed enrollment and App-session authority. Each process
owns its own broker and SQLite state. Unknown modes fail configuration
validation. See [the deployment and identity design](access-evolution.md).

## Modules

| Location under `services/access/` | Responsibility |
|---|---|
| `cmd/server/` | Configuration, migration, wiring, listeners, workers, shutdown. |
| `internal/httpapi/` | Public/internal routes, protobuf JSON, safe errors. |
| `internal/auth/` | Credentials, grants, ACL decisions, host signatures, revocation. |
| `internal/pairing/` | Invitations, HELLO/FINISH, grant creation, host authorization. |
| `internal/requests/` | Validation, dedupe, forwarding leases/retries, result application. |
| `internal/broker/` | MQTT, readiness, presence, disconnect and opaque event routing. |
| `internal/query/`, `internal/selfstatus/` | Transient query correlation and bounded self-status relay. |
| `internal/admission/`, `internal/line/`, `internal/policy/` | Grant admission, broker reconciliation and connection policy projection. |
| `internal/external/`, `internal/route/`, `internal/sync/`, `internal/authority/` | Managed enrollment, regional routing, the durable node sync channel and local App-session permit verification. |
| `internal/revocations/` | The monotonic revocation cursor, local fence ordering and fail-closed freshness gate. |
| `internal/observation/` | Redacted protocol and latency observations. |
| `internal/payload/` | Node-local temporary ciphertext admission, staged write, hard expiry, reader leases, reconciliation and cleanup. |
| `internal/relay/`, `internal/s3payload/` | Deployment-fixed object-backend seam: authorization, part manifest, signed S3 upload/download plans, Complete/Abort and bounded cleanup. |
| `internal/store/` | SQL, transactions, migrations, cleanup. |
| `internal/clientaddr/` | Ingress client address resolution, windowed pseudonyms, log redaction. |
| `internal/meter/` | Broker usage ingestion, connection-counter deltas, workspace attribution, UTC-minute windows and durable `usage_batch` reporting; host NIC counters for node cost reconciliation; durable workspace block list, plugin block push and Device kick. |
| `internal/config/`, `internal/diagnostics/` | Validated configuration, redacted logs, metrics. |

```text
httpapi -> auth, pairing, requests, payload
pairing / requests -> store, broker
payload -> store, quota directory
store -> local SQLite
broker -> local Mosquitto plugin
```

Handlers use services for state and MQTT operations. `cmd/server` installs the
broker callback set once after creating the services. The broker receives a
narrow admission interface for event routing.

## Node sync channel

In external mode, Access -> Cloud control traffic uses the durable node sync
channel in `internal/sync`. Route attach/close/inventory are push events and
authority renewal is a synchronous request; the long-poll carries commands,
health and hints. The hello registers the incarnation, so there is no separate
register call. Cloud -> Access admin flows still use the existing HTTP adapter.

The hello advertises `draining` when the deployment sets `drain: true`
(`WHALEREIN_ACCESS_DRAIN`); otherwise it advertises `ready`. Central stops new
placement for a draining incarnation while established routes stay served.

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

## Client TLS trust

Core exposes two mutually exclusive trust modes to its HTTPS and MQTT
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
| `hosts` | Host identity, protocol metadata, pinned authorization public key. |
| `external_enrollments` | Current generation, keys, broker credential hash, operation and disabled state. |
| `external_removals` | Generation-scoped removal target, frozen revocations and enforcement receipt. |
| `external_device_revocations` | Generation-scoped client revocation fences; never cleared by a re-add. |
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

Application tables use one checksummed, apply-once SQLite schema. A changed
checksum or a database with an unknown newer migration prevents startup. One
serialized writer, WAL, foreign keys and full synchronous commits keep local
transactions short. A busy or full disk is a retryable failure. The server
runs SQLite migrations directly. Historical PostgreSQL migration fixtures
use an isolated adapter, while the shared SQL still passes through the
SQLite compatibility layer.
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

Pairing operation receipts are durable. Transient MQTT correlation, presence
caches and signature replay windows remain in memory. A still-valid host signature
can be accepted again after restart. On reconnect Access applies a sequenced broker
connection snapshot, which repairs Hosts and devices whose non-retained connection
events were missed during the restart. There is no HTTP/REST presence lookup.

## Traffic quota blocks

Cloud decides workspace quota and sends `workspace_block` commands over the
node sync channel. Access persists one row per `(workspace, meter)` with its
`blocked` flag, reason, absolute `until` and revision. Revisions are fenced per
row, so an interleaved or delayed command for another workspace cannot hide a
valid block. A `blocked=false` command lifts the block and keeps the row's
revision so a delayed clear cannot revoke a newer block. Expired rows are
dropped on the enforcement tick; an expired entry is never enforced even when
Cloud is silent.

For an active `relay` block the enforcement worker:

- pushes `principal device <id> <until-unix-ms> <revision>` and
  `principal session <id> <until-unix-ms> <revision>` lines with
  `op block set`, and targeted `op block clear` lines when a block lifts or
  expires;
- kicks the workspace's live Device and managed-session connections by broker
  username (`device:<id>`, `session:<id>`) with the `kick` control operation.
  Hosts are never kicked;
- re-pushes the whole active set after a broker epoch change or an Access
  restart, and picks up a new Device enrollment or managed session on the next
  tick (default every two seconds).

A Device request for a relay-blocked workspace is refused at the HTTP surface
with status `429` and this stable document:

```json
{"code":"quota_exhausted","reason":"quota_exhausted","meter":"relay","resetAt":"2030-01-02T03:04:05Z"}
```

`GET /v1/hosts/{host_id}/authority`, request submission, request reads and
heartbeats use that refusal. Control-plane calls stay available so a user can
always sign out or remove a Device: Device removal and revocation, host
enrollment, credential replacement, pairing and Host listing are exempt. A
quota check error fails open: the block list is cost protection, never an
authorization input. The plugin refuses a blocked CONNECT synchronously with
CONNACK `0x89`; Access does not convert that broker refusal into a credential
error.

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
            -> online: persist received/pending -> lease -> MQTT publish
HostResult  -> validate topic host -> conditionally update the same request
```

Leases use `FOR UPDATE SKIP LOCKED`. Publication happens outside the transaction.
A crash between publish and recording success can repeat delivery; plugin dedupe
prevents repeated execution. `published_once` prevents an uncertain delivery from
being reported as never forwarded after retry exhaustion.
An ambiguous publish error can occur after the broker accepted data; exhausting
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

Expired handshake/query records are deleted in batches of 2,000 after a 24-hour
grace. Command and pairing-activation identities are excluded from that sweep;
their dedupe/recovery metadata remains even after body cleanup. This deliberately
retains small control tombstones rather than weakening uncertain-outcome safety.

Final statuses cannot be overwritten; `unknown` may become succeeded/failed.
Expiry cleanup removes bodies but retains identity, digest, and status. Late
results cannot restore expired bodies. Access never generates DSH success.

## Query admission

The epoch-6 query lane is transient. A Device publishes one `HostRequest` on
`.../h/<host>/d/<device>/query` at QoS 1 with the fixed response topic, the
`request_id` as Correlation Data, a deadline-derived Message Expiry Interval and
the Broker-stamped `whalerein-connection` property. Access admits it only when
the relay epoch, topic/body scope, response topic, correlation, deadline,
connection reference and current grant/enrollment all match. It then forwards
the same request on the existing `.../request` topic with
`HostRequest.connection_ref`, `grant_generation` and `enrollment_generation`
filled, and keeps one in-memory waiter keyed by Host, Device and request ID.
The waiter retains the admitted connection and grant through completion. No durable request
row is written. Once the caller and grant are verified, a known offline Host
receives no dispatch. Access returns a correlated `host_offline` status to
the requesting connection. An unreconciled presence view returns `unavailable`.
A malformed or unauthorized request has no reply path.

The Host replies on `.../result`. Access matches and removes the waiter in one
step. A reply without a Device ID requires a unique Host and request ID match.
Access checks any referenced result object against the original scope and current
grant, marks it issued, and publishes the reply on
`.../d/<device_id>/reply` at QoS 1 with Correlation Data, the remaining Message
Expiry Interval and `whalerein-target` set to the admitted connection
reference. `HANDSHAKE` and `QUERY` kinds are the only
kinds admitted on this ingress; `COMMAND` keeps its durable HTTPS path.

The object directory records the managed login session from the authenticated
Broker connection at query admission. A standalone connection has an empty
login-session binding. A durable result inherits this scope from its admitted
command row. Reserve, finish, issue, fetch and the revocation sweep
use that same binding. The DSH conversation ID stays in the encrypted query.

Access restart drops every transient waiter. A Device sees no reply and may
retry a safe read within its caller deadline. An object already issued before
the restart remains fetchable through its durable reservation while the
original deadline and current authorization still match. Broker sequence numbers
and connection IDs are local to a process epoch. An epoch change invalidates
the old registry before the first new snapshot. A connection closure releases
only work bound to that reference, including when a sibling remains online.
Snapshot reconciliation includes managed sessions and preserves closures newer
than the snapshot boundary.

## Self-status bootstrap

A Device that lost the last grant-revocation receipt can submit one bounded
status exchange at `POST /v1/hosts/{host_id}/self-status` on the existing
verified HTTPS ingress. The route needs no bearer token, App session, Cloud
login, renewable ticket or ordinary broker admission. It is not a submission
path: the JSON body is a `HostRequest` whose `kind` must be
`REQUEST_KIND_SELF_STATUS`, whose inline `body` is one `SelfStatusRequest`, and
whose routing, identity, reference, transport and generation fields must be
absent. Access re-encodes the decoded `SelfStatusRequest` into a fresh envelope
with its own single-use correlation id, the bounded HTTP trace id, a
five-second expiry and `relay_version=6`, so a caller cannot supply an identity
or an ordinary request.

Access publishes that envelope on the private service topic
`whalerein/v1/h/{host_id}/svc/self-status/request` at QoS 1 with the correlation
data and the exact
`whalerein/v1/h/{host_id}/svc/self-status/reply` response topic. The addressed
Host is the only subscriber; only that Host may publish the reply. Access
subscribes to `whalerein/v1/h/+/svc/self-status/reply`. Devices get no entry for
either topic from durable policy or the fixed Access ACL, so a Device cannot
address the lane even with an active grant. Access never subscribes to the
request topic and never publishes the reply.

A reply is accepted only when the topic Host, `request_id`, `grant_id` and
challenge all match the one live waiter that created it. A match settles the
waiter in one step and the reply is returned as the Host-produced `SelfStatus`
(`grant_id`, `challenge`, `active`, `revoked_at_unix_ms`). Access never
synthesizes a status. `HostResult.status=rejected` maps to the same
indistinguishable `404 not_found` answer as an unknown Host or foreign tuple;
every other non-success reply maps to a bounded `503 unavailable` pending
answer. A stale, duplicated, foreign or malformed reply is dropped without a
second answer and without changing the waiter.

The lane is transient and bounded: at most 256 in-flight exchanges per node, 32
per Host and 8 per caller; a 512-byte decoded frame inside a 2 KiB JSON
envelope; a 16–64 byte challenge; a 128-byte grant claim; a five-second
exchange timeout; and a 10-minute, 4,096-entry challenge replay set. Reusing a
challenge inside that window is `409 conflict`; a frame that never reached the
Host does not consume the challenge. Access restart drops every waiter, and the
caller retries as pending.

The Host contract is the security boundary this lane depends on. Access forwards
one `HostRequest{kind=SELF_STATUS, request_id=<Access random>, host_id=<path>,
body=SelfStatusRequest{grant_id, challenge}, expires_at_unix_ms=<now+5s>,
protocol_version=1, relay_version=6, trace_id=<bounded HTTP trace>}` with no
`device_id`, command id, channel id, reference or transport metadata; the Host
resolves the device from its retained grant row. The Host must treat the service
topic as purpose-only, bind the fresh challenge to the device-possession proof
it authenticates, match the proven device key against that row, answer only the
exact tuple, and expose no session, grant-edit, enrollment, ticket-renewal or
escalation operation from this dispatcher. A successful reply is one
`HostResult{request_id=<echo>, host_id=<Host>, status=succeeded,
result_body=SelfStatus{grant_id, challenge, active, revoked_at_unix_ms}}`; a
tuple the Host will not disclose is `status=rejected` with no body. Access
cannot verify device possession or Host authorship of the status bytes; it only
enforces the purpose, the tuple correlation, the bounds and the private topic. A
Host that answers without those checks would make the relay an oracle.

## Exact request liveness and cancellation

A non-terminal one-shot request owns one client lease on its existing request
row. Only an explicit `POST /v1/requests/{id}/heartbeat` from the exact
authenticated device and session renews it. `GET /v1/requests/{id}`, result
reads, observation traffic, sibling heartbeats and foreign devices never renew
it. Renewal uses database time, cannot pass the original `expires_at`, and
cannot revive a terminal or elapsed lease. A non-renewal is a typed `404`, `410`
or `409` response, never a silent `204`. A lease that is absent on a historical
row is unknown, not expired.

A bounded sweep atomically moves one elapsed live lease to an irreversible
`expired` state, stops forwarding, and records a retryable pending cancellation
on the same row. The published notice is bounded and scoped to the exact
Host/device/request/command/digest/deadline; it contains no question or answer
content. Publish success is not native release, and a notice that cannot be
published replays after restart or broker recovery. A late read may return the
recorded outcome but cannot reopen execution. Authorization revocation remains
independent and stronger than transport or lease liveness.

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
enrollment generation and Broker connection reference for a query-scoped
result, grant fence revisions, state, charged and exact bytes, SHA-256 digest,
hard expiry, reader count and bounded cleanup retry state. Capacity is charged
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
Cleanup failures remain charged and retry with a bounded backoff. The package
emits bounded aggregate metrics only; object ids, paths, content and
credentials never appear in logs or metrics.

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
credentials, a printable prefix without a leading `/` or `..`, a positive part
size at most 5 GiB, and a positive presign lifetime at most 7 days. The payload
quota directory is not required and is never created or checked in `s3` mode;
SQLite still records object/upload identity, lifecycle and quota. Revocation
fences new authorization and future plan issuance, but an already-issued S3 URL
remains usable only for ciphertext until it expires; supported receivers reject
late results whose authorization was revoked.

## Pairing and revocation

Invitations accept an admin bearer or a host signature checked against the key
pinned from authenticated HostReady. Invalid supplied bearers do not fall through
to signature authentication. Only token hashes are stored.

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
Access marks Host confirmation only after validating the persisted COMMIT and
Host result under the device fence. The retained COMMIT-binding proof is derived
from the database transaction, not an independent signature. A legacy active
outcome without verifiable COMMIT evidence remains unconfirmed; observation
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

Cloud reads one Device grant over the node-sync `device_status` query. A known
workspace and Host with no grant returns a `missing` result. Pending activation
and pending revocation report `pending`, and confirmed states report `ready` or
`revoked`. The node-sync `device_revocation` command records a durable fence
before enforcing denial and persists that fence when revocation races an
authorization that has yet to produce a grant.

Global device revocation removes all device credential hashes and commits all
affected grants, disconnects the device,
and sends host notices. ACK sets `replayed_at`; pending notices replay on
HostReady, followed by the final batch that opens the host handshake gate.
Host-signed revocation removes only that host's grant and attempts the same
incarnation-bound notice when online. It preserves credentials for other live
grants; revoking the last grant removes the credentials. Local settings cleanup uses the generation
observed before its HTTP request, so it cannot remove a concurrently repaired peer.

Revocation notices and ACK updates are bound to each device's grant generation,
not a shared batch timestamp. Host revocation watermarks survive re-pairing;
old notices preserve newer peers and old COMMIT retries cannot restore revoked
incarnations. Existing grants migrate as generation zero.

A revocation freezes one enrollment, grant or device scope. Access keeps the
durable pending/enforced state and retries the same scoped operation until the
Broker confirms the matching fence. The Broker re-checks the receiving
connection, target and current policy at final delivery, including queued
bytes, so a superseded enrollment or grant cannot publish, subscribe, receive
queued data or fetch protected objects afterward. Access closes only
connections that serve the revoked scope, and a delayed enforcement pass
cannot affect a newer connection or grant under the same stable ID. Bytes
already handed to transport may still arrive; no positive release decision is
cached.

Presence in the Host directory is Broker-derived. Access applies ordered
`connected`/`disconnected` lifecycle events by sequence and repairs a missed
event from a sequence-bounded broker snapshot that also carries the broker
epoch. A delayed event or a snapshot entry for a superseded connection
reference is stale. Cached freshness never authorizes grants. A Host is online
only after `HostReady` confirms its request subscription on the current
connection; cached observations expire after `presence.cache_ttl` unless a
broker event or snapshot refreshes them. A device-only network loss changes
that Device's local connection state, not the Host directory status. There is
no device-Will presence fallback.

## Broker and listeners

The broker plugin delegates CONNECT validation to the internal listener and
installs the returned per-connection policy locally; publish, subscribe and
delivery decisions never call Access. Presence comes from ordered broker
connection notifications plus a sequence-bounded snapshot carrying the broker
epoch, with HostReady as the readiness gate. A device Will is not a presence or
revocation source. Active disconnect uses the private
`$CONTROL/whalerein/v1` interface. The line heartbeat verifies the broker snapshot and durable
grants independently of managed session projection. A managed session whose
authority is pending cannot renew its connection lease and is disconnected
by its exact broker reference. An affected Host can reconnect on the healthy
line to receive pending authority; the device then authenticates again.
See [Mosquitto line](mosquitto.md).

Standalone connection-test clients use username `probe:<host_id>` and a random client ID
`whalerein-probe-<32 lowercase hex digits>`. Access validates the same provisioning
token as host authentication, but returns a distinct `probe` principal, calls no
host-registration storage operation, and denies every publish/subscribe topic.
Broker presence ignores probe usernames and client IDs, including callbacks that
supply only one of them. This convention must ship with the plugin probe client;
old Access versions reject it. Successful login proves credential acceptance,
not the normal host's topic permissions or protocol execution.

`/healthz` reports liveness; `/readyz` requires the local SQLite write probe and subscribed MQTT;
`/metrics` exposes bounded labels and requires the Access admin bearer. Public routes are defined in
[`server.go`](../../services/access/internal/httpapi/server.go); encoding is defined by the
[wire contract](../../proto/v1/WIRE.md).

See the [wire contract](../../proto/v1/WIRE.md#logical-mqtt-transport) for the
complete-packet relay. Access publishes one MQTT 5 PUBLISH per application
message it relays and requires `relay_version=6` on every request, result,
event, query request/reply, readiness proof and receive advertisement it
handles; a direct preview enforces the same epoch at its Host publisher. A hop
computes the exact
encoded packet for its topic and publishes inline when the packet fits the
minimum of the local profile, the broker CONNACK/configured packet limit and the
receiver advertisement. An oversized durable body is staged as exact ciphertext
and published only as a packet-sized reference after staging completes; a
reference that cannot itself fit fails explicitly with no publish.

For the QoS 1 control class Access owns the forwarding order. Each MQTT
connection has one FIFO queue per control destination topic, a bounded global
in-flight semaphore and bounded waiting bytes, so a blocked flow cannot stall an
unrelated small message. There are no application fragments, reassembly
buffers, transfer receipts or device ACK topics.

The QoS 0 live class bypasses that control queue and Access entirely. The Host
publishes each preview directly on the granted Device's
`.../d/{device_id}/live` topic; the Broker policy checks the authenticated Host
publisher, the exact Host/Device topic and the current grant at delivery.
Access neither subscribes to nor republishes a preview, adds no durable row,
outbox entry, receipt or notice, and never waits for an acknowledgement. A
dropped preview affects derived display state only and never blocks control or
query traffic.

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

Broker ACLs follow the same topics: a Device publishes only its own
`.../d/{device_id}/ready` advertisement and its own
`.../d/{device_id}/query` requests; it subscribes to its own event, notice,
reply and live topics and never publishes an acknowledgement. A Host publishes
its own result and event topics and the direct `.../d/{device_id}/live` preview
for granted Devices. Access publishes the request, device event, device notice
and device reply topics and subscribes to results, events, device queries and
device advertisements. Device previews are QoS 0; control and query topics stay
QoS 1. The plugin policy is topic-based, so Access, Host and Core select the QoS
by topic. The service-only self-status subtree is never projected to a Device:
only Access publishes its request and only the addressed Host publishes its
reply. Per-connection receive advertisements are keyed by the broker-derived
connection generation, so a sibling reconnect never clears another receiver's
budget; a grant or App-session revocation fences all of them.

Conversation payloads remain opaque to Access. The typed v1 Harness contract changes Host/Core domain handling, not grant ownership or server session authority. Bulk MQTT admission waits within bounded count/byte/context limits; controls bypass bulk admission.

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

In standalone pairing, a verified Noise `FINISH` returns `pending_approval`
rather than committing immediately; the client polls the claim until the local
Hub owner approves, rejects, or the claim expires. After approval, Host persists
`approved_pending_commit` and replays `COMMIT` idempotently through Access if
transport drops before activation. Host-origin revocations (`HostGrantRevocation`)
bind `(grant_id, grant_generation)` in the Ed25519 signature; Access treats
delayed retries for a superseded grant generation as idempotent no-ops so a
newly re-paired grant stays active.
