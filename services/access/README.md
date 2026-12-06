# WhaleRein Access

Internal design: [Access architecture](../../docs/architecture/access.md).

WhaleRein Access is the Standalone-mode Go modular monolith for transport
authorization, one-time pairing, `HostRequest` copies, and encrypted message
relay. It owns one local SQLite database and one local MQTT 5 broker session. It does
not execute DSH business logic and never parses encrypted payloads.

The wire contract is `proto/v1/WIRE.md` and `proto/v1/whalerein.proto`. HTTPS
uses proto3 JSON; MQTT uses binary protobuf. There is no second schema.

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
│  ├─ events                  device event routing by outer device_id
│  ├─ broker                  MQTT 5 client, presence, callbacks support
│  ├─ store                   node-local SQLite state and migrations
│  └─ diagnostics             logs, /healthz, /readyz, /metrics
└─ pkg/                       Go packages shared with Cloud and tools
   ├─ identity                identity and signing primitives
   └─ routeproof              route and summary signature verification
```

Dependency direction: `httpapi -> auth,pairing,requests,payload`; `requests,events ->
store,broker`; `pairing -> store,broker`; `auth -> store`; `payload -> store`; `auth` never imports
`broker`, `broker` never imports `auth`, and `httpapi` never touches
SQLite or MQTT directly. No other Access node shares its store or broker.

## Local SQLite schema

All Access replicas must run the same version during a schema upgrade. Stop old
replicas before applying migration 008 and start only versions that enforce its
pairing fences; older binaries do not honor those fences. The migration invalidates
unfinished pre-upgrade pairing intents whose ordering cannot be proven; clients
must use a fresh invitation after receiving the explicit invalidation response.
Already committed pairing receipts keep their existing recovery rules.

Before migration 010, stop all older Access processes; older code does not
verify the durable COMMIT binding before trusting Host confirmation. Do not
run old and new Access binaries together. The migration ledger prevents an
older binary from starting against the newer schema. There is no lossless
downgrade procedure for the new proof state; do not remove the migration or
proof columns to bypass that check.

Pairing admission checks the original invitation, pending intent and COMMIT
deadlines again after Host replies and database lock waits. Its final transaction
check uses the later of the current Access and local storage clocks; FINISH also
preserves its earlier Access observation. A clock that runs ahead can cause early rejection;
the check does not promise that the physical database commit finishes before the
deadline.

Migration 010 also records whether request/result bodies have been cleared.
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
an independent cryptographic signature. Broker topic and request/result identity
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
| `requests` | the one request/status copy plus forwarding lease |
| `temporary_ciphertext_objects` | node-local ciphertext scope, state, reserved/exact bytes, digest, hard expiry, reader count and cleanup retries |
| `temporary_ciphertext_leases` | idempotent reader leases |

Important constraints and indexes:

- `device_credentials.auth_hash` unique; devices store no duplicate credential hash.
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
live or pending cleanup. Object ids, paths, ciphertext and credentials are never
logged.
Presence remains broker-derived. No users, subscriptions or payment records
are stored. Standalone is the default. External account mode validates signed
Host and Device authorization against the configured issuer and region.

Cleanup runs every `cleanup.interval`:

- expired pairing operations and `pairing_tokens` are deleted after `pairing_token_retention`;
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
export WHALEREIN_BROKER_PASSWORD='replace-me-three'
export WHALEREIN_INTERNAL_TOKEN='replace-me-four'
export WHALEREIN_BROKER_URL='tcp://127.0.0.1:1883'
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
| `listen` / `internal_listen` | public and internal listener addresses |
| `public_url` | public Access URL used in pairing URIs |
| `database_path` | absolute path to this node's SQLite database; it is never a network DSN |
| `external.control_url` | Central base URL for managed node registration and heartbeats |
| `external.node_id` / `external.incarnation` | This node's registered identity; a replacement disk gets a fresh incarnation |
| `external.node_token` | Per-node bearer credential; Central holds the same value in `WHALEREIN_NODE_TOKENS` |
| `external.node_capacity` | Whole-Host placement capacity advertised in the heartbeat |
| `admin_token` | admin bearer for `DELETE /v1/devices/{id}`. The Host signs local owner invitation and grant revocation requests with Ed25519 |
| `host_provisioning_token` | shared deployment provisioning token |
| `broker.url` | Access MQTT URL (`tcp://`, `tls://`, ...) |
| `broker.public_url` | MQTT URL advertised in `whalerein://pair?...&mqtt=...` |
| `broker.username` / `broker.password` | Access broker credential |
| `broker.ca_file` / `server_name` | MQTT TLS verification; a CA file must exist and contain a PEM certificate, and `insecure_skip_verify` is rejected for a remote broker and when a CA file is set |
| `line.policy_ttl` | Broker policy validity sent with each update |
| `line.reconcile_interval` / `heartbeat_interval` | Policy reconcile and validity refresh cadence |
| `line.operation_timeout` | Bounded broker control operation |
| `admission.max_entries` / `ttl` / `load_timeout` | Local grant cache bounds |
| `admission.max_background_loads` | Bounded asynchronous cold loads |
| `internal.callback_token` | value of `X-Whalerein-Internal-Token` |
| `pairing.*` | invitation TTL, claim timeout/TTL, failure budget |
| `requests.*` | max TTL, forward interval, lease, retry, attempts, batch |
| `revocation.ack_timeout` | host acknowledgement wait |
| `presence.cache_ttl` | broker presence cache |
| `cleanup.*` | cleanup interval and token retention |
| `storage.backend` | required, exactly `access-http` or `s3`; one fixed object transport per deployment, changed only after drain and verified cleanup |
| `storage.*` | `access-http` quota directory: enabled/root, node/owner id, per-object/host/node bytes, object and active-upload counts, free-space reserve, retention cap, cleanup and I/O timeouts |
| `storage.s3.*` | `s3` provider: bucket, region, optional endpoint and path style, safe prefix, part size, presign TTL and credentials; no credentials are logged |
| `protocol.version` | supported wire version; only version 2 is accepted, and any other value fails startup with the supported range |
| `http.client_address.trusted_proxies` | CIDRs allowed to set `X-Whalerein-Client-IP`; empty means direct deployment |
| `http.client_reference.key` / `window` | 256-bit master key (standard base64) and `monthly`/`daily` pseudonym window; the key is a secret and no reference is emitted without it |
| `log.level` | `debug`, `info`, `warn`, `error` |

