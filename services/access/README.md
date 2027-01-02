# WhaleRein Access

Internal design: [Access architecture](../../docs/architecture/access.md).

WhaleRein Access is the Access Go modular monolith for transport authorization,
one-time pairing, `HostRequest` copies, and encrypted message relay. It owns one
local SQLite database and one authenticated WebSocket listener. Standalone mode
adds a loopback management listener for Host enrollment and Host/Device
administration; External account mode has no local enrollment plane. Access does
not execute DSH business logic and never parses encrypted payloads.

The wire contract is `proto/v1/WIRE.md` and `proto/v1/whalerein.proto`. HTTPS
uses proto3 JSON; the WebSocket data plane uses binary protobuf. There is no second schema.

## Layout

```text
services/access/
├─ cmd/server                 process wiring, listeners, signal handling
├─ internal/
│  ├─ config                  YAML + ${ENV} configuration
│  ├─ httpapi                 public and internal routes, protojson
│  ├─ auth                    transport authorization, ACL, revocation
│  ├─ pairing                 invitations and HELLO/FINISH registration
│  ├─ payload                 temporary ciphertext admission, staging and cleanup
│  ├─ requests                request copy, dedupe and forwarding lease
│  ├─ standalone              Standalone Host enrollment, admin plane and IP limiter
│  ├─ ws                      in-process WebSocket transport, presence and channel routing
│  ├─ control                 stateless Cloud heartbeat and host-eviction client
│  ├─ alerts                  bounded Host session-alert forwarding queue to Cloud
│  ├─ store                   node-local SQLite state and migrations
│  └─ diagnostics             logs, /healthz, /readyz, /metrics
└─ pkg/                       Go packages shared with Cloud and tools
   ├─ identity                identity and signing primitives
   └─ routeproof              route and summary signature verification
```

Dependency direction: `httpapi -> auth,pairing,requests,payload` and, in
Standalone mode only, `httpapi -> standalone`; `requests -> store,ws`;
`pairing -> store,ws`; `standalone -> store`; `auth -> store`; `payload ->
store`; `auth` never imports `ws`, `ws` never imports `auth`, and `httpapi`
never touches SQLite or the WebSocket data plane directly. No other Access node
shares its store.

## Local SQLite schema

