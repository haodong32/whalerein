# Attachment transport fault drills

These are operator drills for failures that the deterministic acceptance
harness cannot safely inject (or cannot inject without root). Each entry states
the command shape, the expected observable outcome and the evidence to record.
They are **drills, not automated coverage**, unless a line explicitly says the
harness automates it.

Run drills against a disposable Access + Host stack and a test bucket prefix.
Never run them against a production prefix. Keep the Host/Access logs and the
Acceptance harness `results.json` with the drill record.

## Access restart

Automated by `tests/e2e/attachment-cos/run.sh --scenario restart` (files or COS
backend). It restarts both processes and downloads with a fresh sealed
reference; no new reservation may appear.

Manual repeat:

```bash
# 1. Materialize an attachment and download it once.
whalerein --config "$CLIENT_CONFIG" --secrets-dir "$CLIENT_SECRETS" \
  session download "$REFERENCE" --host "$HOST" --session "$SESSION" --to /tmp/a

# 2. Restart Access with its normal supervision (Compose or systemd).
docker compose --env-file deploy/.env -f deploy/compose/stack.yaml restart access
# or: systemctl restart whalerein-access

# 3. Wait for readiness, then read history again for a fresh sealed reference.
curl -fsS http://127.0.0.1:8080/readyz
whalerein ... session history "$SESSION" --host "$HOST" --max-messages 20
whalerein ... session download "$NEW_REFERENCE" --host "$HOST" --session "$SESSION" --to /tmp/b
```

Expected:

- `/readyz` returns to `ready` after SQLite, WebSocket, presence and storage checks.
- The new download succeeds and its SHA-256 matches the first download.
- Access `whalerein_relay_attachment_reservations_total{mode=...,result="ok"}`
  does not increase for the second download; `GET /v1/relay/objects/{id}`
  plans increase.
- If the Host cache is stale, verify may run again; that is allowed.

Failure signatures: second download gets a new reservation (cache was not
durable), or a `403`/`404` after restart (identity or owner-node mismatch).

## DNS failure

```bash
# Resolve the Access hostname before the drill.
getent hosts access.example.com      # Linux
dscacheutil -q host -a name access.example.com   # macOS

# Point the name at a black hole in a disposable /etc/hosts (or block UDP/TCP 53
# for the test process with the platform firewall).
sudo sh -c 'printf "127.0.0.1 access.example.com\n" >> /etc/hosts'
```

Expected:

- New relay requests fail with a typed transport error; the CLI exits non-zero
  and does not report a verified download.
- Cached plaintext already on disk is unaffected.
- `whalerein_relay_attachment_verifications_total{result="error"}` and the
  verify-failure alert rise. The Host must fail closed after bounded retries,
  not keep handing out a reference it cannot verify (D6).
- After restoring DNS, a retry succeeds without a manual cache purge.

Do not edit `/etc/hosts` on a shared workstation permanently; remove the line
and flush the resolver cache (`dscacheutil -flushcache` on macOS,
`resolvectl flush-caches` on systemd-resolved).

## Network partition between Host and Access

```bash
# macOS (pf): block the Access port for the Host process only if you can scope
# by user; otherwise use a dedicated test network namespace/VM.
sudo pfctl -e
sudo pfctl -f /tmp/whalerein-partition.pf
# Linux test namespace example:
sudo ip netns add wr-test
sudo ip netns exec wr-test iptables -A OUTPUT -p tcp --dport 8080 -j DROP
```

Expected:

- Reserve/verify calls time out or return `503`/connection errors; the Host
  does not publish a plan backed by an unverified object.
- In-flight uploads either finish before the partition or are reconciled later:
  Access retains the reservation until `upload_timeout`/retention, then aborts
  the provider multipart. Provider multipart listing must return zero after the
  sweep.
- WebSocket registry presence eventually marks the Host offline; clients should surface a
  transient error and retry, never a digest mismatch.
- After removing the partition, restart reconciliation (`Recover`) either
  publishes a complete object with matching length/digest or deletes it.

Record: time to first typed error, time to Host offline, multipart count before
and after, and whether a retry produced a new reservation.

## Clock skew

Presign and Host signatures are time-bounded. Test both directions:

```bash
# In the disposable Access container/VM only:
sudo date -s '+10 minutes'      # ahead of the provider
# test upload/download, then:
sudo date -s '-20 minutes'      # behind
# restore with NTP:
sudo timedatectl set-ntp true   # systemd
sudo sntp -sS pool.ntp.org      # macOS (may require Full Disk Access)
```

Expected:

- Access startup/readiness may still pass, but a signed part URL or provider
  request fails with a signature/skew error shortly after the change.
- The Host retry should re-open the attachment and obtain a fresh plan; it must
  not silently serve stale ciphertext or a corrupted plaintext.
- After clock restoration, a new download succeeds and matches the fixture
  digest.
- Keep `storage.presign_ttl` and the Host/Access signature windows larger than
  the maximum observed NTP offset; a skew budget is still an open gap
  (REL-11/OPS-19).

Record: skew direction, error class, whether a fresh plan was issued, and
recovery time after NTP sync.

## Host spool ENOSPC (D1)

Automated on macOS by `--scenario enospc` (a 16 MiB disk image is mounted and
used as the Host `TMPDIR`). On Linux automation needs a tmpfs mount; without
root, run the manual version:

