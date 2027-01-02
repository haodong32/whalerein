# Deployment operations and capacity

This guide covers the operational behavior of the Compose stack in
[deploy/README.md](../deploy/README.md): shutdown, log growth, retention,
SQLite failure modes, backup/restore validation, and the upgrade window. It
does not replace environment-specific release validation for production TLS,
platform credential stores or a multi-instance deployment.

| To change or investigate | Read |
|---|---|
| Shutdown or restart behavior | [Graceful shutdown](#graceful-shutdown) |
| Log size, retention, client addresses | [Log growth](#log-growth-and-rotation), [Client address](#client-address-in-logs) |
| Request table growth, cleanup | [Request metadata](#request-metadata-retention-and-capacity) |
| Payload volume or S3 | [Object transport](#object-transport) |
| SQLite failures, readiness | [SQLite restart](#sqlite-restart-locked-storage-and-disk-full) |
| Backup, restore, upgrade | [Backup and restore](#backup-and-restore-validation), [Fresh deployment](#fresh-deployment-boundary) |

## Graceful shutdown

Access handles `SIGTERM` by stopping its public and internal HTTP servers, then
cancelling the WebSocket, forwarder, control and cleanup workers. `runServices` gives
those components a 10 s budget. A clean stop is an exit code of `0` and the
`access stopped` log record.

The 10 s budget starts when the stop signal is handled and is shared by the
one-second readiness-drain window, both HTTP server shutdowns and worker
cancellation. In-flight HTTP requests (including ciphertext uploads and
fetches) may finish while the budget remains. At budget expiry Access
force-closes the remaining HTTP connections to abort those requests, cancels
workers, and exits non-zero with `access stopped with error`; interrupted
transfers fail and the client retries them, while already-committed durable
state remains intact. A worker that ignores cancellation cannot extend the
process past the budget; the shutdown times out with an explicit
`workers did not stop within the shutdown budget` error instead of hanging.

Docker's default stop timeout is 10 s, which would race the application budget
and can end in `SIGKILL` (exit code `137`). The Compose service therefore sets:

```yaml
stop_grace_period: 20s
```

Use the container stop path, not a bare `docker kill`:

```bash
docker stop --time 20 whalerein-access
docker start whalerein-access
```

## Log growth and rotation

Every Compose service uses the Docker `json-file` driver with a bounded
configuration:

| Service | `max-size` | `max-file` | Upper bound per container |
|---|---|---|---|
| `access` | 10 MiB | 3 | 30 MiB |

Verify the effective configuration after `up`:

```bash
docker inspect --format '{{json .HostConfig.LogConfig}}' whalerein-access
```

The configuration is part of `deploy/compose/stack.yaml`; changing it is a
deployment change and should be recorded with the size rationale. The Access
Compose profile logs at `debug` for local diagnosis. A production deployment
should lower `log.level` and ship logs to an operator-owned collector that has
its own retention; the container bound prevents disk exhaustion but does not
preserve a long audit history.

Logs must never carry message contents, tool parameters, private keys, pairing
or device tokens. Acceptance checks the common credential values and export
redaction; that is a guard, not permission to log payloads.

## Client address in logs

Access never records a plaintext client address. The public ingress writes
`X-Whalerein-Client-IP` (overwriting any inbound value), and Access reads it only
from the CIDRs in `http.client_address.trusted_proxies`. The access record then
carries:

| Field | Meaning |
|---|---|
| `client_ref` | `c1_` + a 128-bit windowed HMAC of the address |
| `client_ref_window` | UTC window, `2026-11` (monthly) or `2026-11-20` (daily) |
| `client_addr_status` | `forwarded`, `direct`, or `unavailable` |

Generate the 256-bit master key once per environment with
`openssl rand -base64 32`, put it in the deployment secret store (for the
Compose stack, the untracked `deploy/.env`), and set
`http.client_reference.key` from `${WHALEREIN_CLIENT_REF_KEY}`. The Compose
stack forwards `WHALEREIN_CLIENT_REF_KEY` and configures the window in
`deploy/compose/access.yaml` (`monthly`; change it to `daily` there). Without a
key, access records carry only `client_addr_status` and no reference. The
window changes automatically; the master key changes only on compromise or an
explicit annual rotation. Never reuse a key across environments.

The reference computation is in the
[operations runbook](operations/access-runbook.md#correlate-an-operator-held-ip-with-a-record).

## Public control admission

Public control routes — pairing invitations and claims, Host revocation, relay
attachment fence, Standalone enrollment, session proof, authority relay,
enrollment and credential replacement, and enrollment proof status — share one
node-wide pool of 32 concurrent slots, acquired before the request body,
signature or portable authorization is checked. Each resolved client address
may hold at most 8 of those slots at once. A request beyond either limit is
refused with HTTP `429 rate_limited`, reason `admission_limit`, and
`Retry-After: 1`; an HTTP/1.x rejection also carries `Connection: close`.
Slots release on handler return, body error, cancellation or panic, and the
existing per-route and Standalone per-client limits still apply. Core maps the
429 to retryable `rate_limited` and does not consume `Retry-After` at the
Access HTTP layer.

The per-source key is the same resolved identity used for client-address logs
and Standalone enrollment: a direct deployment uses the TCP peer and ignores
`X-Whalerein-Client-IP`, while a trusted proxy must both be listed in
`http.client_address.trusted_proxies` and overwrite the single-valued
`X-Whalerein-Client-IP` header with the client address it observed. A trusted
peer that omits a usable header shares one fail-closed bucket with the same
8-slot share. Clients behind a shared NAT or an ingress therefore share the
8-slot budget of their resolved address, and a missing, broad or wrong
`trusted_proxies`/header setup collapses a larger population into one bucket.
Verify the proxy list and the header (for the Compose stack, the
`access-config` service trusts `access_ingress_subnet` and `access-ingress`
writes the header) before placing another proxy in front of Access, and watch
`429`/`admission_limit` if legitimate bursts are refused.

## Request metadata retention and capacity

Access runs cleanup every `cleanup.interval` (Compose: one minute) and once at
startup. The policy is intentionally asymmetric:

| Record | Policy | Rationale |
|---|---|---|
| Expired request bodies | Cleared on the first cleanup pass after `expires_at`. | Large `bytea` payloads must not stay resident. |
| Query/handshake metadata (`command_id = ''`, kind 1/2) | Deleted after the 24 h window, in batches of at most 2000 rows per pass. | Bounded disposable history. |
| Command deduplication rows (`command_id <> ''`) | Retained after expiry; only their bodies are cleared. | Deleting them could let a retried or restored command execute twice. |
| Exact client-lease and cancellation metadata | Rides the request identity; pending cancellation rows are excluded from cleanup until published (bounded retries). | Lease expiry and cancellation replay must survive an Access restart. |

Capacity consequence: the `requests` table grows with the number of unique
control commands, not with message payloads. Each retained row is small
(identifiers, digest, status and timestamps). Run the table-growth query from the
[operations runbook](operations/access-runbook.md#monitor-the-requests-table).

A pending cancellation means Access has closed its forwarding/renewal authority
but has not yet confirmed publication to the owning Host. It must not be reported
as native claim release; it replays after transport or service recovery until
published or until the bounded retention rule removes it.

Choose an installation-specific retention/re-architecture decision before the
command table becomes a meaningful share of the database. Do not delete command
deduplication rows on a live installation without an explicit provenance
review: a restore or client retry can otherwise repeat an execution. Run normal
SQLite WAL checkpoints; clearing bodies creates free pages that must be
reclaimed.

## Object transport

Relay epoch 6 uses exactly one deployment-fixed object transport for every
relayed payload and attachment object: `storage.backend` is `access-http` or
`s3`. It is not a per-request selector and there is no runtime fallback or mixed
mode. SQLite records every reservation and remains authoritative for
authorization, quota, completion, abort and cleanup in both modes. A configured
backend that differs from the startup-persisted binding is rejected while any
object row is live or pending cleanup; switch only after a full drain and
verified cleanup, as described in
[the deployment assets](../deploy/README.md#switching-object-transport).
The destination is part of that binding for every backend. In `access-http`
mode the destination is `storage.root_dir`, compared after `filepath.Clean`
(the same canonicalization the payload service uses for file paths): equivalent
spellings such as a trailing slash, duplicate separators, or `.`/`..` segments
that clean to the same absolute directory are accepted while reserved, ready or
pending-cleanup objects exist, and the persisted binding is rewritten to the
canonical cleaned path. A genuinely different directory, a backend switch, or
an S3 destination change (S3 destinations remain byte-exact) fails startup with
`object transport binding: ... retained access-http destination` (or retained
`s3` destination) and leaves the stored binding unchanged. Symlink aliases are
not resolved by `filepath.Clean` and still fail closed as a different
destination. Restore the prior directory spelling or canonical path, or
drain/delete the retained objects or plan a migration before changing it.

### access-http payload capacity

In `access-http` mode oversized relay payloads and attachment objects use one
quota directory per Access node (`storage.root_dir`), backed in Compose by the
named `whalerein-access-payloads` volume. The files are disposable and capacity
is charged from reservation until file deletion, so partial, ready and expired
ciphertext all count against the configured object/host/node limits plus the
object and active-upload counts.

The Compose values are development defaults, not a sizing plan:

| Key | Value | Operational consequence |
|---|---|---|
| `max_object_bytes` | 16 MiB | One object; keep it at or below the profile envelope (16 MiB). |
| `max_host_bytes` / `max_node_bytes` | 256 MiB / 1 GiB | Charged ciphertext bytes per Host and node. |
| `max_objects` | 1024 | Reserved, ready and expired metadata objects. |
| `max_active_uploads` | 16 | Concurrent upload bodies for the node. |
| `free_space_reserve_bytes` | 1 GiB | Admission is refused below this free-space headroom. |
| `retention` | 24 h | Hard lifetime cap; parent deadlines can only shorten it. |
| `upload_timeout` / `read_timeout` | 2 min / 60 s | One complete upload or fetch. |

Size the volume for `max_node_bytes` plus `free_space_reserve_bytes` plus
filesystem overhead, and keep it on one dedicated filesystem. Do not share the
directory with SQLite or Host state. A new Compose named volume inherits the
image directory ownership; a pre-existing volume or bind mount must be chowned
to the unprivileged Access user before startup or `/readyz` fails the storage
check. Startup reconciliation repairs stale
reservations, orphan files and missing ready files in bounded batches; cleanup
failures stay charged and retry with bounded backoff. A reader lease left by a
crashed process older than six hours is pruned and the derived reader count is
repaired in the same transaction, so it cannot pin an expired object forever.
Cleanup is bound to the destination the rows were written for: for
`access-http` the `filepath.Clean`-canonicalized `storage.root_dir` directory,
and for `s3` the exact bucket/endpoint/prefix destination. Startup refuses a
destination change while any reserved, ready or pending-cleanup row exists, so
rows from a previous destination are never expired or settled through a new
configuration; the new destination is accepted only after the retained rows
are drained or deleted (or through a planned migration). Equivalent HTTP
spelling of the same directory (for example a trailing slash) is not a
destination change. The claim lease carries no worker token, so exactly one cleanup
worker per node is assumed; for `s3`, configure a bucket lifecycle rule as the
backstop for objects orphaned by eventual-consistency failures.

`/readyz` adds a `storage` check in `access-http` mode when storage is enabled.
It proves the temp directory is writable and that free space is at least the
reserve. It does not prove that the volume is large enough for future growth,
that cleanup has reclaimed everything, or that no reserved writer is stalled. An
`s3` deployment has no payload-directory check, and neither mode proves provider
credentials or reachability from `/readyz`. Watch these bounded metrics:

```text
payload_free_bytes
payload_headroom_bytes
payload_ready_bytes
payload_reserved_bytes
payload_cleanup_reclaimed_bytes_total
payload_admission_refusals_total
payload_expired_backlog_seconds
```

When the reserve is reached in `access-http` mode, admission fails closed
(`429 quota_exceeded` or `503 storage_pressure`); WebSocket delivery is not paused by
a full payload volume. Disabling storage in `access-http` mode removes the
`/readyz` storage check but also disables reference resolution, so keep it
enabled whenever the envelope can exceed the packet budget. Access does not
currently validate `max_object_bytes <= envelope_bytes` at startup; treat that
relation as an operator invariant. Do not point the volume at a network
filesystem or delete files behind Access's back.

### s3 provider settings

In `s3` mode Access does not use a payload volume or `storage.root_dir`; it
issues signed per-part upload grants, validates the ordered part manifest and
owns Complete/Abort. An authorized object `GET` returns a short-lived
`RelayObjectDownloadPlan` JSON instead of a stream, and the caller reads the
signed URL directly. Required settings are `storage.s3.bucket`,
`storage.s3.region`, `storage.s3.access_key_id` and
`storage.s3.secret_access_key`; `endpoint` is empty for the provider default or
an absolute URL for an S3-compatible service. `prefix` must be printable, must
not start with `/` and must not contain `..`. `presign_ttl` must be positive and
at most 7 days, and the upload/read timeouts must be positive. Credentials are never written to Compose
files, logged or included in the redacted configuration summary.

Real COS/provider interoperability, bucket policy, CORS, credential scope, clock
skew and presign expiry are an **operator gate**: the in-process
S3-compatible fake used by tests is not evidence for a real provider. Verify the
provider and run a drain before switching an existing deployment; an S3 URL
already issued before revocation can read ciphertext until it expires, and
supported receivers reject late revoked results. There is no automatic fallback
to `access-http`.

## SQLite restart, locked storage and disk-full

Access reopens its local SQLite file after a restart. A committed request keeps
its durable status and body; a request that failed to commit is retried or
reported as unavailable, never as accepted. A write failure (read-only file,
busy database, full disk or corruption) makes a revoke return an error instead
of reporting success. The revocation fence is committed before it is
acknowledged, survives an Access restart and blocks the old Device credential.

A real disk-full drill remains an environment-specific acceptance item: neither
SQLite nor a container has a portable per-test disk quota. The storage layer maps
`database or disk is full`, `database is locked` and `database disk image is
malformed` to explicit retryable errors so no caller can mistake them for a
durable receipt.

Operational checks:

```bash
curl --fail --silent --show-error http://127.0.0.1:8080/healthz
curl --fail --silent --show-error http://127.0.0.1:8080/readyz
```

`/readyz` requires the SQLite write probe and the subscribed WebSocket session;
when storage is enabled it also requires a writable payload directory with
headroom. It does not prove that a historical
restore or a matching Host/client relay epoch was handled; use the deployment
acceptance cases for those semantics. Read-only or full-disk write failures are
covered by the store fault-injection tests.

## Backup and restore validation

The conservative restore procedure and the Standalone manifest rules are in
[Backup and restore](../deploy/README.md#backup-and-restore) and
`services/access/internal/standalone`. A trusted backup must be quiesced, signed by the
original installation credential and cover the final committed authorization
revision. A stale, unprovable or missing backup must start a fresh authority and
require explicit pairing; Central is never consulted.

An old backup can contain an active grant or credential that a later revocation
removed. The restore gate therefore verifies:

1. the untouched restore still contains the old active grant and credential
   (the hazard is real, not hypothetical);
2. a stale or unsigned backup is refused before Access serves;
3. the completed command deduplication row survives and a duplicate
   `command_id` insert is still rejected, so a restore cannot re-execute a
   command.

A restore is not proof that a control never executed. Preserve uncertain command
records for explicit source-side review, re-enroll clients with fresh identities,
and never lower a Host revocation generation to make an old identity work.

## Fresh deployment boundary

The reviewed architecture is a fresh release: no PostgreSQL data import, dual
backend, mixed-version rollout or compatibility API. A managed node starts from
an empty local SQLite file and obtains policy from Central. A Standalone node
starts fresh or restores only a trusted, current backup as described above.
Validate static deployment inputs with `./repo check` and run the affected
Access unit and integration cases; an adjacent-version database matrix is not
part of this release.

## Node database rebuild for the WebSocket cutover

Access stores its state in one SQLite file built from the single squashed
migration `services/access/internal/store/migrations_sqlite/001_schema.sql`.
That migration was rewritten during the WebSocket cutover (WebSocket tables
removed, native SQLite types everywhere), so its checksum changed: an existing
node database fails `Migrate` with "migration checksum changed".

Operators must stop the node, rebuild the SQLite file (delete it and let Access
create the new schema), and let every paired Device re-authenticate. The
Postgres side follows the same policy: `backend/internal/migrations/001_init.sql`
is the only Cloud migration, and an existing Cloud database must be rebuilt
rather than migrated in place (see the Cloud release notes).

## Standalone Host enrollment and admin plane

Standalone Access has no Cloud account plane. An operator mints a one-time
enrollment URI on the node itself, and a Desktop Hub redeems it once to register
its Host identity. See [Access architecture](architecture/access.md#standalone-enrollment-and-host-whitelist)
for the wire contract.

Two listeners with different trust levels are involved:

| Listener | Config key | Routes | Trust |
|---|---|---|---|
| Public business port | `listen` (for example `:8080`) | `POST /v1/standalone/hosts/enroll` only | Unauthenticated by design: the enrollment token is the credential. Rate-limited per resolved client IP. |
| Loopback admin port | `admin_listen` (default `127.0.0.1:8081`) | `POST /v1/standalone/host-enrollment-tokens`, `GET /v1/standalone/hosts`, `POST /v1/standalone/hosts/{host_id}/revoke`, `GET /v1/standalone/devices`, `DELETE /v1/devices/{device_id}` | `Authorization: Bearer <admin_token>` on every route. Never published. |

`admin_listen` must be a loopback address and is validated at startup. It is
started only in Standalone mode: External account mode opens no admin listener
and registers no `/v1/standalone/*` route, so the public port answers `404` for
every admin path. The admin bearer must be kept in a secret store; it can mint
Host enrollments and revoke Hosts.

First start on an empty `hosts` table logs one line containing `enroll-host`.
Mint a registration URI on the node:

```bash
# Credential order: environment -> --env-file -> --admin-token-stdin.
# There is deliberately no plaintext --admin-token flag.
export WHALEREIN_ACCESS_ADMIN_URL='http://127.0.0.1:8081'
export WHALEREIN_ACCESS_ADMIN_TOKEN='<admin token from the secret store>'

whalerein-access enroll-host                  # prints exactly one whalerein://enroll URI line
whalerein-access enroll-host --uses 2 --ttl 10m
whalerein-access hosts list
whalerein-access hosts revoke <host-id>
whalerein-access devices list --host <host-id>
whalerein-access devices revoke <device-id>
```

In the Compose stack the admin listener is loopback inside the container and is
not published, so run the CLI inside it; the admin token is already in the
container environment:

```bash
docker exec whalerein-access whalerein-access enroll-host
```

Enrollment security properties:

- The URI carries `v=1`, the percent-encoded Access origin and a 256-bit
  `crypto/rand` token. Access stores only the token's SHA-256.
- Redemption commits the token use and the enrolled Host row in one
  transaction, so concurrent submissions of a `--uses 1` token yield exactly
  one success and a retryable Host-write failure leaves the code redeemable for
  the Hub's retry. A Hub must sign a documented
  transcript with its hybrid Host identity; Access verifies the signature, the
  1984-byte public key and its fingerprint before consuming the token.
- The success response returns a one-time `relayCredential` (32 random bytes).
  Access stores only its SHA-256 in `hosts.relay_credential_hash`; the value is
  never logged, never exported by readiness/metrics and never returned by the
  admin API. The Hub persists it in its `0600` `service.json`.
- A Standalone Host authenticates `/v1/ws` and every Host-signed request only
  while its `hosts` row exists, `disabled_at IS NULL`, and the presented
  credential hashes to the pinned `relay_credential_hash`. There is no
  auto-creation and no shared-provisioning-token fallback in Standalone mode.
  `host_provisioning_token` remains a required configuration key for schema
  compatibility but no longer authenticates a Standalone Host.
- `hosts revoke` writes `disabled_at`, closes the Host's live WebSocket
  connections and invalidates both its WS credential and its Host signature
  key (invitations, grant revocation and readiness proofs) on the next request.

The enrollment token table is additive migration
`services/access/internal/store/migrations_sqlite/007_standalone_host_enrollment.sql`.
Further additive migrations `008`-`010` add bounded `pairing_evidence` cleanup
and outcome-reconciliation indexes (`008_pairing_cleanup_indexes.sql`), the
durable `revocation_cursor.ever_synced` latch
(`009_revocation_sync_latch.sql`), and the disabled-Standalone-Host rule in
`grant_authority` (`010_standalone_grant_authority_disabled_host.sql`, so a
disabled Host's generation-0 device grants are inactive). Released migrations
keep their pinned checksums, so an existing node database upgrades in place by
applying the pending migrations once. The pre-cutover rebuild rule in
[Node database rebuild](#node-database-rebuild-for-the-websocket-cutover) still
applies to databases created before the WebSocket cutover.

## Standalone HTTPS templates

Cloud (external account mode) requires HTTPS. Standalone allows `http://` and
`ws://` for loopback and trusted-network deployments, but a public self-hosted
server should still terminate TLS. Put `public_url` and `ws.public_url` on the
public endpoint and keep the Access listeners on loopback where possible.

### Caddy (automatic certificates)

```caddyfile
access.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Caddy obtains and renews the certificate, upgrades `/v1/ws` and adds the
required `Upgrade`/`Connection` headers. Set:

```yaml
public_url: "https://access.example.com"
ws:
  public_url: "wss://access.example.com/v1/ws"
```

### Nginx

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name access.example.com;
    ssl_certificate     /etc/letsencrypt/live/access.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/access.example.com/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        # Access trusts this header only from http.client_address.trusted_proxies.
        proxy_set_header X-Whalerein-Client-IP $remote_addr;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

Add the proxy address or network to `http.client_address.trusted_proxies` so
Access can classify the client address. Do not add a broad CIDR.

### Cloudflare Tunnel

```bash
cloudflared tunnel --url http://127.0.0.1:8080
```

Map the tunnel to `https://access.example.com` and set that origin as
`public_url`. Access only reads the single-valued `X-Whalerein-Client-IP`
header from a trusted ingress; if client-address logging is required, add a
Cloudflare Transform Rule that sets `X-Whalerein-Client-IP` from
`cf-connecting-ip` and trust the tunnel's loopback peer address.

### Tailscale HTTPS

```bash
tailscale serve --bg https / http://127.0.0.1:8080
```

The advertised origin is `https://<machine>.<tailnet>.ts.net`; set
`public_url` (and optionally `ws.public_url`) to it. Clients outside the
tailnet cannot reach the node, and the certificate is trusted by tailnet
clients without a CA import.

### Self-signed CA

Terminate TLS at a reverse proxy with a certificate your clients trust, for
example a local CA created with `mkcert`:

```bash
mkcert -install
mkcert -cert-file tls.crt -key-file tls.key access.example.com 127.0.0.1 ::1
```

Configure the proxy as in the Nginx example to use `tls.crt`/`tls.key`. Import
the CA certificate (not the key) into the Desktop Hub and the iOS
self-signed-CA drawer; a certificate failure surfaces as `tls_untrusted`
instead of silently downgrading. Use the same trust for `ws.public_url`.

### Plaintext HTTP

`http://`/`ws://` is supported for Standalone only, for example a LAN deployment
or the loopback development stack:

```yaml
public_url: "http://192.168.1.20:8080"
ws:
  public_url: "ws://192.168.1.20:8080/v1/ws"
```

Clients show an explicit insecure-transport warning; WhaleRein never rewrites
`https` to `http` or the reverse. Never expose the admin listener over
plaintext HTTP: it must stay loopback.

## Standalone firewall and port checklist

| Port | Exposure | Purpose |
|---|---|---|
| `listen` (`:8080`) | Behind TLS ingress or loopback | Client HTTP and `/v1/ws` data plane plus the public enrollment route |
| `admin_listen` (`127.0.0.1:8081`) | Loopback only, never published | Enrollment token minting, Host/Device administration |
| `WHALEREIN_INTERNAL_ADDR` (optional) | Loopback only | Prometheus `/metrics` |

The one exception to the loopback rule is the exact value `0.0.0.0:9080`: the
container Compose templates derive it for the Access service and publish the
host side on a loopback port only (`127.0.0.1:9080`, or `127.0.0.1:9081` /
`127.0.0.1:9082` for the rollout slots), so `/metrics` is never exposed beyond
the host. Every other non-loopback address is refused before the listener opens.

## Remaining work after this cut

- The durable command lane is WebSocket-only: Core, the Go acceptance harness
  and the Python integration harness all drive `command`/`read`/`heartbeat`
  channels, and the HTTP submit/read/heartbeat routes are deleted. The
  `requests` table stays until the relay-staging rework, which the pairing and
  notice evidence also depend on.
- The `requests` table itself stays because durable command state and relay
  staging (`relay.Stager`, `relay.Reserve`) read it. Pairing commit evidence now
  lives in its own `pairing_evidence` table (written in the same transaction as
  the grant/outcome, with a dedicated outbox forwarder), so pairing no longer
  writes into `requests`; deleting `requests` entirely still depends on
  reworking the command-state/relay-staging durability (assessed NO-GO for now).
- `#14` attachment relay convergence is bounded-done: one shared
  `objectcleanup` lifecycle and one set of store methods with a backend/origin
  predicate serve both the local-disk and S3 backends. The recovery paths,
  finish/verify and stat/space checks remain backend-specific.
- `#20` metering slimming: the architectural cleanup is done (see
  `docs/architecture.md`, "Metering and enforcement boundary"). Access `meter`
  now counts only and keeps a durable outbox; `blocks` owns enforcement; NIC IO
  lives in `hostnic`. Cloud remains the single accounting authority for
  `usage_monthly`, `node_usage_daily`, `node_nic_daily`, `limits_audit` and
  `workspace_block`, so billing, audit and blocking are unchanged. Deleting
  those Cloud-side rollups would change billing and enforcement semantics, so
  that remainder stays a product decision, not dead-code removal.
- Wave 3 client work is done: `#25` revoked-command identities live in one
  anchored table with a one-time import; `#19` centralised the Cloud account
  surface in `crates/cloud-account` — environment catalogue, HTTP calls,
  `SecretStore` (memory/file/keyring including the Windows DPAPI branch) and the
  permit renewal policy (`renewal.rs`). Core re-exports the store and delegates
  renewal to the shared policy; the desktop persists its account through the same
  store with the unchanged keychain service/key, so no session migration is
  needed. Keychain integration tests (gated on `WHALEREIN_KEYCHAIN_TESTS=1`)
  pass on a real login keychain. `#15` split the oversized hub router modules
  without behaviour change.
- `#27` Codex adapter slimming: done. The approval/question lifecycle state
  machine now lives once in `host/hub/src/approval.rs` as a protocol-free
  generic `Registry<K, V>` (pending map plus settling/resolved/retired/uncertain
  terminals; atomic `settle`, `finish`, `retire`, `retire_all`, `snapshot`). The
  Codex adapter keeps only request types, guard derivation/validation, native
  JSON-RPC payloads and decision values, so `approval.rs` dropped to 857 lines.
  The registry is in-memory by design: a Hub restart drops pending entries, and
  a recycled native id stays a tombstone that can never settle its replacement.
  Covered by six Hub unit tests, the existing Codex suites and the approval
  chain cases.
- `#13` pairing state-machine merge: the client state machine was already
  unified; the bounded duplicate (FINISH validation + grant commit) now lives
  in one shared `validate_finish_reply` used by both modes. Fully merging the
  client machine with Access's server-side pairing, or the two persistence
  models, is rejected (different security/recovery semantics).
- Residual (accepted, low severity): a Host that is already subscribed to
  `presence/device/{id}` keeps receiving that Device's one-byte online/offline
  transitions if the grant is revoked mid-session; the subscription is
  re-authorized on every (re)connect and a revoked grant is refused there, and
  the data is only liveness, not content. Closing it needs an unsubscribe or a
  per-delivery grant check, which is a protocol addition rather than a bounded
  fix.
- `#17`/`#18` UniFFI/DTO reduction: the "16,759 lines" are generated bindings,
  not the 1,826-line hand-written FFI surface; the Swift bridge already holds
  snapshots and applies deltas, while `Presentation/` is view logic. The
  wholesale "delete Swift presentation models, consume snapshots directly"
  rewrite is rejected (high churn, low gain, generated layer stays). With Xcode
  27.2 available the full iOS simulator build succeeds and `ios-unit` passes
  its 529-case plan (523 passed, 6 gated StreamMarkdown benchmarks skipped); a
  symbol audit of every `#[uniffi::export]` function against the Swift
  app found no unused hand-written export (the apparent misses are Rust unit-test
  names and generated converter helpers). Android is explicitly out of scope for
  this pass, so no export used only by Android can be removed. Nothing further
  is actionable in `#17`/`#18`.
- `#22` app-config simplification was reviewed and is deliberately **not
  implemented**. The module is not a redundant three-file protocol: it keeps
  one authoritative app document plus derived per-instance TOML files whose
  paths are part of the FFI contract, and it materializes an instance before
  committing `active_instance`, stages a new CA before promotion and preserves
  `transport` and unknown keys verbatim through `toml_edit`. A single-file
  `serde` rewrite would drop unknown keys, CA staging and the rollback
  guarantees for a modest line saving. A future bounded cleanup could replace
  only the derived instance file's hand-written TOML with typed `serde`
  (roughly 10–20% of production lines) without touching the commit protocol;
  that cleanup is not queued.
- The retired request-cancel store surface (`cancel_pending`,
  `cancel_published_at`, `cancel_attempts` and their store methods) has been
  removed from the schema and store; lease expiry now only marks the local
  claim expired, and the Host request deadline is the single cancel path.

## WebSocket cutover delivery record

- Data plane: Access serves `/v1/ws` on the public listener (signed
  App-session permit in `Authorization`, `whalerein.v1` subprotocol); Core and
  Host use matching WebSocket clients directly against Access.
- Durable commands: the WS request lane (`command`/`read`/`heartbeat`, replies
  on `receipt`/`state`/`heartbeat-ack`) is the only command lane; the HTTP
  submit/read/heartbeat routes are deleted and production fails closed without
  a live lane.
- Authority: Cloud signs scope-only v2 authorities; Core relays them through
  Access; the Host verifies the canonical signature, scope, expiry and replay
  monotonicity before a session proof or command is accepted.
- Storage: Access runs on native SQLite with one checksummed `001_schema.sql`;
  pairing evidence lives in `pairing_evidence` (same-transaction commit plus a
  dedicated outbox), and the `requests` table is the durable command/relay
  record only.
- Verification: `./repo check` exit 0 and the full `./repo test` suite reports
  6976 passed / 0 failed / 11 skipped with no incomplete scope; the Cloud
  worktree passes `go vet ./...`, `go test -count=1 ./...`, `check:static`,
  `check:docs`, `check:compose` and the ops/repo unit suites at
  `upstream/pin`.
- Operators must rebuild both databases (squashed Cloud migration, squashed
  node schema/checksum change) and sign in again afterwards.
- Node usage reporting is scoped by a durable `incarnation` persisted beside the
  sequence (`usage-<incarnation>-<seq>`); a rebuilt node rotates the incarnation
  so Central never mistakes fresh reports for retained duplicates. Central
  rejects a sequence rollback with `usage_seq_rollback`, reports accepted and
  dropped sample counts, and surfaces an all-dropped batch instead of silently
  clearing the node windows.
- The WebSocket request lane answers `read`/`heartbeat` failures with frame
  error codes: 404 not-found, 403 forbidden, 409 conflict/expired, 503
  retryable; Core stops renewal only on terminal codes and retries 503.
- The development/acceptance stack serves `/v1/ws` on the public listener
  (`ws://127.0.0.1:8080/v1/ws`); there is no separate plaintext `ws.listen`.
  CI runs `-check-config` against `config.example.yaml` and the dev compose
  config so a schema drift fails before deployment.
