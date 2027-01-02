# WhaleRein deployment assets

Standalone self-hosting uses one open-source Access program and one local
SQLite database. Access serves the HTTP API and the authenticated WebSocket
data plane itself; the Compose stack publishes loopback plaintext, and
production terminates TLS in front. Each Access node is
independently deployable. This directory contains the single-node Compose stack
only.
Core, Access and the DSH plugin do not read Compose settings.

This is the current standalone stack, not a verified multi-instance deployment.
The proposed [Access redesign](../docs/architecture/access-evolution.md) defines
future regional roles and automation separately from these working instructions.
Shutdown, bounded log rotation, request-retention capacity, SQLite failure
handling, backup/restore validation and the rolling-upgrade window are documented
in [deployment operations](../docs/deploy.md).

```text
Client (whalerein CLI)
  │ HTTPS + WebSocket (wss://<node>/v1/ws)
  ▼
WhaleRein Access ── local SQLite
  │ in-process WebSocket routing
  ▼
DSH host (whalerein-dsh plugin + DSH)
```

## Layout

```text
deploy/
├─ .env.example                     # Tracked example Compose environment (no secrets)
├─ compose/stack.yaml               # Access only
├─ compose/access.yaml              # Access config mounted into the stack
└─ docker/access.Dockerfile         # Access server image with SQLite storage
```

The Compose stack mounts `whalerein-access-data` at
`/var/lib/whalerein/data` for SQLite in both object-transport modes. The
optional `whalerein-access-payloads` volume at `/var/lib/whalerein/payloads` is
used only by the `access-http` backend. An `s3` deployment does not use a local
payload volume and may remove that mount and volume declaration. All mounts are
node-local and are never synchronized to an account service.

## One-command stack

Access is the only data-plane process. It authenticates every WebSocket
connection with a signed device permit or a Host credential, derives channel
authorization from the durable grants, and meters and enforces connections
in-process, with no separate policy projection or presence reconciliation process.

```bash
cp deploy/.env.example deploy/.env
chmod 600 deploy/.env   # owner-only secrets; edit the placeholders first; .env is untracked
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d --build
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml ps
curl -sS http://127.0.0.1:8080/readyz
```

Compose owns server-stack lifecycle. Run `up -d --build` to check current image
inputs through Docker's build cache. For native Access debugging, run the Access
binary directly and follow [Access development](../services/access/README.md).
Project processes are not started by the repository task tool.

The published ports are loopback-only:

```text
Access HTTP      http://127.0.0.1:8080
Access WebSocket ws://127.0.0.1:8080/v1/ws
```

Stop the stack while preserving the SQLite data volume:

```bash
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml down
```

`down` keeps the named data and payload volumes. The payload volume is
disposable and exists only for `access-http`; the data volume is the only local
durable authority in both modes. Remove either volume explicitly only when
decommissioning the node.

## Local SQLite

Access owns one versioned schema in
`services/access/internal/store/migrations_sqlite/001_schema.sql`.
`schema_migrations` records the name and checksum. The schema includes Host
identities, credential hashes, grants, pairing operations, requests, device
sessions and temporary ciphertext metadata. Access opens the file named by
`database_path`, applies the schema at startup and refuses an unknown newer
checksum before `/readyz` turns green.

```bash
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml up -d
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml stop access
```

## Access

The image is built from `deploy/docker/access.Dockerfile`. Its config is
`deploy/compose/access.yaml`. Secrets come from the Compose environment:

| Variable | Purpose |
|---|---|
| `WHALEREIN_DATABASE_PATH` | absolute local SQLite path |
| `WHALEREIN_ADMIN_TOKEN` | Administrator bearer token: required by the Standalone admin listener and accepted on the retained admin routes |
| `WHALEREIN_HOST_PROVISIONING_TOKEN` | Legacy pre-shared token, still required by the config schema; a Standalone Host no longer authenticates with it (per-Host enrollment credentials replace it) |
| `WHALEREIN_CLIENT_REF_KEY` | Optional 256-bit standard base64 key for windowed client-address pseudonyms; empty emits only `client_addr_status` |
| `WHALEREIN_TRANSPORT_PROFILE` | Packaged transport profile (`default`, `compact` or `roomy`); must match the Host and clients |
| `WHALEREIN_STORAGE_BACKEND` | Required object transport for this deployment: `access-http` (default) or `s3`, fixed until drained |
| `WHALEREIN_S3_BUCKET` / `WHALEREIN_S3_REGION` | S3 bucket and region; required only for `s3` |
| `WHALEREIN_S3_ENDPOINT` | Optional S3-compatible endpoint; empty selects the provider default |
| `WHALEREIN_S3_ACCESS_KEY_ID` / `WHALEREIN_S3_SECRET_ACCESS_KEY` | S3 credentials; required only for `s3` and never logged |
| `WHALEREIN_S3_SESSION_TOKEN` | Optional temporary-credential session token |