```bash
# macOS: create and mount a tiny image.
hdiutil create -size 16m -fs MS-DOS -volname WRENOSPC /tmp/wrenospc.dmg
mkdir -p /tmp/wrenospc
hdiutil attach -nobrowse -mountpoint /tmp/wrenospc /tmp/wrenospc.dmg

# Linux (root): same idea with tmpfs.
sudo mkdir -p /mnt/wrenospc
sudo mount -t tmpfs -o size=16m tmpfs /mnt/wrenospc

# Fill it, then start the Host with TMPDIR pointing at the mount.
python3 - <<'PY'
import pathlib
with open('/tmp/wrenospc/filler', 'wb') as f:
    while True:
        try: f.write(b'\0' * 1048576)
        except OSError: break
PY
TMPDIR=/tmp/wrenospc WHALEREIN_HUB_STATE_DIR=/tmp/wr-host ... relay_host

# Open and download a 2 MiB attachment through the CLI.
```

Expected:

- The download fails with a Host error (`attachment spool failed`/internal);
  it must not report `verified`.
- No `whalerein-attachment-*` file remains in the mount.
- No new Access row and no Host cache row are created.
- The Host process stays alive and other RPCs continue.
- Remove the filler (or remount with space) and retry: the same attachment now
  downloads with the expected digest.

Unit-test pointer: `host/hub/src/transport/attachment_spool.rs` covers Drop on
create/push/finish failure and `finish` fsync. The drill is the real-disk
counterpart.

## Image media-type normalization (N7/D9)

Automated partially by `--scenario image`:

- a real PNG uploaded with `mediaType=image/png` must download and report
  `image/png`;
- the same bytes uploaded as a file with no media type must be normalized to
  `application/octet-stream` and remain downloadable (not poisoned).

The `image/png; charset=binary` fixture cannot be produced through DSH 0.2.2's
upload API: `uploadImageStream` accepts only the four canonical image types and
rejects parameters with `UNSUPPORTED_IMAGE_TYPE`. That variant belongs to a
legacy/foreign history projection. Unit-test pointers:

- `host/plugins/dsh-app-server/src/projector.js` (`safe_media_type`, file fallback);
- `crates/core/src/attachments.rs` (media-type validation).

Manual legacy-history drill (disposable `DSH_HOME` only): stop DSH, edit the
session log so an image attachment's `mediaType` is
`image/png; charset=binary`, restart DSH and the Host, then download. Expected:
the Host normalizes it to `image/png` (or `application/octet-stream` if the
bytes are not a valid image) and the second download is a cache hit, not a
permanent failure. Never do this to a real session log.

## Real UI / model entry (E1)

The automated harness uses the same DSH Web upload route that the UI uses
(`POST /api/session/uploadFileBinary`), but it does not drive a browser or a
live model turn. Manual drill:

1. Start DSH Web against the disposable stack.
2. Drag a file into the composer and send one prompt in the UI.
3. Read history with the CLI and download the attachment with the CLI.
4. Repeat with an image; confirm `media_type` and SHA-256.

Expected: the UI-created attachment is discoverable by CLI history and its
bytes match the local file. A model-generated attachment follows the same
history/`openAttachment` path; a live model API key is intentionally not part
of CI. Record the DSH version and the browser build.

## S3-compatible provider (MinIO or AWS)

```bash
docker run --rm -p 127.0.0.1:9000:9000 \
  -e MINIO_ROOT_USER=test -e MINIO_ROOT_PASSWORD=testtest \
  quay.io/minio/minio server /data

# Point the harness at MinIO with path-style addressing.
COS_BUCKET=whalerein-test COS_REGION=us-east-1 \
COS_ENDPOINT=http://127.0.0.1:9000 \
COS_SECRET_ID=test COS_SECRET_KEY=testtest \
WHALEREIN_E2E_S3_FORCE_PATH_STYLE=1 \
tests/e2e/attachment-cos/run.sh --backend cos --scenario baseline
```

Expected: baseline upload/download/cache-hit/self-heal pass with path style.
For AWS, use the regional endpoint, `force_path_style: false`, and the same
actions as the COS policy. This drill is not run in CI because it needs a
provider container; the harness reports `SKIP` without credentials, never a
false pass.

## COS path-style negative check (H4)

```bash
COS_BUCKET=... COS_SECRET_ID=... COS_SECRET_KEY=... \
COS_ENDPOINT=https://cos.ap-beijing.myqcloud.com \
WHALEREIN_E2E_S3_FORCE_PATH_STYLE=1 \
tests/e2e/attachment-cos/run.sh --backend cos
```

Expected: the harness refuses before any network call with
`Tencent COS forbids path-style addressing (PathStyleDomainForbidden)`.
A direct provider probe should return `PathStyleDomainForbidden`; that is a
configuration error, not a transient failure.

## Retention and Host TTL (B1)

Automated by `--scenario retention` when the built Host exposes
`WHALEREIN_ATTACHMENT_OBJECT_TTL_MS`; a re-used older binary reports `BLOCKED`
with that exact dependency. The operator drill is:

1. Set Access `storage.retention: 5m`, `cleanup_interval: 1s`,
   `upload_timeout: 5s` (Access enforces a one-minute skew margin).
2. Restart Access and the Host with
   `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS=60000` (the Host rejects anything below
   60s and falls back to the 30m default).
3. Upload and download a small attachment; capture `object_id` and provider key.
4. Wait up to two minutes for the Access row to disappear (poll
   SQLite/provider, do not guess).
5. Confirm the provider object is gone; read history again and download.
6. Expected: a new reservation/object is created and the SHA-256 still matches.

If the Host sends the 30-minute default expiry against the 5-minute retention,
reservations are rejected; that is the dependency, not a test failure.

## Evidence to keep

For every drill record:

- Access/Host binary SHAs and git revision (`tests/e2e/.../run.sh` prints
  `PROVENANCE` lines);
- the command, start/end time and the typed error;
- Access `/metrics` before/after (relative deltas);
- provider object/multipart counts under the run prefix;
- whether a retry reused the same reservation or created a new one;
- the downloaded file SHA-256 and a `cmp` against the source fixture.