Tokens, passwords, API keys and database URLs are never logged. `Redacted()`
is the only startup summary.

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

If `broker.public_url` is omitted, Access derives `mqtts://<public-host>:443`
from an `https` `public_url` (or `mqtt://<host>:1883` from `http`) and logs a
warning. Set it explicitly for self-hosted brokers and official 443/ALPN.

## Docker Compose

The Access server image is built by `deploy/docker/access.Dockerfile` and is
part of `deploy/compose/stack.yaml` together with Mosquitto 2.1.4. Copy
`deploy/.env.example` to `deploy/.env` and set a private internal token first:

```bash
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
curl -sS http://127.0.0.1:8080/readyz
```

Access runs its embedded migration before serving traffic; no separate
`createdb`/`psql` step is needed. The compose credentials are development
defaults and must be replaced for a shared deployment.

### Node metrics

Set `WHALEREIN_INTERNAL_ADDR` to a literal loopback address with a port, such as
`127.0.0.1:9080`, to provide Prometheus `GET /metrics` on a dedicated listener.
Requests on this listener need no bearer token. The application listener removes
its legacy authenticated metrics route when the dedicated listener is enabled.
The broker callback listener and token are configured separately.

Hosted deployments can set `WHALEREIN_RELEASE_VERSION` and
`WHALEREIN_RELEASE_RING` for the `whalerein_access_info` gauge. The dedicated
listener also reports broker-derived online Hosts, live MQTT connections, HTTP
response counts by method, route and status, and latency in seconds.

The Access metrics endpoint exports bounded operational signals, including
`access_control_last_success_unix_seconds` for Central control freshness and
`access_route_attach_total{outcome}` / `access_route_close_total{outcome}` for
Host route changes. Labels are bounded enums and never include Host/Device IDs,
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