Access applies one squashed, checksummed, apply-once schema
(`internal/store/migrations_sqlite/001_schema.sql`) plus append-only additive
migrations `002`-`010`. Migration `007_standalone_host_enrollment.sql` adds the
Standalone Host enrollment token table and the two `hosts` columns
(`disabled_at`, `relay_credential_hash`); migration
`008_pairing_cleanup_indexes.sql` adds bounded pairing-cleanup and
outcome-reconciliation indexes; migration `009_revocation_sync_latch.sql` adds
the durable `revocation_cursor.ever_synced` latch; migration
`010_standalone_grant_authority_disabled_host.sql` recreates `grant_authority` so
a generation-0 grant is active only while its Standalone Host is not disabled.
Released migrations keep their pinned checksums, so an existing node upgrades in
place by applying pending migrations once. This is a hard cutover for
databases created before the WebSocket cutover: such a database has a different
checksum and is refused at startup with an explicit rebuild instruction. Stop the node,
delete the SQLite file, let Access create the new schema, then let every paired
Device re-authenticate. A node database is never migrated or downgraded in
place, and old and new Access binaries must not run against the same file. See
[the database rebuild section](../../docs/deploy.md#node-database-rebuild-for-the-websocket-cutover).

Pairing admission checks the original invitation, pending intent and COMMIT
deadlines again after Host replies and database lock waits. Its final transaction
check uses the later of the current Access and local storage clocks; FINISH also
preserves its earlier Access observation. A clock that runs ahead can cause early rejection;
the check does not promise that the physical database commit finishes before the
deadline.

The schema also records whether request/result bodies have been cleared.
New rows start uncleared; expiry cleanup marks every eligible row even when both
bodies were already empty. Older rows have unknown retention history. A legacy
row with a nonempty request body can still accept an in-deadline result; when
the legacy request body is empty, Access withholds the result body because it
cannot distinguish an originally empty request from one already cleaned. The
status and independently verified pairing confirmation can still advance, but
the client may have to report an unknown result. The marker does not delete
credentials or infer a failed business operation.

Access retains minimal completed-pairing outcome evidence independently of
invitation, operation and Host-request cleanup. It includes only opaque IDs,
token and credential hashes, FINISH digest and grant generation. No automatic
outcome deletion endpoint is provided; records remain until an explicit
operator-controlled data removal. Global or Host-scoped revocation does not
delete them. An active grant alone does not establish Host COMMIT confirmation.
After validating a Host COMMIT acknowledgement, Access records its confirmation
under the same device revocation fence. A matching original FINISH can be
recovered after cleanup only while that original grant is active and the Host
confirmation and public-key binding are durable. The proof is derived by Access
from its trusted database state inside the device-fenced transaction; it is not
an independent cryptographic signature. Channel and request/result identity
checks authenticate the Host result before confirmation is recorded. COMMIT
binding and Host acknowledgement have separate durable proof flags. A legacy
confirmation is trusted only if both the retained outbox and a matching timely
Host acknowledgement can be verified, or their proofs were recorded before the
bodies were cleaned. If a valid COMMIT remains but its ACK was not recorded,
Access can retry that same COMMIT without creating another grant.
If that evidence is missing, the active outcome remains unconfirmed and the
client keeps its pending FINISH. Existing credentials and records are not
deleted merely because proof is missing.
Uncommitted legacy intents without a previously authenticated FINISH commitment
cannot be reconstructed after cleanup and remain unknown to the client.

Completed COMMIT outbox rows (`pairing_evidence`) follow the pairing retention
window. Once a row's evidence deadline is older than `pairing_token_retention`,
cleanup deletes it when its outcome already records both proof flags or when no
timely succeeded Host acknowledgement remains to recover a confirmation. A row
with a timely acknowledgement whose outcome is not yet verified stays until
recovery records the proof, except that it is drained when the committed grant
is revoked/superseded or the App session is terminal (neither can confirm); an
unparseable timely ACK for a live grant/session still stays until recovery.
Recovery reconciles evidence rows (LEFT JOIN) so those outcomes are promoted
without waiting for a Device poll. `pairing_outcomes` metadata is never deleted
by cleanup. `pairing_device_sessions` rows are also never deleted; the
device-session pairing status keeps reporting pending/ready/terminal for known
claims and 404 for unknown ones, and whether to age those rows out or
reconstruct them from `pairing_outcomes`/grants is an open retention decision.

`store.Migrate` applies checksummed migrations once under an advisory lock.
It adopts existing unversioned installations without deleting their data and
rejects modified migration history or a newer database schema. Tables:

| Table | Purpose |
|---|---|
| `hosts` | Host identity, fingerprint, protocol version |
| `devices` | Pinned device identity |
| `device_credentials` | Transport hashes; a new Host does not invalidate existing credentials |
| `pairing_operations` | Durable public handshake data and token-free completion receipts |
| `schema_migrations` | Applied migration names, checksums and timestamps |
| `grants` | Live/revoked device-to-host authorization and replay state |
| `pairing_tokens` | SHA-256 invitation hash, expiry, failure count, used_at |
| `standalone_host_enrollment_tokens` | Standalone enrollment token id, SHA-256 hash, remaining/total uses, expiry, created/last-used |
| `requests` | the one request/status copy plus forwarding lease |
| `temporary_ciphertext_objects` | node-local ciphertext scope, state, reserved/exact bytes, digest, hard expiry, reader count and cleanup retries |
| `temporary_ciphertext_leases` | idempotent reader leases |

Important constraints and indexes:

- `device_credentials.auth_hash` unique; devices store no duplicate credential hash.
- `standalone_host_enrollment_tokens.token_hash` unique; the raw token is never stored.
- `pairing_tokens.token_hash` primary key (unique).
- `requests (host_id, device_id, command_id)` unique where `command_id <> ''`.
- partial `requests (forward_after)` index where `forward_state = 'pending'`.
- partial `grants (host_id)` index where revoked and not replayed.
- `requests (expires_at)` index for body-clearing cleanup.
- partial `temporary_ciphertext_objects (expires_at)` and `(next_attempt_at)` indexes for expiry and cleanup.
- partial `temporary_ciphertext_objects (node_id)` index for active uploads.

Object transport is fixed per deployment by `storage.backend`: `access-http`
or `s3`, with no client selector and no runtime fallback. In `access-http` mode
temporary ciphertext lives in one dedicated quota directory per node. Every
object names one host, one purpose and exactly one authoritative parent
identity (request, message or event), plus optional device, App session,
channel and part fields. Its metadata is bounded by `storage.max_objects` and
its files are deleted in bounded cleanup batches; expired and pending-cleanup
bytes stay charged until deletion. The free-space reserve is measured on Unix
filesystems; enabling the store on another platform fails startup instead of
silently skipping the reserve. In `s3` mode Access issues signed part uploads
and download plans and does not open a local payload directory; SQLite keeps the
same object/upload lifecycle and quota authority. A configured backend that
differs from the startup-persisted binding is rejected while any object row is
live or pending cleanup. The destination is part of that binding. In
`access-http` mode `storage.root_dir` is compared after `filepath.Clean`, the
same canonicalization the payload service applies to file paths: trailing
slashes, duplicate separators and `.`/`..` segments that clean to the same
absolute directory are equivalent, are accepted while reserved, ready or
pending-cleanup objects exist, and persist the canonical cleaned destination.
A genuinely different directory, a backend switch, or an S3 destination change
(S3 destinations remain byte-exact) fails startup with
`object transport binding: ... retained access-http destination` (or retained
`s3` destination) and leaves the stored binding unchanged. Symlink aliases are
not resolved by `filepath.Clean` and are treated as a different destination.
Drain or delete those objects or plan a migration before changing `root_dir`.
Object ids, paths, ciphertext and credentials are never logged.
Presence is derived from the in-process WebSocket registry. No users, subscriptions or payment records
are stored. Standalone is the default. External account mode validates signed
Host and Device authorization against the configured issuer and region.

Cleanup runs every `cleanup.interval`:

- expired pairing operations and `pairing_tokens` are deleted after `pairing_token_retention`, together with completed or unrecoverable COMMIT evidence rows (`pairing_evidence`);
- expired requests lose both body columns;
- expired temporary ciphertext is fenced, then its files are deleted in bounded
  batches and its capacity released once; failed deletes stay charged and retry;
- deleted temporary ciphertext tombstones older than the retention cap are removed;
- handshake/query rows are deleted in batches of 2,000 once they have been expired
  for 24 hours; control and activation records retain IDs/digests/status for
  deduplication and recovery.

## Configuration

Copy `services/access/config.example.yaml` to `services/access/config.yaml`. Secrets are
substituted from the environment with `${NAME}` or `${NAME:-default}`. `$$`
escapes a literal dollar sign. Missing required variables fail startup.

```bash
export WHALEREIN_DATABASE_PATH='/var/lib/whalerein/data/access.db'
export WHALEREIN_ADMIN_TOKEN='replace-me'
export WHALEREIN_HOST_PROVISIONING_TOKEN='replace-me-too'
# Required object transport; choose exactly one.
export WHALEREIN_STORAGE_BACKEND='access-http'
# s3 only; never commit these values.
# export WHALEREIN_S3_BUCKET='relay-objects'
# export WHALEREIN_S3_REGION='ap-example-1'
# export WHALEREIN_S3_ACCESS_KEY_ID='replace-me'
# export WHALEREIN_S3_SECRET_ACCESS_KEY='replace-me-too'
```

Configuration summary:

| Key | Meaning |
|---|---|
| `mode` | `standalone` (default) or `external` with configured trust and region |
| `listen` | public HTTP + WebSocket listener address |
| `public_url` | public Access URL used in pairing URIs |
| `database_path` | absolute path to this node's SQLite database; it is never a network DSN |
| `external.control_url` | Central base URL for managed node registration and heartbeats |
| `external.node_id` / `external.incarnation` | This node's registered identity; a replacement disk gets a fresh incarnation |
| `external.node_token` | Per-node bearer credential; Central holds the same value in `WHALEREIN_NODE_TOKENS` |
| `external.node_capacity` | Whole-Host placement capacity advertised in the heartbeat |
| `admin_token` | admin bearer for the Standalone admin listener and `DELETE /v1/devices/{id}`. The Host signs local owner invitation and grant revocation requests with its hybrid identity |
| `host_provisioning_token` | legacy shared deployment provisioning token; still required by the schema but no longer authenticates a Standalone Host, which uses its per-enrollment relay credential |
| `admin_listen` | Standalone-only loopback management listener (default `127.0.0.1:8081`); not started and not routed in External mode |
| `ws.listen` | Optional dedicated WebSocket listener; empty serves `/v1/ws` on the public HTTPS handler. Plaintext is loopback-only, TLS requires a cert/key |
| `ws.tls_cert` / `ws.tls_key` | In-process TLS identity for the public WebSocket listener |
| `ws.public_url` | Optional advertised WebSocket endpoint; defaults to `wss://<public-host>/v1/ws` derived from `public_url` |
| `ws.max_frame` / `ws.ping_interval` / `ws.idle_timeout` | Frame bound, RFC 6455 Ping/Pong keepalive cadence and idle deadline enforced by the data plane |
| `admission.max_entries` / `ttl` / `load_timeout` | Local grant cache bounds |
| `admission.max_background_loads` | Bounded asynchronous cold loads |
| `pairing.*` | invitation TTL, claim timeout/TTL, failure budget |
| `requests.*` | max TTL, forward interval, lease, retry, attempts, batch |
| `transport.*` | packaged profile (`default`, `compact`, `roomy`) and optional `packet_bytes` / `envelope_bytes` / `bulk_concurrency` / `reserved_bytes` / `transfer_timeout` / `packet_overhead_bytes` overrides; `result_limit_bytes` derives the retained result bound and the HTTP result-body budget |
| `revocation.ack_timeout` | host acknowledgement wait |
| `cleanup.*` | cleanup interval and token retention |
| `storage.backend` | required, exactly `access-http` or `s3`; one fixed object transport per deployment, changed only after drain and verified cleanup |
| `storage.*` | `access-http` quota directory: enabled/root, node/owner id, per-object/host/node bytes, object and active-upload counts, free-space reserve, retention cap, cleanup and I/O timeouts, verify and attachment-fence rate limits, and attachment-fence retention/cap (`fence_retention`, `fence_max_per_host`) |
| `storage.s3.*` | `s3` provider: bucket, region, optional endpoint and path style, safe prefix, presign TTL and credentials; the client owns the part split and Access enforces the part-count and object limits, so there is no part-size setting; no credentials are logged |
| `protocol.version` | supported wire version; only version 1 is accepted, and any other value fails startup with the supported range |
| `http.client_address.trusted_proxies` | CIDRs allowed to set `X-Whalerein-Client-IP`; empty means direct deployment |
| `http.client_reference.key` / `window` | 256-bit master key (standard base64) and `monthly`/`daily` pseudonym window; the key is a secret and no reference is emitted without it |
| `log.level` | `debug`, `info`, `warn`, `error` |

Tokens, passwords, API keys and database URLs are never logged. `Redacted()`
is the only startup summary.

`storage.fence_retention` (30 days when zero) must exceed the effective
`storage.retention`, and `storage.fence_max_per_host` caps one Host at 4,096
fence scopes; both eviction paths keep a fence row still referenced by a live
temporary ciphertext object. See [attachment operations](../../docs/operations/attachments.md#access-settings).

### Client address and pseudonyms

The public TLS ingress is the only authority for the client address. It writes
the single-valued `X-Whalerein-Client-IP` header and overwrites any value a
client supplied. Access reads that header only when the TCP peer is inside
`http.client_address.trusted_proxies`; otherwise it uses the peer address
(direct deployment) and ignores the header. It never reads `X-Forwarded-For`
or `X-Real-IP`.

Keep `trusted_proxies` to a small, fixed network containing only the ingress and
Access. A broad CIDR or the whole RFC1918 range would let other containers
forge the header.

The same resolved address keys public control admission: all public control
routes share a 32-slot node-wide pool with at most 8 slots held by one source.
Exhaustion returns `429 rate_limited` with reason `admission_limit` and
`Retry-After: 1` (HTTP/1.x rejections also close the connection). A trusted
peer that omits a usable header shares one fail-closed 8-slot bucket, so a
missing or wrong `trusted_proxies` entry or a non-overwriting ingress header
collapses clients behind that ingress or shared NAT into one budget.

Access records do not contain the address. It computes a windowed HMAC:

```text
window = "2026-11"            # monthly, UTC; or "2026-11-20" for daily
client_ref = "c1_" + hex(HMAC-SHA256(master, "whalerein/client/v1\n" + window + "\n" + address))[:32]
```

The access record carries `client_ref`, `client_ref_window` and
`client_addr_status` (`forwarded`, `direct`, or `unavailable`). The log sink
also wraps the writer so an accidental `RemoteAddr` or library error is
rewritten to the same pseudonym; without a key it becomes `[client]`.

Generate one master key per environment with `openssl rand -base64 32`, store
it in the deployment secret store, and never share it between environments.
The window changes automatically; the master key changes only on compromise or
an explicit annual rotation. Old logs can be correlated only with the master
key and the `client_ref_window` they recorded.

If `ws.public_url` is omitted, Access derives
`wss://<public-host>/v1/ws` from `public_url`. Set it
explicitly when the edge publishes a different WebSocket endpoint.

## Docker Compose

The Access server image is built by `deploy/docker/access.Dockerfile` and is
part of `deploy/compose/stack.yaml` as one Access container. Copy
`deploy/.env.example` to `deploy/.env` and replace the placeholder tokens first:

```bash
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
curl -sS http://127.0.0.1:8080/readyz
```

Access runs its embedded migration before serving traffic; no separate
`createdb`/`psql` step is needed. The compose credentials are development
defaults and must be replaced for a shared deployment.

The Compose stack keeps the admin listener on container loopback and does not
publish it; run the enrollment CLI inside the container (the admin token is
already in its environment):

```bash
docker exec whalerein-access whalerein-access enroll-host
```

### Node metrics

Set `WHALEREIN_INTERNAL_ADDR` to a literal loopback address with a port, such as
`127.0.0.1:9080`, to provide Prometheus `GET /metrics` on a dedicated listener.
Requests on this listener need no bearer token. The application listener removes
its legacy authenticated metrics route when the dedicated listener is enabled.

Hosted deployments can set `WHALEREIN_RELEASE_VERSION` and
`WHALEREIN_RELEASE_RING` for the `whalerein_access_info` gauge. The dedicated
listener also reports connection-derived online Hosts, live WebSocket connections, HTTP
response counts by method, route and status, and latency in seconds.

The Access metrics endpoint exports bounded operational signals, including
`access_control_last_success_unix_seconds` for Central control freshness and
`access_route_attach_total{outcome}` / `access_route_close_total{outcome}` for
Host route changes. Session alert forwarding exports `session_alert_sent_total`,
`session_alert_dropped_total{reason}` and `session_alert_failed_total{phase}`.
Labels are bounded enums and never include Host/Device IDs, route or event IDs,
tokens or payload content.

### Managed node control

When all of `external.control_url`, `node_id`, `node_token` and `incarnation`
are set, Access registers that incarnation with Central and sends a
metadata-only heartbeat every ten seconds. The report sequence is persisted in
the node's SQLite file, so a normal restart continues above the previous
sequence. A replacement disk starts a new incarnation. A failed report is
logged and retried; it never grants local authority. A managed Host receives
this `node_id`/`incarnation` in its enrollment credential, signs the route
tuple in `HostReady`, and Access verifies the enrolled Host keys before
forwarding `HostRouteAttach` to Central.

A heartbeat response may also list `evictHostIds`. Access deletes the evicted
Hosts' durable enrollments, immediately reconciles the in-memory admission cache
so cached grants go inactive instead of surviving the admission TTL, and closes
their live Host connections and Device Host scopes. External HostReady (direct
or queued attach) then refreshes admission when enrollment becomes ready, so a
same-generation return can revive preserved grants while a higher-generation
re-enrollment leaves the old grant denied.

### Session alert forwarding

When a Cloud control URL is configured, a managed Host's reliable
`host/{host_id}/svc/alerts` publishes are validated and enqueued for
`POST /api/v1/nodes/session-alerts` with the node bearer. The relay handler only
enqueues, so Cloud latency or failure never blocks the WebSocket data plane.

Coalescing is per `(host_id, route_key)` pair. `running` and attention phases
are latest-state signals: a newer one replaces a pending state signal, and a
`running` after an `awaiting_*` phase is the documented desktop-resolved
withdrawal, so its stale attention alert is not sent. `completed` and `failed`
are alert-producing terminal transitions and are never coalesced away: a
pending terminal stays ahead of any newer state signal, and a newer terminal
appends behind it, so every undelivered transition leaves in order. The queue
holds at most 256 distinct pairs and at most 8 pending signals per pair; a new
pair beyond the limit is dropped and an overflowing pair evicts its oldest
pending signal. A pair with retained signals takes turns with other pairs
between deliveries, so one session's backlog does not starve another's alert.
`running` is attempted once and never retried; attention and terminal signals
are retried at most once on a 5xx or timeout, and a 4xx is a definitive drop.
A timeout retry may arrive after Central accepted the signal; Central answers
it as an idempotent 2xx without a second fan-out (see WIRE).
The queue is in-memory: on shutdown the worker stops after the in-flight
request, counts any still-pending signals as dropped with reason `shutdown`,
logs one bounded warning with the count, and does not attempt them.

Alert drops increment `session_alert_dropped_total{reason}` (`invalid`,
`queue_full`, `backlog_full`, `shutdown`). Queue overflow and per-pair eviction
log `access.session_alert.dropped` at debug; a rejected signal logs it at warn;
one shutdown warning carries the pending count; an exhausted attention/terminal
delivery logs `access.session_alert.failed` at warn with bounded `phase`,
`reason`, `status` and `attempts`. Logs never carry Host, route or event
identifiers.

## Local run

Go 1.26+ is required. The root `go.mod` selects Go 1.27.4 for development when toolchain switching is enabled.
If Compose Access
is already running, stop it first with
`docker compose --env-file deploy/.env -f deploy/compose/stack.yaml stop access` to free its listeners.

```bash
# Dependencies only; the Access process runs natively below.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d access
# Access creates its SQLite database under the mounted data volume.

# Validate config and apply versioned migrations.
cp services/access/config.example.yaml services/access/config.yaml
# Set database_path to a writable file on the node's own disk, for example
# /var/lib/whalerein/data/access.db
go run ./services/access/cmd/server -config services/access/config.yaml -check-config
go run ./services/access/cmd/server -config services/access/config.yaml -migrate-only

# Run public :8080.
go run ./services/access/cmd/server -config services/access/config.yaml
```

Endpoints:

```text
GET    /healthz     process liveness, always 200 while serving
GET    /readyz      database ping plus write probe and established WebSocket transport
GET    /metrics     Legacy Prometheus exposition (admin bearer; dedicated listener disables this route)
POST   /v1/pairing/invitations        host signature (no bearer)
POST   /v1/pairing/claims
GET    /v1/hosts
DELETE /v1/devices/{device_id}
POST   /v1/hosts/{host_id}/devices/{device_id}/revocation
POST   /v1/enrollments/hosts
POST   /v1/enrollments/devices/pairing
GET    /v1/operations/{operation_id}
```

Standalone mode additionally serves exactly one public standalone route and a
separate loopback admin listener:

```text
Public port (Standalone only):
POST   /v1/standalone/hosts/enroll        enrollment token redemption (rate-limited per client IP)

Admin listener (Standalone only, admin bearer, loopback):
POST   /v1/standalone/host-enrollment-tokens
GET    /v1/standalone/hosts
POST   /v1/standalone/hosts/{host_id}/revoke
GET    /v1/standalone/devices
DELETE /v1/devices/{device_id}
```

External account mode starts no admin listener and registers no
`/v1/standalone/*` route, so those paths answer `404`.

The external account endpoints are registered in every build. A Standalone
deployment answers them with `501 unsupported_capability` instead of a `404`
that would look like a mistyped path. Compare the [wire contract](../../proto/v1/WIRE.md)
for message details; the authoritative route table is
[`server.go`](internal/httpapi/server.go).

Method handling is explicit:

- A known path with the wrong method is `405` with an `Allow` header.
- `OPTIONS` on a known path is `204` with `Allow`; on an unknown path it is `404`.
- `HEAD` is served by the `GET` route with status and headers but no body,
  except `GET /v1/relay/objects/{object_id}`: that route streams and meters the
  ciphertext, so it is `GET`-only and `HEAD` there is `405` (and `HEAD` is not
  in its `Allow` header).
- An unknown path is always `404 not_found`.

The admin listener follows the same matrix after its admin bearer check:
authenticated wrong methods are `405` with `Allow`, authenticated `OPTIONS` on
a known path is `204` with `Allow`, and an unauthenticated method probe stays
`401 unauthorized` without disclosing the matrix.

The WebSocket data plane authorizes every connect, subscribe and publish
in-process against the same admission and policy state. There is no separate
internal callback listener or external relay callback.

### Request bodies and version skew

An endpoint that accepts a JSON body requires `Content-Type: application/json`
(a `charset` parameter is accepted). A missing or different media type is
`415 invalid_argument` before any parsing, so a form-encoded retry is not
confused with malformed JSON.

Decoding follows the cross-version wire policy:

- a field added by a newer peer is ignored, so rolling upgrades do not fail;
- an enum name or numeric value this Access version does not know is
  `400 protocol_version_incompatible` (CLI exit 9), never a silent zero value;
- malformed JSON or a wrong field type is `400 invalid_argument`;
- a body over `http.max_body_bytes` is `413 payload_too_large` (CLI exit 5).

`GET /v1/hosts` is bounded. It accepts `limit` (1-500, default 500) and
`offset` (0-1000000) and reports the page in
`X-Whalerein-Hosts-Limit`, `-Offset`, `-Returned` and `-Truncated` headers, so
a device with more grants pages instead of receiving an unbounded response.

After successful Noise FINISH, standalone pairing remains pending until the
local owner approves the Device. Clients poll the same claim with its original
FINISH proof and proposed credential. During an interrupted activation, the
approved claim can resume until its deadline. Only a confirmed Host COMMIT
releases the Device transport credential.

The Host signs revocation for one exact grant ID and generation. An
authenticated retry for an already-revoked or superseded grant returns `204`.
Repeated admin revocation of an existing Device also returns `204`. A live
managed session-only Device (no local `grants` or `devices` row yet) is an
existing Device: administrator or device self-revoke answers `204`, revokes all
its managed `device_sessions`, materializes a durable empty-fingerprint device
fence and fences its session-only ciphertext. A device that revoked itself can
no longer authenticate with that credential, so its retry answers `401
unauthorized`; clients should treat that as the already-revoked terminal
state. A valid device token for another device is `403 forbidden`; an unknown
Device, or one whose only managed session has already expired, is `404
not_found`. See [Pairing and recovery](#pairing-and-recovery) for repair and
notify behavior.

HTTP errors are `ErrorResponse` JSON with a stable `ErrorCode` name. Public
requests may carry `X-Whalerein-Trace-Id`; Access echoes it only when it matches
`[A-Za-z0-9._:-]{1,128}` and otherwise generates a fresh id, so client text
cannot forge log records. Access logs include that trace id but never request
or result bodies.

Create the invitation from the local Hub owner view. Access accepts only a
Host-signed invitation request and uses the signature's Host identity to
scope the invitation.

The invitation request returns `401 unauthorized` until the host has
authenticated to Access at least once and pinned its Host authorization key
(the `hosts` row is created on first auth). A supplied `Authorization` header
is never treated as admin bearer access: a well-formed request that carries one
is rejected with `401 unauthorized`. The pairing URI
contains `v`, `access`, optional `ws`, `host`, the one-time `token`, and `exp`
(the invitation expiry in whole Unix seconds, also returned as
`expiresAtUnixMs`, so clients can reject an expired link locally).

## Standalone Host enrollment

A Standalone node has no account plane. The operator mints a one-time
`whalerein://enroll?v=1&access=<origin>&token=<base64url 32 bytes>` URI on the
node, the Desktop Hub redeems it once, and the node then accepts that Host on
`/v1/ws` and for Host-signed requests.

```bash
export WHALEREIN_ACCESS_ADMIN_URL='http://127.0.0.1:8081'
export WHALEREIN_ACCESS_ADMIN_TOKEN='<admin token from the secret store>'

# Prints exactly one whalerein://enroll URI line.
whalerein-access enroll-host
whalerein-access enroll-host --uses 2 --ttl 10m --json
whalerein-access hosts list
whalerein-access hosts revoke <host-id>
whalerein-access devices list --host <host-id>
whalerein-access devices revoke <device-id>
```

Credential resolution order is environment (`WHALEREIN_ACCESS_ADMIN_URL`,
`WHALEREIN_ACCESS_ADMIN_TOKEN`, then legacy `WHALEREIN_ADMIN_TOKEN`), then
`--env-file <path>`, then `--admin-token-stdin`. There is no plaintext
`--admin-token` flag. The subcommands never load the server configuration, and
the no-subcommand invocation keeps the existing server flags
(`-config`, `-check-config`, `-migrate-only`, `-version`).

Access stores only SHA-256 digests: the enrollment token hash and the
`relayCredential` hash returned once by a successful enrollment. The Hub must
sign a five-minute-bounded hybrid proof over
`whalerein/v1/standalone-host-enroll-v1` plus the origin, Host id, fingerprint,
public key and timestamp. Redemption and the Host row commit in one transaction,
so concurrent submissions of a `--uses 1` token yield exactly one success, and a
retryable storage failure (a busy or full disk) leaves the code redeemable for
the Hub's retry instead of spending it without admitting the Host. The enrollment
endpoint answers `401 token_invalid`, `409 token_used`, `410 token_expired`,
`429 rate_limited` (with `Retry-After`) and `400 invalid_request`.

A Standalone Host is fail-closed: `/v1/ws`, invitations and every Host-signed
request require an existing `hosts` row with `disabled_at IS NULL` and a bearer
credential whose SHA-256 matches `hosts.relay_credential_hash`. There is no
auto-created Host row and no `host_provisioning_token` fallback in Standalone
mode. `hosts revoke` sets `disabled_at`, closes live WebSocket connections and
invalidates the Host's WS credential and signature key on the next request.
Its generation-0 device grants become inactive while the Host is disabled (the
grant rows stay unrevoked, so the admin `deviceCount` reports only active grants
and Device HTTPS/WS authority fails until the Host is enabled again). A fresh
enrollment token re-enrolls the same Host id: re-enrollment with the same hybrid
identity clears `disabled_at` and preserves those grants, while re-enrollment
with a rotated hybrid identity revokes them, so previously paired Devices must
pair again.
First start on an empty `hosts` table logs one line containing `enroll-host`.

## WebSocket transport

Access terminates the client data plane itself at `/v1/ws` (subprotocol
`whalerein.v1`). There is no external relay and no C plugin. The listener
verifies the signed App-session permit or the per-enrollment Host credential
from the `Authorization` header before the upgrade, binds the principal to the
connection, and authorizes every subscribe and publish against the live grant
and enrollment state.

Frames are length-framed binary protobuf envelopes carrying a type, a channel,
an optional correlation id, a monotonic `message_id`, a deadline and the
existing payload message. Canonical channels are
(`host/{h}/request`, `host/{h}/result`, `host/{h}/event`,
`host/{h}/device/{d}/...`, `presence/{h}`). Channel segments use the shared
routing identifier alphabet: printable ASCII without `/`, `#`, `+`, `*`, `|`
or whitespace; a `host_id` also excludes `:` because the Host bearer is
`host:<host_id>:<credential>`. Request, command, channel and correlation ids
are opaque body/correlation values and keep the channel punctuation. Reliable channels require an ACK
within the connection's pending-ACK budget (no same-TCP retry loop or 10-minute
dedupe cache); channels ending in `/live` are best effort. A slow consumer is
disconnected instead of growing an unbounded queue. Access closes a revoked
connection with code 4403 only after the durable fence commits, an expired
permit with 4401, a failed reauth with 4402, a slow consumer with 4408, and an
unanswered keepalive with 4409. A workspace quota block closes an affected
connection, including a valid REAUTH from a blocked principal, with the
retryable quota code 4410 and refuses a new handshake with HTTP 429; pairing and
grants stay valid so the client reconnects after the reset.
A handshake that authenticated before a revocation or enforcement action but
reached registration after it is refused with the retryable 1013 close before
any subscription exists, so a pre-revocation authorization cannot join the
revoked scope.

In-process routing replaces the WebSocket plugin: the authenticated handshake
replaces deferred CONNECT validation, channel authorization replaces the plugin
ACL projection, and the connection registry handles in-process presence and
`op kick` disconnects. Metering reads per-connection byte counters instead of
plugin counters.

### TLS

Set in-process TLS for the public data plane:

```yaml
ws:
  listen: "0.0.0.0:8443"
  tls_cert: "/etc/whalerein/ws.pem"
  tls_key: "/etc/whalerein/ws.key"
  max_frame: 1048576
```

The edge proxies `/v1/ws` with HTTP/1.1 Upgrade to this listener. There is no
443 listener, no ALPN `ws` branch and no WebSocket TLS configuration.

## Pairing and recovery

1. The enrolled Host creates a one-time invitation. Access stores its
   hash, Host binding, expiry and failure budget.
2. HELLO relays Noise message 1 and persists the Host's opaque message 2 reply.
   Core derives the Host fingerprint from Noise and asks for confirmation.
3. Core generates a 32-byte base64url transport credential and includes its hash
   inside Noise FINISH. The confirmed request and Host pin are saved in SecretStore
   before transmission. Access forwards the hash; the Host verifies the encrypted
   binding and durably stages the peer plus an exact FINISH replay receipt.
4. After Host authorization, Access atomically consumes the invitation, writes
   identity/credential/grant state, saves a token-free completion receipt and queues
   generation-bound COMMIT. Only confirmed Host activation completes pairing.
5. If the response is lost, run `whalerein operation recover <id>` with the same data directory
   and SecretStore. It replays the original confirmed FINISH, not a new pairing.
   Access requires the same request and a live, unexpired grant generation.

Only hashes of invitations and transport credentials are persisted on Access.
Client keys, the pending FINISH and the transport credential live in SecretStore.
The pending operation is retained when a response, credential save or config save
fails. Config and logs contain no pairing token or transport credential.

Recovery is bounded by `pairing.claim_ttl`. If that deadline passed, revoke the
old device grant through Host/admin access, explicitly forget the unfinished local
identity, obtain a fresh invitation and pair again. Losing SecretStore also
requires explicit revoke/re-enrollment; an operation ID is not recovery authority.
A Host restart before it durably processed FINISH can require a new invitation
attempt. No private Noise state is persisted by Access.

Global device revocation invalidates all its credentials and revokes every
managed `device_sessions` row of that Device; for a session-only Device it also
materializes the durable `devices.revocation_generation` fence (empty
fingerprint) and fences session-only ciphertext. Host-scoped revocation
preserves other live grants; the last revoked grant invalidates credentials, so
a later explicitly approved repair cannot resurrect old tokens. A completed
device-wide revocation releases its provisional in-memory device fence, so a
later confirmed repair pairing for the same device ID is admitted without an
Access restart (it still rotates credentials; old tokens are not restored). The
durable device generation fence, revoked sessions and per-Host admission
denials remain: a new Cloud-signed login session for a session-only Device is
not authorized, and the repair lift is host-scoped so repairing one Host does
not reopen session-only sibling Hosts in the same workspace; each sibling Host
needs its own active repair grant. Session-only pairs have no grant-outbox
`RevocationNotice` row (declared RV-A-005 residual), so those Hosts rely on
Access denial and policy reconciliation rather than a notice frame. Successful
pairing with another Host preserves earlier credentials. Repairing the only
Host rotates its credentials; a repair with other live Hosts preserves their
credentials. A new invitation is a deliberate operator-authorized
re-enrollment, not automatic restoration of revoked access.

## Request forwarding

Durable commands travel over the device WebSocket request channels: a Device
publishes a `COMMAND` `HostRequest` to `host/{host}/device/{device}/command`,
reads state on `.../read`, renews its lease on `.../heartbeat`, and receives
`receipt`/`state`/`heartbeat-ack` frames on the server-origin lanes. The
handler:

1. authenticates the connection principal and live grant;
2. validates `expires_at`, protocol version, kind and command fields;
3. deduplicates `(host_id, device_id, command_id)`: retrying with the same
   `request_id` returns the durable receipt; a different `request_id` for an
   already-admitted `command_id` is rejected for that new identity (the receipt
   still names the durable command); a different digest for the same request
   returns `payload_digest_mismatch` without forwarding;
4. if registry presence says the host is offline, writes `host_offline` with
   `forward_state=none` and publishes nothing;
5. otherwise inserts `received`/`pending`, commits, then leases due rows with
   `SELECT ... FOR UPDATE SKIP LOCKED` and publishes binary protobuf outside
   the lease transaction;
6. records `published_once`; retries use the lease and attempt budget. Rows
   that were never published become `unknown` after exhaustion; rows that were
   published stay `received` until expiry or a later authoritative result.

`HostResult` updates only its `request_id` row, is validated against the
result channel host, and follows exactly:

```text
received      -> host_offline, rejected, host_accepted, succeeded, failed, unknown
host_accepted -> succeeded, failed, unknown
unknown       -> succeeded, failed
```

`host_offline`, `rejected`, `succeeded` and `failed` are final. `result_body`
is stored verbatim while the row has not expired. When a later authoritative
result is retained, it replaces the stored representation pair together: a new
inline `result_body` clears any earlier `result_reference`, and a result with
neither representation clears both, so `RequestState` never carries two
representations; a non-retained late result cannot restore content. A late
result may still advance the status copy, but expiry cleanup never repopulates
the bodies.

## Diagnostics

- `/healthz`: process liveness only.
- `/readyz`: database ping plus an established WebSocket data-plane listener; when
  temporary storage is enabled it also requires a writable quota directory and
  free space above the configured reserve.
- The legacy application `/metrics` route requires the Access admin bearer and exposes `http_request_duration_ms`, `http_request_errors_total{code}`,
  `host_request_duration_ms`, `host_request_errors_total`,
  `ws_route_errors_total`, `event_route_dropped_total`, `connected_hosts`,
  `connected_devices`, `revocation_latency_ms`,
  `request_forward_retries_total`, and the bounded `payload_*` series for
  headroom, ready/reserved/expired bytes, object and upload counts, expiry
  backlog, admission refusals, cleanup reclaims/retries and reconciliation
  actions. Attachment-part objects additionally export
  `whalerein_relay_attachment_reservations_total{mode,result}` (mode is
  `access-http` or `s3`; result is `ok` or `error`),
  `whalerein_relay_attachment_ready_bytes_total` for exact published
  ciphertext bytes, `whalerein_relay_attachment_fetches_total{result}` and
  `whalerein_relay_attachment_plans_total{result}` (result is `ok` or
  `error`), and `whalerein_relay_attachment_verifications_total{result}`
  (result is `found`, `missing`, `conflict`, `mismatch`, `unverifiable` or
  `error`; every result other than `found` is a verification failure).
  `whalerein_relay_verify_outcomes_total{result}` separately counts every
  verify attempt, including authentication and rate-limit failures (`found`,
  `unauthorized`, `forbidden`, `not_found`, `conflict`, `mismatch`,
  `rate_limited`, `error`). Only `PAYLOAD_PURPOSE_ATTACHMENT_PART` objects are
  counted by the attachment series, and no object, request, host, device or
  session identifier is a label.
- Logs are JSON with `trace_id`, request diagnostic id, status and duration.
  Host/device/request ids are masked with a per-process random HMAC salt,
  client addresses become `client_ref`/`client_ref_window`, and no plaintext
  address is logged. No token, password, body, ciphertext or private key is
  logged.

## Tests

Run from the repository root:

```bash
./repo check access
./repo test access
./repo test access --coverage
```

The [repo reference](../../tools/repo/README.md) defines project selection and
coverage gates; native Go tools remain available for specialized debugging.

Database and WebSocket integration tests run in the single Linux test container:

```bash
./repo test access
./repo test transport
```

Pytest owns isolated SQLite databases, the WebSocket fixture server, fixture callbacks, and native driver execution.
Go integration assertions use the `integration` build tag and are excluded from
unit execution. Each database test uses an isolated schema; transport fixtures
own their listeners instead of reusing development Access credentials. No opt-in
environment flags or host service setup are needed. See the
[integration guide](../../tests/integration/README.md).

Production TLS listeners and reverse-proxy routing
require deployment smoke tests in the target environment; see [testing policy](../../docs/testing.md).

### Request and revocation diagnostics

Search `trace_id` using the CLI Diagnostic ID. Host result logs use the trace
stored with the request and include `code`, `status`, `kind` and `duration_ms`.
HTTP 200 only describes transport success; `host_results_total{status,code}`
tracks applied host results with bounded enum labels.

`revocation committed` is logged before delivery, including when the host is
offline. Its `source` distinguishes `device_request` and `host_settings`.
Pairing failures now roll back atomically rather than compensating with grant
revocation. The device endpoint also accepts an administrator, so
`device_request` identifies the entry point rather than a human actor. Replay
logs include original revocation timestamps instead of implying a new revoke.

### Admission cache and load failures

The in-process grant admission cache stores active grants; inactive or absent
lookups are not negatively cached. A non-denied inactive or absent pair
therefore performs one bounded authoritative store read (`LoadTimeout`, default
250 ms; concurrent cold loads coalesce per key). With a healthy store the
allow/deny answers and existing `403 session_revoked`/`grant_revoked` reasons
are unchanged, and a renewed or newly admitted live session recovers without
waiting for the admission TTL or another Host reconcile. `Reconcile` and
`ReconcileHost` install persistent denials only for authoritative inactive
grant rows or existing local/device fences; `ReconcileHost` evicts cached keys
absent from its authority snapshot rather than turning one snapshot into a
sticky denial. If the bounded read fails or times out, `AuthorizeHost` returns
the existing retryable `503 authority_unavailable` where a previously cached
inactive entry returned terminal `403 grant_revoked`, and Host control-event
routing drops the event, increments `event_route_dropped_total`, logs `event
admission load failed` and returns an error instead of a silent known-denied
drop. The non-blocking `Check` path treats an inactive cached observation as
unknown and starts a bounded background load. No status/reason is added; expect
more `grant_admission_loads_total`, `grant_admission_denied_total` and
`grant_admission_load_errors_total` activity plus `grant load failed` / `event
admission load failed` warnings for stale-device traffic.

### Stable identity and complete-packet relay

Access delivers one complete binary frame per delivery and requires
`relay_version=6` on requests, results, events, readiness proofs and receive
advertisements. Epoch 5 and earlier are retired and rejected with
`protocol_version_incompatible`. A hop selects inline or reference from the exact encoded
packet and the minimum of the local profile, `ws.max_frame` and receiver packet limits;
an oversized durable body is staged as exact ciphertext and published only as a
packet-sized reference after staging completes (the Access publish path does not
yet wire the staging rewrite or consume peer budgets; see
[Known gaps](../../docs/architecture/access.md#known-gaps-and-open-decisions)).
Each connection uses ordered
per-channel queues with bounded depth, waiting bytes and in-flight work. There are
no fragments, reassembly buffers, transfer receipts or separate ACK channels.

Live previews are the second delivery class: the Host publishes directly to
`host/{host}/device/{device}/live` and Access authorizes the grant in-process
and fans out the exact opaque `EventEnvelope` best effort (no ACK). Live
bypasses the durable outbox, receipt and notice paths; a missing session or
full outbound buffer drops the preview instead of blocking control. Control
remains reliable and ordered.

Packet, envelope, concurrency, reservation and transfer budgets come from the
`transport:` configuration block and its packaged profile. Explicit overrides
must satisfy the same relations. The HTTP
result-body budget derives from the selected profile (24 MiB for the default
16 MiB envelope) so base64 expansion and JSON framing always fit. Configuration
changes take effect only after a process restart.

Object transport uses relay epoch 6 and exactly one deployment-fixed backend.
`access-http` streams ciphertext in one authorized object `GET` under a local
read lease; `s3` returns per-part signed upload grants and a short-lived
`RelayObjectDownloadPlan` JSON from the same `GET`, and owns Complete/Abort.
SQLite remains authoritative in both modes, and the payload volume exists only
for `access-http`. A wrong backend, expired plan or part-manifest mismatch is a
typed transport error; there is no automatic retry through the other backend.
Revocation fences new authorization and future plan issuance, but an S3 URL
already issued can read ciphertext until its presign TTL expires; supported
receivers reject late revoked results. Part grants report an expiry anchored to
the clock sample taken before signing, so the reported `part_expires_at_unix_ms`
never exceeds the object reservation. A prepared S3 reservation is fenced by
reconciliation only after the later of `upload_timeout` and the presigned part
grant window (`presign_ttl`, clamped by the object expiry), so a slow multi-part
upload is not expired while its part grants are still valid; once that window
passes, abandoned uploads are fenced and cleanup aborts them. S3 publication and
verification hash the actually stored bytes with a bounded authenticated
`GetObject`: the upload-time `whalerein-sha256` metadata is self-attested and is
never accepted as content proof. `Finish`/`Recover` reject wrong stored bytes
and cache the verified SHA-256 against the immutable `(key, ETag, length)`
tuple in memory; `Stat` reuses that verified digest on an unchanged `HeadObject`
ETag+length hit and falls back to streaming `GetObject` on a cold cache, ETag
change, or missing ETag. A real provider signs with its own clock
at call time, so the issued URL can outlive the reported expiry (and the object
reservation) by at most the presign call duration, bounded by the provider read
timeout; Access refuses to serve an expired object and cleanup aborts its
upload, so this is a metadata residual rather than a data-access window.

Pairing consumes the invitation and writes device/grant/activation-outbox state
in one SQLite transaction. The existing requests queue retries idempotent
host COMMIT delivery until its deadline, including after Access restart. IDs
cannot be rebound to another public-key fingerprint while a live grant pins
that key (the current enrollment generation or Standalone generation zero); an
unrevoked grant left behind by a superseded enrollment generation does not
block a repair with a rotated key. Pairing recovery reuses the identity; it
never revokes an older active grant as compensation.

HELLO/FINISH claims on one invitation serialize in process. An overlapping
claim that cannot acquire the invitation lock before its deadline is
`409 conflict` (`ErrClaimBusy`) although no durable state changed, so a caller
may retry the same confirmed request. Core's pairing poll currently retries
only transport/unavailable and `pairing_committed_unconfirmed`; a non-polling
HELLO/FINISH collision can therefore fail terminally until Core retries that
conflict or a dedicated retryable code is agreed.

A Device advertises readiness on its own device channel and subscribes only to
its own event, notice and live channels; it no longer publishes an
acknowledgement. A Host publishes live previews only on its own `/live`
channel. Access authorizes every subscription against the live grant.

## Managed Device sessions

In External account mode, configure `external.session_environment`,
`external.session_authority_revision` and `external.require_device_session: true`.
The flag is mandatory: Access always verifies the signed App-session permit in
external mode, so disabling it would reject every device credential. Readiness
requires the WebSocket data plane and a fresh revocation cursor. The cutover denies legacy Device credentials on HTTP
and the data plane and disables invitation pairing on that deployment. Standalone
instances continue to use local invitations and local Device credentials.

The external account service returns a signed `ExternalAuthorization` to the
client, which presents it directly to Access as its bearer credential. Access
verifies the signature with the pinned account-service key and admits the
session locally; nothing is pushed to a node to make a login work. The
authorization uses the existing canonical signing input and this field mapping.

| Field | Managed Device session value |
| --- | --- |
| `purpose` | `device_session` |
| `operation_id` | Session ID, equal to the path ID |
| `precondition` | Configured account environment |
| `enrollment_revision` | Configured serving authority revision |
| `expected_revision` | Increasing decimal permission revision |
| `nonce` | Raw SHA-256 of the Device proof challenge credential |
| `device_public_keys` | One 32-byte Device Noise public key |
| `device_id`, `workspace_id`, `region_id` | Device, workspace and region bound to the permit |
| `issued_at_unix_ms`, `expires_at_unix_ms` | Permission window, capped at five minutes by Access |

The account service proves possession of the Device key before issuing the
signed permit. Access checks the fingerprint against the durable grant when
authorizing Host traffic. HTTP and the WebSocket handshake both use the signed
permit as their bearer; the WS handshake also requires the `whalerein.v1`
subprotocol and a fresh REAUTH before the permit expires. The
permit lifetime is capped at five minutes, so a revoked session stops working
even if no revocation message arrives. Managed pairing uses the
same regional bearer and binds the signed pairing authorization's
`precondition` to the session ID. Existing grants require a verified Host
activation before they can carry traffic.

An authenticated regional client can use
`GET /v1/external/hosts/{host_id}/pairings/{operation_id}` to read a known
pairing outcome under its current Device and workspace. The response contains
a `state` of `pending`, `ready`, or `terminal`. A `ready` outcome also carries
the committed Host-owned `grantId` so a recovering Device can re-establish its
channel without replaying FINISH. An unknown operation returns `404`. It leaves
the outcome unresolved if the original region is unavailable.

Revocation is the only account-service-to-Access control channel. Access pulls
`GET /api/v1/nodes/revocations?since=<cursor>` with its node credential,
persists a monotonic cursor, commits the local terminal fence and only then
closes the matching live WebSocket connections. The fence is written before the
close, so a racing admission is already refused. A node that cannot prove its
cursor is fresh within `external.sync.fresh_window` (default 60s) refuses new
managed sessions instead of admitting a possibly revoked one. The log carries
`session_revoked`, `host_removed`, `device_revoked`, and `device_cleared`; the
last is emitted by client-key rotation and removes the listed Host-scoped
Device tombstone so the rotated installation can re-pair. Older Access nodes
skip unknown kinds and retain the tombstone, so upgrade Access nodes before
relying on rotation re-pair.

Cursor `0` is both the initial state of a brand-new database and the
proven-current state of a node that synced an empty log before it admitted
grants or sessions. `revocation_cursor.ever_synced` records whether the node
ever completed a sync. A node that never synced baselines its cursor at
Central's compaction watermark instead of wedging a fresh deployment; a
previously synced zero cursor that missed purged entries fails closed with
`ErrRevocationGap` like any other compacted cursor, clears freshness, and stays
closed across restarts. Recovery is a rebuilt node database; re-enrolling a
node that keeps its database does not reset the latch. The latch is documented
in [Access architecture](../../docs/architecture/access.md).

Advancing the configured serving authority gates old credentials on HTTP and
the WebSocket data plane and prevents prior-authority queued work from forwarding. The operator
must enforce exclusive serving authority and current revocation state before
promoting a different region or a restored database.

## Standalone backup and restore

Stop Access before taking the copy. The installation key is the original
credential, not a key generated after the disk was lost. The manifest binds the
database digest, installation id, quiesced flag and authorization revision with
an HMAC.

```sh
# create: database is copied and the manifest is written beside it
whalerein-access-backup create \
  --database /var/lib/whalerein/data/access.db \
  --out /backup/access.db \
  --installation-id <id> \
  --key-file /run/secrets/standalone-key \
  --revision <final-authorized-revision>

# verify: floor is the greatest revision independently known committed
whalerein-access-backup verify \
  --database /backup/access.db --manifest /backup/access.db.json \
  --installation-id <id> --key-file /run/secrets/standalone-key \
  --floor <proven-revision>

# restore only onto a new, empty path
whalerein-access-backup restore \
  --backup /backup/access.db --manifest /backup/access.db.json \
  --target /var/lib/whalerein/data/access.db \
  --installation-id <id> --key-file /run/secrets/standalone-key \
  --floor <proven-revision>
```

A stale or unprovable backup is refused. After restoring, start Access with the
same installation key; a backup below the proven floor requires a fresh
authority and explicit re-pairing.
