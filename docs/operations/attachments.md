# Attachment object transport: deployment and operations

This page covers the operator-facing contract for DSH attachment objects:
the verify route, Access storage settings, Tencent COS permissions and
addressing, Host/Access metrics, alert loading and troubleshooting. It is the
runbook referenced by `deploy/prometheus/attachment-alerts.yaml` and by the
end-to-end harness.

Background: [attachment object design](../architecture/hub.md) and
[deployment](../deploy.md). The executable evidence is
`tests/e2e/attachment-cos/run.sh`; its README lists what each scenario proves.

## Routes

Every relay request carries `WhaleRein-Relay-Epoch: 6`.

| Method | Route | Owner | Purpose |
| --- | --- | --- | --- |
| `POST` | `/v1/relay/objects` | Host (Ed25519-signed) | Reserve one ciphertext object and receive upload grants. |
| `PUT` | signed provider URL (s3) or `/v1/relay/objects/{id}` (access-http) | Host | Upload one part/body. |
| `POST` | `/v1/relay/objects/{id}/finish` | Host | Publish the exact ciphertext digest and length. |
| `GET` | `/v1/relay/objects/{id}` | Device bearer | Issue a download plan (`s3`) or stream ciphertext (`access-http`). |
| `POST` | `/v1/relay/objects/{id}/verify` | Host (Ed25519-signed) | Prove a cached object still exists at the provider. Returns `204` or `404`; never a plan, URL or body. |
| `DELETE` | `/v1/relay/objects/{id}` | Host or owning device | Cancel/delete one object; idempotent. |

An attachment object may also bind to a Host conversation scope. A Host scope
fence makes older objects unreadable (`GET` and verify answer `403`) and prevents
them from being uploaded or published (access-http upload preparation and finish
reject with `403`), while same-scope `DELETE` remains allowed so the owner can
release its reservation after a session is fenced; deletion returns no object
contents and still requires the same Host or owning-device authority.

The verify route is intentionally separate from `GET` so a Host cache hit does
not mint a download plan for an object that vanished. On `404` the Host drops
its durable cache row and re-materializes the attachment. On S3/COS the
provider check first uses `HeadObject` for existence, length and ETag. When a
prior `Finish`, `Recover` or `Stat` in the same Access process already
stream-hashed the exact `(key, ETag, length)` tuple, `Stat` returns that
verified SHA-256 without re-downloading the ciphertext; on a cold cache, ETag
change, length change or missing ETag it streams the actually stored bytes with
an authenticated `GetObject` to compute their SHA-256. `stat` hashes the local
file on the local payload backend. The
upload-time `x-amz-meta-whalerein-sha256` / `x-cos-meta-whalerein-sha256` value
is self-attested by Access and is informational only: it is never accepted as
content proof for publication, reconciliation or verify. S3 `Finish`/`Recover`
therefore reject a completed object whose actual bytes do not hash to the
reserved ciphertext, and `Stat` reports the actual stored digest. A transient
verify failure must not become a download outage; the intended policy (D6) is
fail-closed after bounded retries, but until that lands the Host keeps the
cached reference on a verify error and records the failure. Do not treat a
transient verify error as proof that the object exists.

## Access settings

The relevant `services/access/config.example.yaml` block:

```yaml
storage:
  backend: "s3"                  # or "access-http"; deployment-fixed
  retention: 24h                 # hard lifetime cap; a Host expiry beyond it is rejected
  cleanup_interval: 30s
  upload_timeout: 2m             # stale uploads are reconciled after this window
  max_object_bytes: 16777216     # ciphertext bytes; keep at or below the profile envelope
  max_host_bytes: 268435456
  max_node_bytes: 1073741824
  fence_retention: 720h          # must exceed retention; 0 selects the 30d default
  fence_max_per_host: 4096       # oldest scopes evicted past this cap
  s3:
    bucket: "${WHALEREIN_S3_BUCKET:-}"
    region: "${WHALEREIN_S3_REGION:-}"
    endpoint: ""                 # provider default, or an absolute S3-compatible URL
    force_path_style: false      # must stay false for Tencent COS
    prefix: "whalerein-relay"
    presign_ttl: 10m
    access_key_id: "${WHALEREIN_S3_ACCESS_KEY_ID:-}"
    secret_access_key: "${WHALEREIN_S3_SECRET_ACCESS_KEY:-}"
    session_token: "${WHALEREIN_S3_SESSION_TOKEN:-}"
```

Hub defaults to a 16,776,896-byte plaintext cap so the encrypted attachment,
including its STREAM frames, fits that Access object limit. Set
`WHALEREIN_ATTACHMENT_MAX_BYTES` for deployments with a different limit and
allow 20 bytes per frame, including the final frame.