## Local run

Go 1.26+ is required. The root `go.mod` selects Go 1.27.4 for development when toolchain switching is enabled.
If Compose Access
is already running, stop it first with
`docker compose --env-file deploy/.env -f deploy/compose/stack.yaml stop access` to free its listeners.

```bash
# Dependencies only; the Access process runs natively below.
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d mosquitto
# Access creates its SQLite database under the mounted data volume.

# Validate config and apply versioned migrations.
cp services/access/config.example.yaml services/access/config.yaml
# Set database_path to a writable file on the node's own disk, for example
# /var/lib/whalerein/data/access.db
go run ./services/access/cmd/server -config services/access/config.yaml -check-config
go run ./services/access/cmd/server -config services/access/config.yaml -migrate-only

# Run public :8080 and internal :8081.
go run ./services/access/cmd/server -config services/access/config.yaml
```

Endpoints:

```text
GET    /healthz     process liveness, always 200 while serving
GET    /readyz      database ping plus write probe and established MQTT session
GET    /metrics     Legacy Prometheus exposition (admin bearer; dedicated listener disables this route)
POST   /v1/pairing/invitations
POST   /v1/pairing/claims
GET    /v1/hosts
POST   /v1/hosts/{host_id}/requests
GET    /v1/requests/{request_id}
POST   /v1/requests/{request_id}/heartbeat
DELETE /v1/devices/{device_id}
POST   /v1/hosts/{host_id}/devices/{device_id}/revocation
POST   /v1/enrollments/hosts
POST   /v1/enrollments/devices/pairing
GET    /v1/enrollments/hosts/{host_id}/devices/{device_id}
POST   /v1/enrollments/hosts/{host_id}/devices/{device_id}/revocation
GET    /v1/enrollments/hosts/{host_id}
GET    /v1/operations/{operation_id}
```

The external account endpoints are registered in every build. A Standalone
deployment answers them with `501 unsupported_capability` instead of a `404`
that would look like a mistyped path. Compare the [wire contract](../../proto/v1/WIRE.md)
for message details; the authoritative route table is
[`server.go`](internal/httpapi/server.go).

Method handling is explicit:

- A known path with the wrong method is `405` with an `Allow` header.
- `OPTIONS` on a known path is `204` with `Allow`; on an unknown path it is `404`.
- `HEAD` is served by the `GET` route with status and headers but no body.
- An unknown path is always `404 not_found`.

Internal routes are bound only on `internal_listen` and require the fixed
header `X-Whalerein-Internal-Token`:

```text
POST /internal/broker/connect
```

`POST /internal/broker/connect` is the only internal route: it answers one
deferred Mosquitto CONNECT with the versioned policy text. There is no
per-operation ACL or presence callback.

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
Repeated admin revocation of an existing Device also returns `204`. A device that revoked itself can no longer authenticate with that
credential, so its retry answers `401 unauthorized`; clients should treat that
as the already-revoked terminal state. A valid device token for another device
is `403 forbidden`, and an unknown target is `404 not_found`.

HTTP errors are `ErrorResponse` JSON with a stable `ErrorCode` name. Public
requests may carry `X-Whalerein-Trace-Id`; Access echoes it only when it matches
`[A-Za-z0-9._:-]{1,128}` and otherwise generates a fresh id, so client text
cannot forge log records. Access logs include that trace id but never request
or result bodies.

Create the invitation from the local Hub owner view. Access accepts only a
Host-signed invitation request and uses the signature's Host identity to
scope the invitation.

The invitation request returns 404 until the host has authenticated to the
broker at least once (`hosts` row created on first auth). The pairing URI
contains `v`, `access`, optional `mqtt`, `host`, the one-time `token`, and `exp`
(the invitation expiry in whole Unix seconds, also returned as
`expiresAtUnixMs`, so clients can reject an expired link locally).

## Mosquitto line

Access expects a Mosquitto 2.1.4 broker with the WhaleRein plugin described in
[the Mosquitto line architecture](../../docs/architecture/mosquitto.md). The broker
validates CONNECT, publish, subscribe, delivery and Will decisions locally; it
does not ask Access per operation.

