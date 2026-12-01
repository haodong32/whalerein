# Attachment E2E: real DSH -> Rust Host -> Access S3 (Tencent COS) -> CLI

This harness proves the full attachment path against a real S3-compatible
provider instead of an in-process fake:

```text
native DSH file
  -> DSH bridge / Host attachment stream
  -> encrypted multipart object in Tencent COS
  -> Access download plan
  -> CLI direct GET + local sha256 verification
  -> second download served from the Host durable object cache
```

It is an acceptance harness only. The only repository artifacts are this
directory and `host/adapters/dsh/examples/relay_host.rs`; no production Rust or
Go source is changed.

## Prerequisites

- macOS or Linux with `bash`, `python3`, `curl`, `file`, `make`, and either
  `shasum` or `sha256sum`.
- Rust toolchain and Go 1.27.4. The script builds Access, the CLI, the Host
  example and the COS cleanup helper from the current checkout.
- `mosquitto` (2.1.x) plus the local WhaleRein plugin. If
  `deploy/mosquitto/plugin/whalerein.so` is absent, the script tries to build it
  with `make`; on macOS it uses `$(brew --prefix)/include`. On Linux install the
  broker headers or set `MOSQUITTO_PLUGIN`.
- `dsh` on `PATH` (validated with 0.2.2-rc.1). The script installs the local
  bridge plugin into a disposable `DSH_HOME` and starts an isolated DSH Web.
- COS credentials exported in the environment. They are never written to a
  config file or printed:

  ```bash
  set -a
  . /tmp/cos-credentials.env
  set +a
  ```

  Delete that file after the run. The credentials need list, get, put and
  multipart/delete permission on the test bucket.
- The target bucket, region and endpoint are fixed by default:

  | Setting | Value |
  | --- | --- |
  | Bucket | `whalerein-staging-1310819294` |
  | Region | `ap-beijing` |
  | Endpoint | `https://cos.ap-beijing.myqcloud.com` |
  | Addressing | virtual-hosted (`force_path_style: false`) |

  `COS_BUCKET`, `COS_REGION` and `COS_ENDPOINT` can override them for another
  staging target.

## Run

From the repository root on the target branch:

```bash
set -a; . /tmp/cos-credentials.env; set +a
tools/e2e/attachment-cos/run.sh
```

The script prints a disposable work directory, the fresh COS prefix, fixture
sha256 values, session identifiers, download checks and part counts. It exits
`0` only after all of these pass:

1. Access starts with `storage.backend: "s3"` and a fresh COS prefix, and
   `/readyz` reports `ready`.
2. Mosquitto, isolated DSH Web, the Rust Host example and the CLI all start and
   the CLI pairs with the Host's fingerprint.
3. Two deterministic non-image fixtures are uploaded through DSH's native
   `uploadFileBinary` route and committed by a `session/prompt` that cites both
   file receipts.
4. The small (4096-byte) and large (9 MiB) attachments are downloaded and both
   the CLI-reported sha256 and the bytes on disk match the source fixtures.
5. A second download of each attachment causes **no new**
   `POST /v1/relay/objects`; only `GET /v1/relay/objects/{object_id}` download
   plans are issued. This is the Host cache hit.
6. Access has exactly two ready COS objects: one ciphertext part for the small
   attachment and two parts for the 9 MiB attachment. COS lists exactly those
   two ciphertext objects and their byte total matches the Access rows.
7. The trap stops every process and deletes every object under the run prefix;
   cleanup verifies that zero objects remain.

On failure the script exits non-zero and keeps the work directory for
inspection. `host.log` and `dsh.log` contain runtime tokens and pairing data;
keep the work directory private and delete it after diagnosis.

## Deterministic native DSH fixture

The fixtures are generated as deterministic text, not random bytes:

```text
whalerein attachment e2e fixture line 0000000000 abcdefghijklmnopqrstuvwxyz 0123456789
```

- Small: exactly 4096 bytes.
- Large: exactly 9 MiB (`9437184` bytes), non-image (`file` reports
  `text/plain`).

The script uses the same raw HTTP route as DSH's own file-upload client:

```text
POST /api/session/uploadFileBinary?sessionId=<native-session>&name=<name>
Content-Type: application/octet-stream
<body = exact file bytes>
```

No `mediaType` query parameter is sent. DSH's `FileUploadService.uploadStream`
therefore stores the bytes verbatim instead of normalizing an image. The
response contains a one-prompt `receiptId` and a content-addressed
`attachmentId`; the script asserts `attachmentId == "sha256:<fixture sha256>"`.