`storage.retention` must be at least the Host attachment object TTL. The Host
default is 30m; `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS` accepts 60s through 7d and
rejects anything outside that range (falling back to the default with a
startup warning). Keep Access retention above the effective Host TTL plus the
one-minute skew margin or reservations are rejected with `expiry exceeds the
node retention`. The acceptance harness checks the exact Host binary, asserts
the effective TTL from the Access row, and fails if the Host rejected the
override.

`upload_timeout` bounds how long a reservation may stay without finishing
before restart reconciliation can fence it. Set it well below `retention`.
For a prepared S3 multipart upload the effective fence covers the presigned
part-grant window as well: `Recover` fences a reserved row only after
`max(upload_timeout, min(presign_ttl, remaining retention))` has elapsed since
the upload was prepared, because direct part PUTs to the provider never touch
the reservation row's `updated_at`. A slow multi-part upload can therefore
continue until its part grants expire without being expired early; once that
window passes, abandoned uploads are fenced and cleanup aborts them. Rows whose
provider upload id was never persisted keep the plain `upload_timeout` fence
(no grants were issued). Access enforces a one-minute clock-skew margin:
`retention` must exceed `upload_timeout`, `read_timeout` (60s by default) and,
in s3 mode, `presign_ttl` by that margin. A short `retention` therefore fails `-check-config` before the
listener opens; pick the smallest value that satisfies all three. Example for a
fast lifecycle drill: `retention: 5m`, `upload_timeout: 5s`, `presign_ttl: 1m`.

`fence_retention` must exceed `storage.retention`, because deleting a fence row
while an object that references it can still be read would resurrect Host-fenced
ciphertext as generation zero. `0` selects the 30-day default before that
comparison, so `fence_retention: 0` with `retention` of 30 days or more fails
`-check-config`. Cleanup and the per-Host cap also refuse to delete a row still
referenced by a live (`reserved`/`ready`, unexpired) object, so a tightened
cutoff cannot bypass the invariant.

## Host settings

| Variable | Purpose |
| --- | --- |
| `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS` | Object/cache lifetime override in milliseconds. Minimum 60s, maximum 7d; out-of-range values are rejected and the Host falls back to the 30m default. Must stay below Access `storage.retention` by the clock-skew margin. |
| `WHALEREIN_HUB_METRICS_ADDR` | Enables a localhost-only Prometheus `/metrics` endpoint, for example `127.0.0.1:9464`. |
| `WHALEREIN_HUB_STATE_DIR` | Durable Host state; the attachment cache lives in `host/hub.sqlite`. |
| `WHALEREIN_HUB_ACCESS` | Access public base URL used for reserve/verify/delete. |

### Standalone Host enrollment

A Standalone Access node authorizes only Hosts it has enrolled. Mint a
one-time code on the loopback admin plane and give it to the Host exactly once:

```bash
ENROLL_URI="$(docker exec whalerein-access whalerein-access enroll-host)"
WHALEREIN_HUB_ENROLL_URI="$ENROLL_URI" \
  ./target/debug/examples/relay_host --invitations=1   # never log or persist the URI
```

The Desktop Hub performs the same exchange from its Settings enrollment flow.
The headless Host fixture `cargo run -p whalerein-hub-dsh --example relay_host`
reads the code from `WHALEREIN_HUB_ENROLL_URI`.

The Host signs the documented `standalone-host-enroll-v1` transcript with its
Hybrid Host identity, redeems the code at
`POST {access_origin}/v1/standalone/hosts/enroll`, and then presents
`host:<hostId>` plus the returned `relayCredential` to `/v1/ws`. Access stores
only the SHA-256 of that credential; revoking the Host row in the admin plane
invalidates it immediately.

`host_provisioning_token` / `WHALEREIN_HUB_WS_PASSWORD` is **legacy**. It
remains a required configuration key for schema compatibility, but it no
longer authenticates a Standalone Host: an unenrolled Host, a revoked Host and
a wrong credential are all rejected before the WebSocket upgrade. A Host that
has no enrollment code must be enrolled with `whalerein-access enroll-host`
first.

The Host writes spool files under its process `TMPDIR` and removes them on
success, failure and drop. Point `TMPDIR` at a volume with headroom for one
attachment at a time; the Host has no separate spool-directory setting today.

## Tencent COS permissions

Use a dedicated bucket/prefix and a least-privilege policy. The Access service
needs these object actions on `whalerein-relay/*` (the configured
`storage.s3.prefix`):

```text
HeadObject
GetObject
PutObject                 # single-part and multipart part upload
DeleteObject
AbortMultipartUpload
```