### Deferred CONNECT validation

The plugin posts form-encoded credentials to the internal listener and installs
the returned policy for that connection:

```http
POST http://127.0.0.1:8081/internal/broker/connect
Content-Type: application/x-www-form-urlencoded
X-Whalerein-Internal-Token: <internal.callback_token>

clientid=...&username=...&password=...&will=<optional will topic>
```

The response is a versioned policy with the principal, its complete ACL set,
the monotonic revision and (for devices) the authorized Will topic:

```text
whalerein/1
ok
kind device
device dev_123
revision 7
ready 1
will whalerein/v1/presence/device/dev_123
acl subscribe 7 host_1 whalerein/v1/h/host_1/d/dev_123/event
...
```

Any other response is a denial. Access accepts `username=access` with the broker
password, `username=host:{host_id}` with the provisioning token, and
`username=device:{device_id}` with a transport token that has at least one live
grant. A Will topic outside the device policy is denied.

### Local ACL rules

| Principal | Subscribe | Publish |
|---|---|---|
| Access (plugin-local) | results, events, live previews, device wills, device ready advertisements, self-status service replies, control replies/events | own-host requests, self-status service requests, device events/notices, device live previews, host presence, `$CONTROL/whalerein/v1` |
| Host | own `whalerein/v1/h/{host}/request`, `presence` and `svc/self-status/request` | own `result`, own `event`, own `live` and `svc/self-status/reply` |
| Device | own `.../event`, `.../notice` and `.../live` for each live grant | own `.../ready` and own Will topic |
| Probe | none | none |

Host and device topics may not contain wildcards. A revoked grant removes its
local ACL entries and closes the superseded connection. The
`svc/self-status` subtree is service-only: no Device policy ever contains it, so
a Device cannot publish or subscribe on the bounded bootstrap lane even while it
holds another live grant.

### Presence and revocation

Primary presence comes from ordered broker connection notifications on
`whalerein/v1/control/events`. On connect, Access requests a broker snapshot with
a sequence boundary, then applies later notifications in order. A delayed
notification for a superseded connection identity is ignored. The device last
will and the Host `HostReady` result remain the existing fallbacks when a
notification is lost. Presence stays unavailable until the first snapshot
establishes current state.

Revocation installs a local Access deny before the SQLite write, then denies
the matching broker scope and closes the device connection through
`$CONTROL/whalerein/v1`. Completion requires the durable commit, the broker
acknowledgement and the closure. Without a control path the broker fails closed
after its bounded policy validity window.

### Active disconnect and revocation

Access issues private control operations on `$CONTROL/whalerein/v1`:

```text
op kick
username device:{device_id}
```

The plugin disconnects matching connections and acknowledges the operation. A
Host-scoped revocation denies that exact grant scope; a device-wide revocation
denies each affected grant and then disconnects the device.

Revocation writes `grants.revoked_at` first. Access also installed a local
admission deny before the write, so event forwarding and broker policy updates
stop immediately. Access then disconnects the device, publishes
`RevocationNotice` to the host, and writes `replayed_at` only after
`RevocationAck`. On every host Ready signal it replays all pending revocations
and publishes a final empty `RevocationNotice`; both batches are acknowledged.

### TLS

For production set TLS on both links:

```yaml
broker:
  url: "tls://mqtt.internal:8883"
  ca_file: "/etc/whalerein/ca.pem"
  server_name: "mqtt.internal"
  public_url: "mqtts://access.example.com:443"
```

Nginx terminates public TLS/ALPN `mqtt` on 443 and proxies to the broker; the
self-hosted deployment exposes an explicit `mqtts://host:8883` instead. Access
itself does not terminate client MQTT TLS.

## Pairing and recovery

1. Admin or the enrolled Host creates a one-time invitation. Access stores its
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