The tracked [`deploy/.env.example`](.env.example) lists these inputs without
secrets. Copy it to an untracked `deploy/.env` and edit the placeholders before
sharing the stack. Development defaults remain in
`deploy/compose/stack.yaml`.

Standalone Host enrollment uses a loopback-only management listener inside the
container (`admin_listen`, default `127.0.0.1:8081`). Compose does not publish
that port. Mint the one-time registration URI from inside the container, where
`WHALEREIN_ADMIN_TOKEN` is already in the environment:

```bash
docker exec whalerein-access whalerein-access enroll-host
docker exec whalerein-access whalerein-access hosts list
docker exec whalerein-access whalerein-access hosts revoke <host-id>
```

The printed `whalerein://enroll?...` line is a one-time secret: paste it into
the Desktop Hub and do not log or store it. External account mode starts no
admin listener and registers no `/v1/standalone/*` route, so the public port
answers `404` for every admin path. See
[docs/deploy.md](../docs/deploy.md#standalone-host-enrollment-and-admin-plane)
for the contract and the recommended HTTPS ingress templates.

## Smoke tests

```bash
curl --fail --silent --show-error http://127.0.0.1:8080/healthz
curl --fail --silent --show-error http://127.0.0.1:8080/readyz
```

`/healthz` reports process liveness. `/readyz` additionally requires the SQLite
(including a write probe), a listening WebSocket transport, and — in
`access-http` mode when `storage.enabled` is true — a writable payload directory
with at least `storage.free_space_reserve_bytes` free. The `s3` backend has no
payload-directory check. `/readyz` does not prove the relay epoch of a
connected Host or client, provider credentials or reachability, ingress TLS, or
channel authorization correctness; those need the epoch and policy checks in
[the cutover procedure](#coordinated-relay-cutover-epoch-6) and the provider
gate below.

## Transport operations

`proto/v1/transport_profiles.json` is the single packaged profile vocabulary
shared by Access, the Host runtime and clients. The standalone Compose stack
selects a profile in [`compose/access.yaml`](compose/access.yaml) through
`WHALEREIN_TRANSPORT_PROFILE` and may override individual values. Access, the
Host and every client must select the same profile; a mismatch is a coordinated
hard-cut failure, not a silent downgrade.

| Limit | Default profile | Owner and behavior |
|---|---|---|
| Complete encoded frame | 512 KiB | Access, Host and Core. The whole frame counts, not only ciphertext. |
| Logical envelope | 16 MiB | Access, Host, Core and clients. Independent of packet size. |
| Bulk HTTPS transfers / reserved ciphertext | 4 / 32 MiB | Access admission and HTTP. |
| Upload or fetch timeout | 120 s | Access transport and relay directory. |
| Reliable in-flight / send queue | 1024 / 256 frames | Access per-connection ordered delivery. Live channels are best-effort and are not queued. |
| Per-connection pending / queue bytes | 8 MiB / 8 MiB | Access ordered delivery. Exhaustion is a typed error or a slow-consumer close, never a blocked sibling flow. |
| Retained encrypted result | 16 MiB | Access HTTP/storage; derived from the profile envelope. |
| HTTP result body | 24 MiB | Access HTTP and ingress; base64 expansion plus JSON framing. |

Both delivery classes use the same authenticated WebSocket connection and carry
exactly one complete message per frame. Reliable channels are ordered and
acknowledged at most once: Access retains no payload copy for retransmission and
a lost frame is recovered through the durable application identity, with the
inline-or-HTTPS-reference representation. Live channels are fire-and-forget,
lossy and coalescible, never a reference, never durable, and superseded by the
final committed message.

```text
host/{host_id}/request                         control
host/{host_id}/result                          control
host/{host_id}/event                           control
host/{host_id}/device/{device_id}/query        control
host/{host_id}/device/{device_id}/reply        control
host/{host_id}/device/{device_id}/event        control
host/{host_id}/device/{device_id}/notice       control
host/{host_id}/device/{device_id}/command      control
host/{host_id}/device/{device_id}/read         control
host/{host_id}/device/{device_id}/heartbeat    control
host/{host_id}/device/{device_id}/receipt      control
host/{host_id}/device/{device_id}/state        control
host/{host_id}/device/{device_id}/heartbeat-ack control
host/{host_id}/device/{device_id}/live         live
```

Access publishes `request` and the Device control channels (`event`, `notice`,
`reply`, `receipt`, `state`, `heartbeat-ack`); a Host publishes its own `result`,
`event`, and direct best-effort previews to `.../device/{device_id}/live` (the
retired `h/{host_id}/live` relay channel is not used); a Device publishes
`query` and the durable `command`, `read` and `heartbeat` submissions. Only the
Host learns the Device receiver budget, through the SIGMA-I channel; there is
no Device receive-advertisement channel. There is no separate application
acknowledgement channel; a `WsFrame` ACK acknowledges one transport frame.
Live previews are best-effort, non-durable, and superseded by the final
committed control message.

Run `whalerein-access --check-config --config <file>` to print the resolved
`transport:` and `storage:` lines. It fails before any listener opens for an
unknown profile, a non-positive or overflowing value, a packet budget above
`ws.max_frame`, an envelope below the packet budget, reserved bytes
below one envelope, invalid queue bounds, invalid storage limits, a
`storage.upload_timeout` above `storage.retention`, or an unwritable payload
directory. Configuration changes take effect on process restart only; reconnect
clients after a change so both directions renegotiate.

The limits are independent and must stay aligned:

1. **Transport frame ceiling.** The packaged frame limit is 1 MiB
   (`ws.max_frame` defaults to it). Every profile packet budget must not exceed
   it; a lower `ws.max_frame` lowers the effective hop.
2. **Packet and envelope budgets.** Access `transport:` and the matching Host
   and client profiles. An inline body that does not fit the complete encoded
   packet is stored and sent as a reference, provided the reference itself fits.
3. **HTTP result body.** `http.max_body_bytes`, derived when omitted. A reverse
   proxy in front of Access must allow at least this body size and the relay
   upload bound below.
4. **Retained result bounds.** `requests.max_result_bytes` must not exceed the
   logical envelope, and `http.max_body_bytes` must fit its encoded form.
   Access refuses a stored result that cannot be returned without changing its
   durable outcome.

### Object transport backends

One deployment uses exactly one object backend for every relayed payload and
attachment part: `access-http` or `s3`. `storage.backend` is required, is
recorded in SQLite at startup, and is not a per-request selector. There is no
runtime fallback, mixed-mode object, or automatic retry through the other
backend. SQLite remains authoritative for authorization, reservation, quota,
publication, completion, abort and cleanup in both modes.

The persisted object destination is part of that binding. For `access-http`,
`storage.root_dir` is compared after `filepath.Clean` (the payload service's
path canonicalization): equivalent spellings such as a trailing slash,
duplicate separators, or `.`/`..` segments that clean to the same absolute
directory are accepted while reserved, ready or pending-cleanup objects exist,
and the persisted binding is rewritten to the canonical cleaned path. A
different directory, a backend switch, or an S3 destination change (S3
destinations remain byte-exact) fails startup with
`object transport binding: ... retained access-http destination` (or retained
`s3` destination); draining or deleting the retained objects (or a planned
migration) is required before the new destination is accepted. The binding is
not rewritten on refusal. Symlink aliases are not resolved by `filepath.Clean`
and are treated as a different destination.

| Mode | Transfer | Local payload volume |
|---|---|---|
| `access-http` | Access accepts one authorized `PUT`, streams ciphertext in one authorized `GET`, and owns `POST .../finish` and `DELETE`. | Required when `storage.enabled` is true. |
| `s3` | Access returns signed per-part upload URLs, validates the ordered part manifest, owns Complete/Abort, and returns a short-lived `RelayObjectDownloadPlan` JSON from the same object `GET`; the caller then reads the signed URL directly. | Not used and not required. |

In `access-http` mode the Compose config enables the payload directory with
development values that match the packaged default profile:

| Key | Compose development value | Meaning |
|---|---|---|
| `storage.backend` | `access-http` | One fixed transport for the deployment. |
| `storage.enabled` | `true` | Admission is refused when the directory is unavailable. Ignored for `s3`. |
| `storage.root_dir` | `/var/lib/whalerein/payloads` | Dedicated quota directory; Access creates `objects/` and `tmp/`. Not required for `s3`. |
| `storage.node_id` / `owner_id` | `access-1` / `access-1` | Stable node identity and opaque reference owner. Keep `node_id` unique per node. |
| `storage.max_object_bytes` | 16777216 (16 MiB) | One ciphertext object; keep it at or below the profile envelope (16 MiB). |
| `storage.max_host_bytes` | 268435456 (256 MiB) | Charged bytes for one Host. |
| `storage.max_node_bytes` | 1073741824 (1 GiB) | Charged bytes for the node. |
| `storage.max_objects` | 1024 | Reserved, ready and expired objects combined. |
| `storage.max_active_uploads` | 16 | Concurrent upload bodies; keep the profile `bulk_concurrency` within it. |
| `storage.free_space_reserve_bytes` | 1073741824 (1 GiB) | No admission below this free-space headroom. |
| `storage.retention` | 24h | Hard lifetime cap; a parent deadline can only shorten it. |
| `storage.cleanup_interval` / `batch` | 30s / 100 | Bounded expiry cleanup. |
| `storage.upload_timeout` / `read_timeout` | 2m / 60s | One upload or fetch; upload timeout must not exceed retention. |

The profile envelope remains the upload bound; keep `max_object_bytes` at or
below it. Access does not currently cross-check that relation at startup. If
storage is disabled in `access-http` mode, `/readyz` has no storage check and
any message that needs a reference fails at admission; keep it enabled whenever
the profile envelope can exceed the packet budget. These are development values,
not a capacity plan. Size `max_node_bytes` plus `free_space_reserve_bytes`
inside the provisioned volume, and keep the directory on one dedicated
filesystem. Do not place the payload directory on a bind mount that the
unprivileged Access user cannot write; the Compose image creates the path with
matching ownership for a new named volume. A pre-existing volume or bind mount
must be chowned to the Access container user before startup.

In `s3` mode the provider settings replace the payload directory:

| Key | Compose development value | Meaning |
|---|---|---|
| `storage.s3.bucket` / `region` | env placeholders | Required bucket and region. |
| `storage.s3.endpoint` | empty | Provider default; set an absolute URL for an S3-compatible provider. |
| `storage.s3.force_path_style` | `false` | Enable only for an S3-compatible provider that requires path style. Tencent COS rejects it (`PathStyleDomainForbidden`). |
| `storage.s3.prefix` | `whalerein-relay` | Printable object-key prefix; no leading `/` and no `..`. |
| `storage.s3.presign_ttl` | `10m` | Signed part/read URL lifetime; positive and at most 7 days. |
| `storage.s3.access_key_id` / `secret_access_key` | env placeholders | Required provider credentials; never logged. |
| `storage.s3.session_token` | env placeholder | Optional temporary-credential token. |

Access validates the bucket, region, credentials and prefix before any listener
opens and never touches `storage.root_dir` in `s3` mode. An `s3` deployment
does not need the Compose `access-payloads` volume; remove that mount and the
named-volume declaration, and leave `storage.enabled` alone because it is
ignored. Real COS/provider interoperability, bucket policy, CORS, credential
scope and clock skew are **operator gates**: local fake-provider tests do not
verify a real provider. Run the provider acceptance described by the change
before serving production traffic, and keep the provider credentials out of
tracked files and logs.

For Tencent COS the endpoint must be the regional virtual-hosted endpoint, for
example `https://cos.ap-beijing.myqcloud.com`, with
`storage.s3.force_path_style: false`. Path-style URLs fail at the provider with
`PathStyleDomainForbidden`; `-check-config` cannot prove provider addressing, so
treat this as an operator gate and use the acceptance harness check.

The six routes are:

```text
POST   /v1/relay/objects
PUT    /v1/relay/objects/{object_id}
POST   /v1/relay/objects/{object_id}/finish
GET    /v1/relay/objects/{object_id}
POST   /v1/relay/objects/{object_id}/verify
DELETE /v1/relay/objects/{object_id}
```

Every request carries relay epoch 6; `PUT`, `GET` and `DELETE` use the
`WhaleRein-Relay-Epoch: 6` header. Epoch-5 requests are rejected before
dispatch. Host authority uses the existing Ed25519 Host key; a Device uses its
bearer token and bound grant/session/channel/purpose scope. On `access-http`,
`GET` streams `application/octet-stream` with `Content-Length` and `Digest` in
one authorized request. On `s3`, the same `GET` returns `application/json`
`RelayObjectDownloadPlan` (`url`, `headers`, `expires_at_unix_ms`,
`ciphertext_bytes`, `sha256`, `owner_node_id`); the caller reads the signed URL
directly. The wrong response shape for the deployment, an expired plan or a
part-manifest mismatch is a typed transport error with no cross-backend retry.
Access owns Complete/Abort against the provider. A reference or download plan is
published only after the exact ciphertext is readable. A wrong-node request
returns `409 conflict` with `reason=wrong_owner_path` and the authoritative
`WhaleRein-Owner-Node` header.

`POST .../verify` is the host-signed cache revalidation route. Access answers
`204` when the provider still serves the committed length/digest and `404` when
it is definitively gone; the Host then drops its cache row and re-materializes.
It never returns a plan, URL or body. Attachment-specific deployment steps (COS
permissions, all five storage actions plus `ListMultipartUploads`, Host metrics,
alerts and troubleshooting) are in
[attachment transport operations](../docs/operations/attachments.md); manual
fault drills are in
[attachment fault drills](../docs/operations/attachment-drills.md).

Revocation fences new authorization and future plan issuance, but an S3 URL
already issued before revocation can remain usable until its `presign_ttl`
expires. It can read ciphertext only; it grants no plaintext, key, grant or
business result. Supported receivers discard a late result whose authorization
was revoked, and neither mode retries through the other backend.

### Public ingress requirements (operator inputs)

The repository contains no production ingress template. The operator must
provide and verify all of the following for the public Access origin:

1. **TLS termination** for `public_url`, with the certificate/trust chain used by
   Hosts and clients. The Compose loopback HTTP stack is development-only.
2. **Route exposure** for all five relay routes under the same origin (or their
   node-scoped owner base path), preserving method, body, headers and streaming
   responses.
3. **Body-size limits** at least:
   - `max(http.max_body_bytes, storage.max_object_bytes)` for the origin, so
     `POST` reserve/finish JSON up to the envelope and `PUT` ciphertext up to
     one object are accepted;
   - the encoded HTTP result body bound for ordinary result reads.
   A proxy left at nginx's 1 MiB default rejects normal envelopes.
4. **Request/response timeouts** at least the configured
   `storage.upload_timeout` and `storage.read_timeout` (plus a small grace),
   and at least the profile `transfer_timeout`. Access raises its own HTTP
   read/write bounds for storage routes, but an edge that closes earlier still
   breaks an upload or fetch.
5. **Node-scoped owner base paths** for a multi-node deployment. A reservation
   returns `owner_node_id` and `upload_path`; the caller resolves that owner to
   its configured base path (for example a per-node host or an ingress prefix).
   A single node can serve its own path directly. The repository has no
   multi-node ingress, DNS or certificate automation.

The same operator decision covers WebSocket TLS (`wss://`), certificates, DNS,
and credential distribution. Only the loopback plaintext HTTP/WebSocket ports
are defined in this repository.

### Flow control and observability

The control class is reliable (ACKed) with bounded per-connection flow control.
Each Access connection has one FIFO queue per control destination
channel, a bounded global in-flight semaphore and bounded waiting bytes, so a
blocked bulk flow cannot stall an unrelated small message. A failed control
publication is retried only at the same complete-message identity; duplicates
are handled by the existing `request_id`, `command_id`/digest and typed
event-sequence rules.

The live class is best-effort on the live channel and bypasses the control queue.
The Host keeps a bounded per-connection live queue (64 packets / 256 KiB) and
coalesces text on a 20 ms window; when the queue bound is reached it drops the
preview instead of blocking control. Access bounds concurrent live handoffs and
drops on local backpressure. No live preview is written to a durable row,
outbox, receipt or notice, and none waits for an acknowledgement.

Operational signals: `transport_rejections_total{code}`,
`transport_rejected_bytes_total{code}`, the relay queue/staging counters,
`live_preview_dropped_total{reason}` (Access side; bounded reasons
`disconnected`, `backpressure`, `publish`), and `payload_free_bytes`,
`payload_headroom_bytes`, `payload_ready_bytes`, `payload_reserved_bytes`,
`payload_expired_backlog_seconds`, `payload_admission_refusals_total`,
`payload_cleanup_*` and `payload_reconcile_actions_total`. Alert on sustained
live drops if preview latency matters; they never indicate control loss. No
metric label contains a host, device, request, topic, object path or content
identity.

Public control admission is bounded separately from transport flow control:
pairing, revocation, attachment fence, Standalone enrollment, session proof,
authority relay, enrollment/credential replacement and enrollment proof status
share one node-wide pool of 32 slots with at most 8 held by one resolved client
address. Exhaustion returns `429 rate_limited` with reason `admission_limit`
and `Retry-After: 1` (an HTTP/1.x rejection also closes the connection). The
resolved address is the TCP peer in a direct deployment, or the single-valued
`X-Whalerein-Client-IP` header only from peers listed in
`http.client_address.trusted_proxies`; the ingress must overwrite that header.
A wrong `trusted_proxies` list or a trusted peer that omits the header
collapses clients into one fail-closed 8-slot bucket, so clients behind shared
NAT or an ingress share that budget. See
[docs/deploy.md](../docs/deploy.md#public-control-admission).

Validate the static deployment inputs with `./repo check` and the affected
Access checks. The reviewed change is a fresh deployment: there is no
PostgreSQL data import, dual backend or adjacent-version schema migration. A
node always starts from its own empty SQLite file, or from a verified Standalone
backup as described above.

## Coordinated relay cutover (epoch 6)

This release replaces the message transport in one hard cut. Application
protocol stays v1, but `relay_version=6` is the only accepted relay epoch. Every
Access, Host, Core, CLI, mobile binding and client artifact
must come from the same release revision. An epoch-5 or earlier peer is rejected
with `protocol_version_incompatible`; there is no mixed rollout.

### Supported artifact set

Build every artifact below from one release revision:

- Access binary or `whalerein-access` image (`deploy/docker/access.Dockerfile`);
- shared Host runtime and DSH adapter (`host/hub`, `host/adapters/dsh`);
- Core library and CLI (`core`, `apps/cli`);
- mobile FFI bindings and any shipped iOS build (`crates/core`,
  `apps/ios`);
- `proto/v1/transport_profiles.json` and the generated Go/Rust/Node profile
  artifacts from the same revision.

These paths are the supported client/runtime set in this repository. Other
builds are not covered by this contract. Pairing credentials, Noise identities,
pins, grants and command-recovery identities survive the cut; relay epoch 6
changes the transport representation and adds the transient query lane and
direct previews, not those application identities.

### 1. Prepare inputs

1. Choose one object transport. For `access-http`, provision the payload
   volume/filesystem, permissions and capacity from the table above and confirm
   free space exceeds `max_node_bytes` plus the reserve. For `s3`, provision the
   bucket, region, credentials, prefix and provider policy instead; no local
   payload volume is needed. The query and preview classes add no volume,
   filesystem or capacity requirement.
2. Configure production TLS, the public HTTPS origin, the five relay routes,
   body limits and upload/read timeouts. For `s3`, the ingress does not proxy
   ciphertext bodies, but `POST` reserve/finish JSON still needs the JSON body
   bound. Configure WebSocket TLS (`wss://`) and hostnames. The query and preview classes add
   no TLS route, listener or service; they use the existing `/v1/ws` WebSocket connection.
3. Set the same transport profile (or the same explicit overrides) on Access,
   Host and clients. Keep every packet budget at or below `ws.max_frame`.
4. Confirm the in-process WebSocket channel matrix: `request`, `result`, `event`,
   device `event`, `notice`, `query`, `reply` and `live`, with no Host
   `live` channel and no acknowledgement channel. Clients use reliable control/query
   and direct best-effort previews; channel authorization is enforced in-process
   by the WebSocket registry from the verified principal and live grants.
5. Record the release artifact digests and take a coordinated SQLite backup
   using [Backup and restore](#backup-and-restore).
6. Record unresolved operations: `request_id`, `command_id`, `payload_digest`,
   status and whether native execution is possible. Do not resend them with new
   identities.

### 2. Quiesce old admissions and drain transient state

Stop accepting new client submissions (at the ingress or by stopping clients)
and keep the old Access and Host running long enough for in-flight requests to
reach a terminal state or expire to `unknown`. The relay keeps no durable
fragment directory to migrate. Record unresolved operations before forcing them
terminal, then stop the old Host and Access and keep the SQLite data volume. Do not delete or
rewrite grants, keys, pins, pairing records, command identities or
proved/unknown outcomes. The new Access never replays an acknowledgement or a
delivery admitted under another epoch.

### Switching object transport

`storage.backend` is deployment-fixed. Switching between `access-http` and `s3`
is a drain operation, not a live toggle:

1. Stop new relay admissions at the ingress or by stopping clients. Keep Access
   and the Host running until in-flight reservations, uploads, reads and
   cleanup retries reach a terminal state.
2. Confirm no object row is live or pending cleanup. A configured backend that
   differs from the persisted binding is rejected while any such row exists;
   the destination is part of that binding, so for `access-http` a genuinely
   different `storage.root_dir` is rejected too. Equivalent spelling changes
   (for example a trailing slash) are accepted after `filepath.Clean` and
   persist the canonical path; symlink aliases remain treated as different.
3. Take a coordinated SQLite backup and record any unresolved operation
   identities.
4. Stop Access, change `storage.backend` and its backend-specific settings, and
   restart. For `s3`, add the provider inputs and remove the payload volume for
   the next run; for `access-http`, provision and mount the payload volume before
   startup. Do not run both modes against one deployment and do not expect an
   automatic fallback.
5. Reopen traffic only after `/readyz` is green and, for `s3`, the provider
   credential/reachability gate below has passed.

Existing SQLite object rows retain their backend identity. An object reserved
under the previous mode is not silently re-read through the new backend; a
mismatched operation returns `409 conflict` with `reason=backend_mismatch`.

### 3. Deploy the epoch-6 set

Start Access with the prepared config. Wait for `/readyz` to report SQLite,
WebSocket transport and storage readiness. Start the Host runtime/DSH plugin,
then the supported clients.

### 4. Gate readiness on the matching epoch

All of these must hold before reopening traffic:

- `/readyz` is green (database write probe, WebSocket transport and storage
  headroom);
- Access accepted the Host's `HostReady` with `relay_version=6` and a valid
  `ReceiveAdvertisement`;
- each client connected with epoch 6, subscribed its own `event`, `notice`,
  `reply` and `live` channels (or used 0-RTT auto-subscribe via
  `/v1/ws?host_id=<id>`); Access registered the new connection generation and
  registry connection reference;
- an epoch-5 or earlier client or other old artifact is rejected at admission with
  `protocol_version_incompatible` and no business delivery;
- the in-process channel authorization enforces the documented channels,
  deployed peers use reliable control/query and direct best-effort previews,
  and no acknowledgement or Host live channel is accepted;
- a session query reaches Host over the query lane and its reply only reaches the
  admitted device connection; the retired post-pairing HTTPS handshake and query
  polling routes fail before dispatch;
- payload free space remains above the reserve.

`/readyz` alone does not prove the Host or client epoch, ingress TLS, body limits
or channel authorization. This repository has no standalone epoch-readiness endpoint, so
record the Host/client epoch evidence from their diagnostics and the WebSocket
transport tests instead of inferring it from `/readyz`. Observe
`live_preview_dropped_total{reason}` for direct previews: drops show preview
loss only and never indicate control loss.

### 5. Reattach notifications and recover

Reconnect Host and clients and rerun the original watch/history reads. A
foreground command that was interrupted is recovered by its original identity
with `whalerein operation recover <request-id>` (or the equivalent Core
`GetCommandResult` path); do not resend it with a new ID. Reconcile notifications
from authoritative state and treat missing bodies as `unknown`/`payload_too_large`
according to the terminal status, not as success.

### Rollback

A rollback that runs both contracts is unsupported. A rollback requires all of the
following, in order:

1. Fenced admission: stop new submissions and keep the old/new boundary closed.
2. Quiesced receivers: stop Host and clients so no receiver observes both
   contracts.
3. Matching old artifacts for the entire set.
4. A verified recovery path for commands admitted under the new release.

Because epoch 6 applies the new migrations, an old binary refuses the newer
migration ledger. Rollback therefore means restoring the coordinated pre-cut
backup with the matching older artifacts and running the documented restore
invalidation/re-enrollment, or deploying an operator-built binary that supports
the new schema. It is not an in-place binary swap.
Any command executed after that backup cannot be proved by the restored
database: preserve its original identity and report `unknown` rather than
claiming it did not run.

### Verified versus operator procedure

Verified in this repository: configuration parsing and validation for both
object-transport backends, storage readiness/headroom behavior for `access-http`,
signed-part and download-plan behavior against an in-process S3-compatible fake,
WebSocket channel and authorization tests, relay epoch rejection, the static deployment
preflight, and the migration-adjacency gate. The Docker matrix additionally
proves an old binary rejects a newer ledger.

Operator procedure, not proven here: real COS/S3 provider verification (bucket
policy, CORS, credential scope, clock skew, Complete/Abort and presign expiry),
production TLS termination, DNS and multi-node owner paths, ingress
body/timeout configuration, volume provisioning and real disk-pressure drills,
coordinated backup/restore of a live installation, multi-node HA, Cloud adoption
inputs, and the AC-19 netem measurement. Real-COS verification is an operator
gate, not a claimed local result. Treat the procedure as a rehearsal checklist
until it has been executed on the target environment.

### Dependent Cloud adoption inputs

Cloud adoption is a separate deployment change. It depends on these inputs,
which are not defined in this repository:

- public HTTPS and WebSocket (WSS) endpoints, certificates and DNS for each Access node;
- a node storage contract (an `access-http` payload volume class/size or an
  `s3` bucket/provider contract, node identity, free-space or provider quota,
  snapshot/backup and disposal policy);
- per-node owner base paths and routing for the five relay routes;
- quota, TLS and body/timeout ingress policy mapped to the settings above;
- the artifact registry/release digests and supported client distribution set;
- external account service trust and regional identity configuration.

Do not infer Cloud endpoints, storage classes or paths from the standalone
Compose values.

## Standalone setup and credential loss

Set `mode: standalone` in the Access YAML. No account registration, official
service, login key or license server is required. Keep one Access process per
installation. Official Cloud regions use explicit external account mode with
the configured account service trust and regional identity.

For a deployment beyond the loopback development stack, create an independent
random administrator token using a secret manager or `openssl rand -hex 32`.
Store it outside Git, protect the configuration files, and configure TLS. The
Host provisioning token remains a required configuration key for compatibility
but is no longer a Standalone Host credential.

A Desktop Hub joins the installation by redeeming a one-time
`whalerein://enroll?...` URI minted with `whalerein-access enroll-host` (run
inside the container with Compose). The URI expires, is single-use or
bounded-use, and is stored on the node only as a SHA-256 hash. Enrollment
returns a one-time per-Host WebSocket credential that the Hub keeps in its
owner-only service configuration; Access stores only its hash. Confirm the
Host's identity fingerprint when pairing each client.

If a FINISH response is lost, keep the same client data directory and SecretStore
and run `whalerein operation recover <id>` before `pairing.claim_ttl` expires. This never needs
the invitation URI on the command line again. If the pending operation expired or
SecretStore was lost, revoke the old device through Host/admin access, then
explicitly forget the local identity and use a fresh invitation. Deleting local
files is not remote revocation. Lost administrator/provisioning secrets are
replaced by the deployment operator through configuration; Access has no account
password-reset endpoint.

## Backup and restore

Protect and back up all of these independently:

- The local SQLite database, including the migration ledger, grants,
  revocations, pairing operations and request/outcome records. Stop Access and
  take a consistent copy; `internal/standalone` verifies the manifest, freshness
  floor and exact digest before a restored installation may reuse pairings.
- Host state, including peer keys, revocation generations and command deduplication
  records, plus the Host's private identity in its configured credential store.
- Client SecretStore and configuration if local identity recovery is required.
  Access backups cannot reconstruct device private keys or plaintext credentials.
- Deployment secrets and TLS trust material, outside the application database.

For a coordinated backup, stop Access and the Host plugin before taking endpoint
state snapshots, and preserve their provenance together. Restart recovery with
retained state is distinct from restoring an older backup: an old database may
predate a security revocation or a completed command. Never expose such a restore
to clients immediately or blindly resume its queued requests.

The conservative historical-restore procedure is:

1. Stop Access and the Host plugin; restore SQLite into an isolated target.
   Restore/preserve Host command deduplication records and identity. Do not use a
   command journal older than the executions whose outcomes must be recovered.
2. Before starting Access, invalidate restored credentials and invitations and
   stop pending forwarding in one transaction, using the SQL below.
3. Verify configured trust/endpoints and migration history, then start Access and
   the Host plugin. Revocation replay must complete before new Host channels.
4. Re-enroll clients using fresh device identities and new invitations. Do not
   silently lower a Host's stored revocation generation to make an old identity
   work. Preserve uncertain command records for explicit source-side review;
   restoring state is not proof that a control never executed.

Run only against the restored Access database/schema, never an active installation:

```sql
BEGIN;
UPDATE grants SET revoked_at = COALESCE(revoked_at, (unixepoch() * 1000)),
                  replayed_at = NULL, updated_at = (unixepoch() * 1000);
DELETE FROM device_credentials;
DELETE FROM pairing_operations;
UPDATE pairing_tokens SET used_at = COALESCE(used_at, (unixepoch() * 1000)), updated_at = (unixepoch() * 1000);
UPDATE requests SET forward_state = 'none',
    status = CASE WHEN status IN ('received', 'host_accepted') THEN 'unknown' ELSE status END,
    updated_at = (unixepoch() * 1000);
COMMIT;
```

Do not edit applied migrations or remove ledger entries to force a binary rollback.
Use an operator-built binary that supports the new schema, or restore a
coordinated backup with the explicit
re-enrollment procedure. Production TLS, historical backup recovery and platform
credential-store behavior require their own environment-specific acceptance.