Multipart also uses `CreateMultipartUpload` and `CompleteMultipartUpload`;
COS exposes the multipart family through `PutObject`/`InitiateMultipartUpload`
plus `CompleteMultipartUpload`. The acceptance harness and operator tooling
additionally need:

```text
ListBucket             # list objects under the test prefix
ListMultipartUploads   # prove a killed upload left no incomplete multipart
```

Grant the two list actions only to the test/operator principal if you want the
runtime principal narrower. `ListObjectsV2` alone cannot see an unfinished
multipart upload. The provider acceptance probe in
`services/access/internal/s3payload` should be run once per target bucket.

The bucket must allow the deployment's clock skew. An Access node with a clock
more than the presign window ahead/behind the provider will fail signature
validation; see the clock-skew drill.

## Addressing constraint (H4)

**Tencent COS requires virtual-hosted-style addressing.** Path-style requests
fail with `PathStyleDomainForbidden`. Keep:

```yaml
storage:
  s3:
    endpoint: "https://cos.ap-beijing.myqcloud.com"
    force_path_style: false
```

The bucket is selected by the endpoint/host, not by a `/bucket/key` path. Do
not put a bucket name in `endpoint` for COS. Access validates the bucket,
region, credentials and prefix before listening, but it cannot prove provider
addressing policy from local config: `force_path_style: true` is accepted by
`-check-config` and only fails at the provider. The acceptance harness refuses
to run against a `myqcloud.com` endpoint with path style enabled; operators
should apply the same gate before rollout.