The script then posts one `session/prompt` over the authenticated DSH Web
cookie:

```json
{
  "type": "client-request",
  "rpcId": "<random hex>",
  "method": "session/prompt",
  "payload": {
    "args": {
      "request": {
        "requestId": "<same hex>",
        "sessionId": "session-...",
        "mode": "queue",
        "content": [
          {"type": "text", "text": "Attachment e2e check. Reply OK only; do not read the attached files."},
          {"type": "file", "receiptId": "<small receipt>"},
          {"type": "file", "receiptId": "<large receipt>"}
        ]
      }
    }
  }
}
```

The model is deliberately asked not to read the files. The acceptance point is
the committed user message and its attachment refs in DSH history; a model
response is not required. The script polls `whalerein session history` until
both attachments are available and writes their opaque references to
`$WORK_DIR/run/ref-*.txt`.

## What the Host and Access do

- Access starts from `access/config.example.yaml`; the script changes only the
  local listeners, database path, broker URLs, storage backend and COS prefix.
  S3 credentials stay as `${WHALEREIN_S3_*}` placeholders in the YAML and are
  expanded from the inherited environment.
- The Host example (`host/adapters/dsh/examples/relay_host.rs`) attaches the
  live DSH bridge, registers a Host identity, prints a pairing invitation and
  runs the MQTT relay loop. The CLI pairs with the printed invitation.
- First download: the Host opens the DSH attachment, spools and encrypts it,
  reserves `POST /v1/relay/objects`, uploads each signed part directly to COS,
  and calls `POST /v1/relay/objects/{id}/finish`. The CLI then fetches
  `GET /v1/relay/objects/{id}` and reads the presigned COS URL directly.
- Second download: the Host durable cache returns the same object metadata
  before touching the adapter, so no new `POST /v1/relay/objects` occurs. The
  CLI still gets a fresh `GET /v1/relay/objects/{id}` download plan.

Expected default part counts and sizes (the script asserts them):

| Attachment | Plaintext | Ciphertext | Parts |
| --- | ---: | ---: | ---: |
| `wr-e2e-small.txt` | 4096 | 4116 | 1 (`4116`) |
| `wr-e2e-large.txt` | 9437184 | 9437384 | 2 (`8388608` + `1048776`) |

Ciphertext sizes include the 20-byte STREAM final frame. The 8 MiB boundary is
the Host's part split, not a COS limit.

## Cleanup helper

`cos_cleanup.go` uses the same AWS SDK virtual-hosted addressing as Access. It
refuses an empty or non-run-scoped prefix and never prints credentials or
signed URLs. It is used by the script and can be run manually:

```bash
go run ./tools/e2e/attachment-cos/cos_cleanup.go \
  -prefix whalerein-e2e/attachment-cos/<run-id> -delete=false   # inspect
go run ./tools/e2e/attachment-cos/cos_cleanup.go \
  -prefix whalerein-e2e/attachment-cos/<run-id>                 # delete + verify
```

## Manual prerequisites and limits

- The only unavoidable manual step is providing COS credentials and a working
  local Mosquitto plugin/DSH installation. Everything else is built and
  orchestrated by the script.
- The script uses random free local ports and a fresh `DSH_HOME`, Host state,
  SQLite database and COS prefix per run. It does not touch an existing
  developer `~/.whalerein` or `DSH_HOME`.
- This is a local standalone stack, not a Cloud deployment. It proves the real
  S3/COS object transport and the CLI byte path, not production ingress, TLS
  termination or multi-node Access.

## Verified run

On 2026-12-01 (Asia/Shanghai) two consecutive runs against
`whalerein-staging-1310819294` exited `0` with `E2E_RESULT=PASS`. The
deterministic fixtures produced:

| Fixture | Bytes | sha256 |
| --- | ---: | --- |
| `wr-e2e-small.txt` | 4096 | `697994798be0042e71802392d2cd21e20abf0f2112a6fc2bece1f76c071a74ad` |
| `wr-e2e-large.txt` | 9437184 | `f69aeb019e9a1b1866839847d77a76dab974045d830912d85d93424df29e588f` |

Observed object accounting (object ids vary per run):

```text
small: parts=1 ciphertext_bytes=4116
large: parts=2 ciphertext_bytes=9437384 (8388608 + 1048776)
POST /v1/relay/objects=2, GET /v1/relay/objects/{id}=4
second small download: POSTS unchanged at 2
second large download: POSTS unchanged at 2
COS_OBJECTS=2, CIPHERTEXT_TOTAL=9441500
COS_DELETED=2, COS_REMAINING=0
```