Global device revocation invalidates all its credentials. Host-scoped revocation
preserves other live grants; the last revoked grant invalidates credentials, so a
later explicitly approved repair cannot resurrect old tokens. Successful pairing
with another Host preserves earlier credentials. Repairing the only Host rotates
its credentials; a repair with other live Hosts preserves their credentials. A new invitation is a deliberate
operator-authorized re-enrollment, not automatic restoration of revoked access.

## Request forwarding

`POST /v1/hosts/{host_id}/requests`:

1. authenticates the device bearer token and live grant (HTTP layer);
2. validates `expires_at`, protocol version, kind and command fields;
3. deduplicates `(host_id, device_id, command_id)`: same digest returns the
   existing row, a different digest returns `payload_digest_mismatch` without
   forwarding;
4. if broker presence says the host is offline, writes `host_offline` with
   `forward_state=none` and publishes nothing;
5. otherwise inserts `received`/`pending`, commits, then leases due rows with
   `SELECT ... FOR UPDATE SKIP LOCKED` and publishes binary protobuf outside
   the lease transaction;
6. records `published_once`; retries use the lease and attempt budget. Rows
   that were never published become `host_offline` after exhaustion; rows that
   were published stay `received` until expiry.

`HostResult` updates only its `request_id` row, is validated against the
result topic host, and follows exactly:

```text
received      -> host_offline, rejected, host_accepted, succeeded, failed, unknown
host_accepted -> succeeded, failed, unknown
unknown       -> succeeded, failed
```

`host_offline`, `rejected`, `succeeded` and `failed` are final. `result_body`
is stored verbatim while the row has not expired. A late result may still advance the status copy, but expiry cleanup never repopulates the bodies.

## Diagnostics

- `/healthz`: process liveness only.
- `/readyz`: database ping plus an established, subscribed MQTT session; when
  temporary storage is enabled it also requires a writable quota directory and
  free space above the configured reserve.
- The legacy application `/metrics` route requires the Access admin bearer and exposes `http_request_duration_ms`, `http_request_errors_total{code}`,
  `host_request_duration_ms`, `host_request_errors_total`,
  `mqtt_route_errors_total`, `event_route_dropped_total`, `connected_hosts`,
  `connected_devices`, `revocation_latency_ms`,
  `request_forward_retries_total`, and the bounded `payload_*` series for
  headroom, ready/reserved/expired bytes, object and upload counts, expiry
  backlog, admission refusals, cleanup reclaims/retries and reconciliation
  actions. Attachment-part objects additionally export
  `whalerein_relay_attachment_reservations_total{mode,result}` (mode is
  `access-http` or `s3`; result is `ok` or `error`),
  `whalerein_relay_attachment_ready_bytes_total` for exact published
  ciphertext bytes, `whalerein_relay_attachment_fetches_total{result}` and
  `whalerein_relay_attachment_verifications_total{result}` (result is `found`,
  `missing` or `error`). Only `PAYLOAD_PURPOSE_ATTACHMENT_PART` objects are
  counted, and no object, request, host, device or session identifier is a
  label.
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

Database and MQTT integration tests run in the single Linux test container:

```bash
./repo test storage
./repo test transport
```

Pytest owns isolated SQLite databases, Mosquitto, fixture callbacks, and native driver execution.
Go integration assertions use the `integration` build tag and are excluded from
unit execution. Each database test uses an isolated schema; transport fixtures
own their listeners instead of reusing development Access credentials. No opt-in
environment flags or host service setup are needed. See the
[integration guide](../../tests/integration/README.md).

Production TLS listeners, reverse-proxy ALPN and live broker administration
require deployment smoke tests. Package and FakeDSH integration results do not
establish those behaviors; see [testing policy](../../docs/testing.md).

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

### Stable identity and complete-packet relay

Access publishes one complete MQTT 5 message per PUBLISH and requires
`relay_version=6` on requests, results, events, readiness proofs and receive
advertisements. Epoch 5 and earlier are retired and rejected with
`protocol_version_incompatible`. A hop selects inline or reference from the exact encoded
packet and the minimum of the local profile, broker and receiver packet limits;
an oversized durable body is staged as exact ciphertext and published only as a
packet-sized reference after staging completes. Each connection uses ordered
per-topic queues with bounded depth, waiting bytes and in-flight work. There are
no fragments, reassembly buffers, transfer receipts or device ACK topics.