Path-style is supported only for S3-compatible providers that require it (for
example MinIO). Set `force_path_style: true` and a base endpoint there, and run
the compatibility drill in
[attachment fault drills](attachment-drills.md#s3-compatible-provider-minio-or-aws).

## Metrics and alerts

Access exports:

```text
whalerein_relay_attachment_reservations_total{mode,result}
whalerein_relay_attachment_ready_bytes_total
whalerein_relay_attachment_fetches_total{result}
whalerein_relay_attachment_plans_total{result}
whalerein_relay_attachment_verifications_total{result}   # found | missing | conflict | mismatch | unverifiable | error
payload_cleanup_retries_total
payload_reconcile_actions_total{action}
```

Every `whalerein_relay_attachment_verifications_total` result other than
`found` is a verification failure, including provider corruption (`conflict`,
`mismatch`) and a provider that cannot prove a content digest (`unverifiable`);
the attachment verify alerts therefore match `result!="found"`.

The Host contract (when `WHALEREIN_HUB_METRICS_ADDR` is enabled) is documented
in `tests/e2e/attachment-cos/host-metrics-contract.md`: cache hits/misses,
verify outcomes, re-uploads, upload failures and active flights.

Load the alert rules:

```bash
# Validate first.
promtool check rules deploy/prometheus/attachment-alerts.yaml

# Prometheus server: add to prometheus.yml and reload.
rule_files:
  - /etc/whalerein/attachment-alerts.yaml
curl -X POST http://127.0.0.1:9090/-/reload

# Prometheus Operator: ship the file as a PrometheusRule instead.
kubectl -n monitoring create configmap whalerein-attachment-alerts \
  --from-file=attachment-alerts.yaml=deploy/prometheus/attachment-alerts.yaml
```

The alerts cover verify failures, upload/reservation failures, a cache-miss
storm, and cleanup/reconciliation failures. If a deployed Host does not enable
`WHALEREIN_HUB_METRICS_ADDR`, the `whalerein_hub_*` rules evaluate to no data;
treat that as a missing signal, not a healthy zero.

## CI verification

The Linux job `Attachment E2E (files backend)` in
[`.github/workflows/integration.yml`](../../.github/workflows/integration.yml)
runs the files-backend lifecycle on `ubuntu-26.04` with no COS, MinIO, browser or
model credentials. It follows the integration workflow's gates:

- pull request: runs only when the `run-integration` label is attached;
- merge queue, nightly schedule, manual dispatch and reusable release calls:
  always run it.

The job installs Go 1.27.4, Node.js 26.13.1, pnpm 12.21.0, Rust 1.100.0,
`protoc` 36.2 (via `tools/repo/protoc-linux.sh`, required by the Rust proto
binding build) and `dsh` 0.2.2-rc.1 from the repository-pinned
`tests/integration/native/package-lock.json` (public npm; no private registry).
The harness builds one Access binary whose in-process WebSocket listener
performs the handshake, channel authorization and metering; there is no relay
or plugin to build.

After building `ACCESS_BIN`, `CLI_BIN` and `RELAY_BIN`, the job runs:

```bash
ACCESS_BIN="$PWD/.data/bin/whalerein-access" \
CLI_BIN="$PWD/target/debug/whalerein" \
RELAY_BIN="$PWD/target/debug/examples/relay_host" \
WHALEREIN_E2E_NO_BUILD=1 \
WHALEREIN_E2E_TOTAL_TIMEOUT=1800 \
ACCESS_BUILD_ROOT=/usr/local/include \
tests/e2e/attachment-cos/run.sh --backend files --no-build --strict
```

The job has a 75-minute bound; the harness's own deadline is 30 minutes. On
failure it uploads `run/provenance.json`, `run/results.json`, metric snapshots,
the rendered Access config and logs as the `attachment-e2e-<sha>-<attempt>`
artifact (retained 7 days). Those logs can contain runtime tokens and pairing
material, so treat the artifact as sensitive.

Coverage is the files backend: baseline cache miss/hit, image media-type
normalization, Host and Access restart cache hits, device scoping, the 32/33 MiB
limit, and retention when the Host TTL is configured. The COS-only `presign` and
`multipart` scenarios report `SKIP`; real COS acceptance still needs the
credentialed nightly/manual run described in the harness README.

### ENOSPC on Linux

The `enospc` scenario is automated only on macOS, where the harness mounts a
16 MiB `hdiutil` disk image as the Host `TMPDIR`. The harness does not mount a
tmpfs itself (that needs root), so on Linux it records `DRILL`, not `PASS`.
`DRILL` is allowed under `--strict`; only `BLOCKED` fails. The Linux CI job
therefore does **not** prove the Host spool ENOSPC path. To exercise it on Linux,
run the root tmpfs procedure in
[the attachment drills](attachment-drills.md#host-spool-enospc-d1): mount a
16 MiB tmpfs, fill it, set `TMPDIR` to the mount for the relay host, then repeat
the download and confirm the failure leaves no spool file, no Access row and a
live Host.

The job is new and locally validated on macOS (workflow lint and the files
suite against the current revision); it has not yet run on GitHub's Linux runners
and must not be reported as Linux CI evidence until it does.

## Troubleshooting

| Symptom | Likely cause | Action |
| --- | --- | --- |
| Downloads fail after a cache hit; verify logs `missing` | Provider object deleted/expired, lifecycle policy shorter than Access retention, or a wrong prefix | Check bucket lifecycle and prefix. The Host should re-upload automatically; if it does not, collect Host verify metrics/logs. |
| Verify returns `403` | Wrong credentials, bucket policy, or a device requesting another device's object | Check the policy actions above. Device objects are device-scoped; a foreign device must get `403`, not a successful plan. |
| Reserve returns `400 expiry exceeds the node retention` | Host TTL/expiry larger than `storage.retention` | Raise `storage.retention` or lower `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS`. |
| Reserve returns `400` size/quota | `max_object_bytes`, `max_host_bytes`, `max_node_bytes`, `max_objects` | Compare ciphertext bytes (plaintext plus 20 bytes per STREAM frame, including the final frame) with the configured limit. |
| `PathStyleDomainForbidden` | `force_path_style: true` against COS | Set it to `false` and use the regional COS endpoint. |
| `403` on a signed part URL | Part URL expired (`presign_ttl`) or clock skew | Re-open the attachment; check NTP. A retry should get a fresh plan without a new reservation. |
| Incomplete multipart uploads accumulate | Host killed mid-upload, or cleanup/reconciliation not running | List multipart uploads under the prefix; confirm `AbortMultipartUpload` permission and `cleanup_interval`/`upload_timeout`. |
| Downloads fail with `attachment spool failed` / ENOSPC | Host `TMPDIR` is full | Free space or move `TMPDIR`; retry. Partial spool files are removed by RAII. |
| `503` around verify | Access/provider transient failure | Check provider reachability and Access logs; retry. Until D6 fail-closed handling lands a verify error keeps the cached reference, so a sustained outage needs the verify-failure alert rather than disabling verification. |
| Download plan expired immediately | `presign_ttl` shorter than the transfer budget | Raise `presign_ttl`; the Host refreshes the plan on the next `GET`, but an already issued URL cannot be extended. |
| Device B gets `403` for a device A attachment | An older Host reused device A's object; the current Host keys the cache by device and B materializes its own object | Confirm the deployed Host has the device-scoped cache key. A **third** device receiving `403` is the intended boundary, not a fault. Never enable cross-device object reuse as a workaround. |

## Multi-node note

Each reservation returns `owner_node_id` and `upload_path`; a caller resolves
that owner to the configured base path. Do not route a wrong-node object
through another node: Access returns `409 conflict` with
`reason=wrong_owner_path` and the authoritative `WhaleRein-Owner-Node` header.
The repository does not provide multi-node ingress, DNS or certificate
automation. Keep `storage.node_id` unique per node and use one bucket prefix per
deployment (a shared prefix across nodes is unsupported).