Live previews are the second delivery class: Access subscribes to
`whalerein/v1/h/+/live`, checks the same grant as control events and republishes
the exact opaque `EventEnvelope` to `whalerein/v1/h/{host}/d/{device}/live` at
QoS 0. Live bypasses the ordered queue and every durable outbox, receipt or
notice; a missing session, failed handoff or full bounded live slot set drops the
preview instead of blocking control. Control remains QoS 1 and ordered.

Packet, envelope, concurrency, reservation and transfer budgets come from the
`transport:` configuration block and its packaged profile; `receive_maximum`,
`send_in_flight`, `send_queue_depth` and `send_queue_bytes` bound the ordered
publisher. Explicit overrides must satisfy the same relations. The HTTP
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
receivers reject late revoked results.

Pairing consumes the invitation and writes device/grant/activation-outbox state
in one SQLite transaction. The existing requests queue retries idempotent
host COMMIT delivery until its deadline, including after Access restart. IDs
cannot be rebound to another public-key fingerprint. Pairing recovery reuses
the identity; it never revokes an older active grant as compensation.

A Device publishes its own `.../d/{device_id}/ready` receive advertisement and
subscribes to its own event, notice and live topics; it no longer publishes an
acknowledgement. A Host publishes live previews only on its own
`.../live` topic. Keep the broker policy version-aligned with Access and clients.

## Managed Device sessions

In External account mode, configure `external.session_environment` and
`external.session_authority_revision` to match the selected account service.
Enable `external.require_device_session` after the account service and clients
support session credentials. Readiness requires the managed-session capability
from the Mosquitto plugin. The cutover denies legacy Device credentials on HTTP
and MQTT and disables invitation pairing on that deployment. Standalone
instances continue to use local invitations and local Device credentials.

The external account service installs a signed `ExternalAuthorization` using
the Access admin credential on
`POST /v1/external/sessions/{session_id}/permission`. The authorization uses
the existing canonical signing input and this field mapping.

| Field | Managed Device session value |
| --- | --- |
| `purpose` | `device_session` |
| `operation_id` | Session ID, equal to the path ID |
| `precondition` | Configured account environment |
| `enrollment_revision` | Configured serving authority revision |
| `expected_revision` | Increasing decimal permission revision |
| `nonce` | Raw SHA-256 of the UTF-8 regional credential |
| `device_public_keys` | One 32-byte Device Noise public key |
| `device_id`, `workspace_id`, `region_id` | Device, workspace and region bound to the permit |
| `issued_at_unix_ms`, `expires_at_unix_ms` | Permission window, capped at five minutes by Access |

The account service proves possession of the Device key before issuing the
signed permit. Access checks the fingerprint against the durable grant when
authorizing Host traffic. HTTP uses the regional bearer. MQTT uses username
`session:<session_id>` and client ID `whalerein-session-<session_id>`, with the
usual optional lower-case alphanumeric process suffix. Managed pairing uses the
same regional bearer and binds the signed pairing authorization's
`precondition` to the session ID. Existing grants require a verified Host
activation before they can carry traffic.

An authenticated regional client can use
`GET /v1/external/hosts/{host_id}/pairings/{operation_id}` to read a known
pairing outcome under its current Device and workspace. The response contains
a `state` of `pending`, `ready`, or `terminal`. An unknown operation returns
`404`. It leaves the outcome unresolved if the original region is unavailable.

`POST /v1/external/sessions/{session_id}/revocation` accepts the admin
credential and JSON `{"revision": 3}`. Access persists a terminal fence,
blocks pending admission and forwarding, closes matching live MQTT
connections, and queues exact cancellation as needed. Acknowledgment covers
the broker connected to this Access process. Other independently connected
brokers reconcile against the same regional database and stop live access
when their local policy window closes. Deployments with multiple independent
brokers need regional acknowledgment coordination before treating a single
broker reply as region-wide confirmation.

Advancing the configured serving authority gates old credentials on HTTP and
MQTT and prevents prior-authority queued work from forwarding. The operator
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
