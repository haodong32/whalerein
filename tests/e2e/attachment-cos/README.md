# Attachment object E2E harness

Deterministic end-to-end evidence for the DSH -> Rust Host -> Access -> CLI
attachment object path, on the local files backend or a real S3/COS provider.

```text
native DSH upload (no live model turn)
  -> Host opens the native attachment and spools it
  -> Access reserve / signed parts / finish
  -> CLI fetches a download plan, reads the object and verifies SHA-256
  -> second open proves the durable cache (no new reservation)
  -> provider loss proves verify 404 -> invalidate -> re-upload self-heal
```

The harness is intentionally conservative about evidence:

- No external model calls. Every wait polls a concrete condition under a
  run-wide deadline.
- Counters are asserted as **relative deltas**, never absolute totals.
- The run records git revision, dirty state, binary SHA-256, start time, total
  timeout and the free-disk threshold before it starts a service.
- Missing prerequisites produce `SKIP`; missing code contracts produce
  `BLOCKED`; neither is silently reported as `PASS`.
- COS credentials are passed only to Access and the cleanup helper, never
  exported to DSH, the Host or the CLI.

The disposable Host harness opts into local approval for its own fixture
claims. Invitations are written to private files that the CLI reads through
standard input. The devices scenario holds two independent CLI watches and
checks signed directory counts through a third device. It also checks the
remaining count after disconnecting one watcher.

## Quick start

```bash
# Fast, no stack, no credentials. Validates metrics parsing, relative deltas,
# race-checked ports, process-group cleanup, deterministic fixtures and
# provenance.
tests/e2e/attachment-cos/run.sh --self-test

# Validate every services/access/config.example.yaml replacement, the active
# client-reference binding and fixtures without building or starting anything.
tests/e2e/attachment-cos/run.sh --dry-run --backend files

# Local lifecycle without cloud credentials (files backend).
tests/e2e/attachment-cos/run.sh --backend files

# Standalone approval and revocation with a disposable local owner.
tests/e2e/attachment-cos/run.sh --backend files --scenario pairing --strict

# Real COS acceptance.
set -a; . /tmp/cos-credentials.env; set +a
tests/e2e/attachment-cos/run.sh --backend cos

# Fail (exit 2) instead of SKIP when COS credentials are absent.
WHALEREIN_REQUIRE_COS_TESTS=1 tests/e2e/attachment-cos/run.sh --backend cos
```

`--backend auto` (default) selects COS only when `COS_SECRET_ID` and
`COS_SECRET_KEY` are present.

## Native Agent routing

Run the dedicated identity scenario with the files backend.

```sh
tests/e2e/attachment-cos/run.sh --backend files --scenario agent-identity --strict
```

The harness installs and probes `@whalerein/dsh-app-server` for the `web`
and `studio` profiles. A duplicate `web` launch must report the same profile
ID on two healthy sockets with distinct incarnations. After killing the
duplicate, its stale socket must not prevent discovery of the live process.
Restarting `web` preserves the profile ID and creates a new incarnation.
A local model fixture exercises session creation, prompt send and watch, queue
removal, a two-client approval race, and an exact 10 MiB attachment read with a
retried chunk and final digest.
The harness uses the production Codex adapter with a local stdio App Server
fixture for `Codex · Studio Mac`. A paired CLI reads one Host row with a fresh
Agent count of three and checks the exact Agent names. It creates a session
against each stable Agent ID through Access over WebSocket, then verifies each
Agent-specific session list contains the expected session and provenance.
The Codex fixture records its creation call so the test checks dispatch at
the App Server boundary too. The CI log records the three routing results.
Structured CLI evidence is under `run/agent-identity/` in the disposable run.

## Status vocabulary and exit codes

| Status | Meaning | Exit impact |
| --- | --- | --- |
| `PASS` | Assertion executed and passed. | 0 |
| `SKIP` | Prerequisite absent (credentials, backend, provider container). Reason printed. | 0 unless `--strict` |
| `BLOCKED` | A required code contract is not implemented. Exact dependency printed. | 0 by default; 3 with `--strict` |
| `DRILL` | Only a documented manual procedure exists. | 0 |
| `FAIL` | Assertion executed and failed. | 1 |

Commands exit `2` when COS tests are explicitly required but credentials are
missing. `--strict` makes any `BLOCKED` scenario exit `3`; use it in release
gates so a partially implemented contract cannot be mistaken for green.

## Scenarios

| Name | Backend | What it proves |
| --- | --- | --- |
| `baseline` | files or COS | Small (4 KiB) and large (9 MiB) cache miss/hit; Access metric deltas; provider object/byte accounting; multipart cleanup; on COS, out-of-band object loss self-heals with exactly one replacement reservation. |
| `image` | files or COS | Canonical `image/png` download; same bytes uploaded with an empty media type normalize to `application/octet-stream` and stay downloadable; parameterized media type is rejected by DSH 0.2.2 (documented legacy-history drill). |
| `restart` | files or COS | Host restart plus a new sealed reference is a verified cache hit (no new reservation, same SHA); Access restart repeats the proof. |
| `devices` | files or COS | Device A and device B each materialize their own device-scoped object; a third paired device's bearer token gets `403` for B's object. `BLOCKED` when device-scoped caching (D1/N1) is not implemented. |
| `limits` | files (COS opt-in) | 32 MiB plaintext accepted at the configured boundary; 33 MiB rejected with no Access row, no Host cache row and no leaked spool file. |
| `presign` | COS only | Short `presign_ttl`; after the URL lifetime a retry issues a fresh plan and downloads without a new reservation. |
| `multipart` | COS only | Host is SIGKILLed while an upload reservation is in flight; restart reconciliation sweeps it, provider multipart count returns to zero, and a retry succeeds. `BLOCKED` if Access cannot sweep the stale reservation. |
| `retention` | files or COS | Waits for `storage.retention` to delete the object and for the Host TTL to expire, then proves re-materialization with a new object. Requires `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS`; otherwise `BLOCKED`. |
| `enospc` | files or COS | Host `TMPDIR` on a full disk image: download fails cleanly, no spool leak, no Access row, Host stays alive, retry after freeing space succeeds. Automated on macOS with `hdiutil`; on Linux the harness records `DRILL` because mounting a tmpfs needs root (see [Linux caveat](#linux-caveat-for-the-enospc-scenario)). |

`--scenario all` (default) runs every scenario; `retention` runs last because it
restarts Access with short lifetimes.
`--scenario` accepts only the names in this table: `all` must appear alone,
`pairing` and `agent-identity` each run alone, and unknown, empty or
comma-malformed selections fail before any dry-run, build or service starts.
A non-dry-run invocation that records no scenario results exits non-zero, and
the results writer refuses to emit a passing `results.json` with zero
scenarios. If `results.json` cannot be written, the run reports `FAIL` and
exits non-zero instead of printing `E2E_RESULT=PASS`.

## What the harness asserts

### Provenance (N13)

Before any service starts:

```text
PROVENANCE revision=<40-hex> branch=<branch> dirty=<0|1> started_at=<UTC>
           timeout_s=1800 min_free_bytes=2147483648
PROVENANCE binary=access sha256=<64-hex> path=...
PROVENANCE binary=cli sha256=... path=...
PROVENANCE binary=relay sha256=... path=...
```

The same data is written to `$WORK_DIR/run/provenance.json`. A dirty tree is
recorded and printed; set `WHALEREIN_E2E_REQUIRE_CLEAN=1` to fail on it. Binary
digests are re-checked after the scenarios, so a replaced binary fails the run.

### Access metrics

Snapshots of `http://127.0.0.1:<access>/metrics` use the isolated stack’s admin bearer and are parsed with a small
Prometheus-text reader. Per scenario the harness asserts deltas such as:

```text
whalerein_relay_attachment_reservations_total{mode="s3",result="ok"} +1   (cache miss)
whalerein_relay_attachment_reservations_total{mode="s3",result="ok"} +0   (cache hit)
whalerein_relay_attachment_ready_bytes_total                         +ciphertext
whalerein_relay_attachment_plans_total|fetches_total{result="ok"}     >=1 (plan issued)
whalerein_relay_attachment_verifications_total{result="missing"}     +1 (self-heal)
```

Verify caching (D7/A5) is tolerated: a cache hit may legitimately add zero
verify calls. The harness never asserts `VERIFY_POSTS == 1` as an absolute
number.

### Host metrics (optional contract)

If `WHALEREIN_HUB_METRICS_ADDR` is set, the Host must expose a loopback
Prometheus endpoint. The minimum family names and the assertions are in
[`host-metrics-contract.md`](host-metrics-contract.md). Without an endpoint the
harness records `host_metrics=SKIP`; with an endpoint that lacks the families it
records `BLOCKED` (an empty endpoint is not evidence). Access metrics are always
asserted.

### Determinism and isolation

- Random free ports are bound/checked before use; a service that loses a bind
  race is restarted with a freshly checked port (bounded retries).
- Each service runs in its own process group; cleanup signals the group, waits
  and escalates to SIGKILL, then proves no member is alive.
- The DSH App Server package is installed into a disposable `DSH_HOME` and
  listens in a short, private runtime directory shared with the Host fixture.
- The fixture uses DSH Web's native upload API to seed attachment contents.
  The Host reads the committed attachments through DSH App Server.
- The harness renders `http.client_reference` enabled with the generated
  `WHALEREIN_CLIENT_REF_KEY`, so Access HTTP request records carry windowed
  `client_ref` pseudonyms rather than client addresses. `--dry-run` asserts
  that the rendered configuration binds the key and the `monthly` window.
- A single run-wide watchdog enforces `WHALEREIN_E2E_TOTAL_TIMEOUT` and marks a
  timeout as a failure even if a wait is stuck.
- A fresh `WORK_DIR` is required (the harness refuses an existing Access DB).

## Credentials and environment

COS variables (never written to tracked files or logs):

```text
COS_SECRET_ID, COS_SECRET_KEY, COS_SESSION_TOKEN (optional)
COS_BUCKET, COS_REGION, COS_ENDPOINT
```

They are handed to Access (`WHALEREIN_S3_*` placeholders expanded by Access) and
to `cos_cleanup` per invocation. They are **not** exported to every child.

Useful overrides:

| Variable | Default | Meaning |
| --- | --- | --- |
| `WHALEREIN_E2E_TOTAL_TIMEOUT` | `1800` | Whole-run deadline in seconds. |
| `WHALEREIN_E2E_MIN_FREE_BYTES` | `2147483648` | Refuse to start below this free space on `WORK_DIR`, the repo and `TMPDIR`. |
| `WHALEREIN_E2E_STRICT` | `0` | `1` makes `BLOCKED` exit 3. |
| `WHALEREIN_E2E_NO_BUILD` | `0` | `1` reuses `ACCESS_BIN`, `CLI_BIN`, `RELAY_BIN`. |
| `WHALEREIN_E2E_REQUIRE_CLEAN` | `0` | `1` fails on a dirty git tree. |
| `WHALEREIN_E2E_DSH_VERSION` | `0.2.2-rc.1` | Exact expected `dsh --version`. |
| `WHALEREIN_E2E_ALLOW_DSH_VERSION` | `0` | `1` accepts a different DSH version (recorded). |
| `WHALEREIN_E2E_S3_FORCE_PATH_STYLE` | `0` | `1` uses path style for MinIO; refused for `myqcloud.com`. |
| `WHALEREIN_E2E_LIMITS_S3` | `0` | `1` runs the 32/33 MiB scenario against COS too. |
| `WHALEREIN_E2E_MULTIPART_BYTES` | `25165824` | Fixture size for the killed-upload scenario. |
| `WHALEREIN_E2E_VERIFY_CACHE_WAIT_MS` | `31000` | Wait out a positive Host verify cache before deleting the provider object for self-heal. |
| `WHALEREIN_HUB_METRICS_ADDR` | auto | Host metrics endpoint, for example `127.0.0.1:9464`. |

`--no-build` is the CI fast path after a normal build. Default builds are
`go build ./services/access/cmd/server`, `cargo build -p whalerein-cli`,
`cargo build -p whalerein-hub-dsh --example relay_host` and the cleanup helper.

## CI recipe

The Linux job is `Attachment E2E (files backend)` in
[`.github/workflows/integration.yml`](../../../.github/workflows/integration.yml).
It follows the integration workflow's gates: a pull request runs it only after
the `run-integration` label is attached, while merge-queue, nightly schedule,
manual dispatch and reusable release calls always run it. A skipped job is
reported as skipped, never as a pass.

The job installs Go 1.27.4, Node.js 26.13.1, pnpm 12.21.0, Rust 1.100.0,
`protoc` 36.2 (via `tools/repo/protoc-linux.sh`, required by the Rust proto
binding build) and the repository-pinned `dsh` 0.2.2-rc.1 from
[`tests/integration/native/package-lock.json`](../../integration/native/package-lock.json)
(public npm, no private registry). Access serves its own WebSocket transport, so
the harness needs no relay install, plugin build or relay headers. No COS
credentials, MinIO, browser or model API key are required.

After building the binaries, the job runs exactly:

```bash
mkdir -p .data/bin
go build -o .data/bin/whalerein-access ./services/access/cmd/server
cargo build -p whalerein-cli
cargo build -p whalerein-hub-dsh --example relay_host

ACCESS_BIN="$PWD/.data/bin/whalerein-access" \
CLI_BIN="$PWD/target/debug/whalerein" \
RELAY_BIN="$PWD/target/debug/examples/relay_host" \
WHALEREIN_E2E_NO_BUILD=1 \
WHALEREIN_E2E_TOTAL_TIMEOUT=1800 \
tests/e2e/attachment-cos/run.sh --backend files --no-build --strict
```

The job has a 75-minute bound (the harness spends at most 30 minutes in its own
deadline) and uploads `run/provenance.json`, `run/results.json`, Access/Host
metric snapshots, rendered config and logs as the
`attachment-e2e-<sha>-<attempt>` artifact when it fails. The artifact can contain
runtime tokens and pairing material; keep it restricted to the repository's
normal artifact access and short retention.

The same command works locally after a normal build. For a
credentialed COS acceptance run (secrets injected by the CI secret store):

```bash
# Optional nightly COS job.
WHALEREIN_REQUIRE_COS_TESTS=1 tests/e2e/attachment-cos/run.sh --backend cos --strict
```

The local run needs `dsh`, `python3`, `curl` and the usual build toolchain for
Access, the CLI and the Host relay. It does not need COS credentials, MinIO, a
browser or a model API key.

### Linux caveat for the ENOSPC scenario

The `enospc` scenario is automated only on macOS, where the harness mounts a
16 MiB `hdiutil` disk image as the Host `TMPDIR`. The harness does not mount a
tmpfs itself (that needs root), so on Linux it records `DRILL` instead of `PASS`.
`DRILL` is not a failure under `--strict`; only `BLOCKED` is.
The Linux CI job therefore proves every files-backend scenario except the
ENOSPC path. Run the root `tmpfs` procedure in
[`docs/operations/attachment-drills.md`](../../../docs/operations/attachment-drills.md#host-spool-enospc-d1)
to exercise it on Linux.

The job was added and validated locally on macOS (workflow lint plus the files
suite against the current revision); it has **not** been executed on a GitHub
Linux runner yet. Do not cite it as Linux CI evidence until that run exists.

## Cleanup helper

`cos_cleanup.go` lists objects and **incomplete multipart uploads** under one
run-scoped prefix. ListObjectsV2 alone cannot see an unfinished multipart, so
every invocation also lists multipart uploads; delete aborts them and fails if
any object or upload remains.

```bash
go run ./tests/e2e/attachment-cos/cos_cleanup.go \
  -prefix whalerein-e2e/attachment-cos/<run-id> -delete=false -multipart

go run ./tests/e2e/attachment-cos/cos_cleanup.go \
  -prefix whalerein-e2e/attachment-cos/<run-id> \
  -key whalerein-e2e/attachment-cos/<run-id>/<object-id> -delete=true

go run ./tests/e2e/attachment-cos/cos_cleanup.go \
  -prefix whalerein-e2e/attachment-cos/<run-id> -delete=true -multipart
```

The helper refuses an empty/non-run-scoped prefix or a key outside the prefix,
uses virtual-hosted addressing by default and refuses path style against a
`myqcloud.com` endpoint. `-force-path-style` (or `COS_FORCE_PATH_STYLE=1`) is
only for S3-compatible providers such as MinIO.

## Evidence produced

On success the script prints `E2E_RESULT=PASS` and `WORK_DIR=...`. On failure it
prints `E2E_RESULT=FAIL`, keeps the work directory and prints its path. Always
collect:

```text
$WORK_DIR/run/provenance.json     revision, dirty state, binary SHAs, deadline, threshold
$WORK_DIR/run/results.json        per-scenario PASS/SKIP/BLOCKED/DRILL/FAIL + reasons
$WORK_DIR/run/metrics-access-*.prom
$WORK_DIR/run/metrics-host-*.prom (when enabled)
$WORK_DIR/logs/host-*.log, access-*.log, dsh.log
```

`host.log` and `dsh.log` can contain runtime tokens/pairing material; keep the
work directory private and delete it after diagnosis.

## Verified runs

`--backend files` was executed with the command from the CI recipe above
(`--no-build`, fresh `WORK_DIR`, `--strict`) on 2026-12-02 (Asia/Shanghai). The
binaries came from the current working tree, and the run recorded the revision
and their SHA-256 digests in `run/provenance.json`.

```text
scenarios:  host_metrics, baseline, image, restart, devices, limits,
            presign (SKIP: s3 only), multipart (SKIP: s3 only),
            enospc, retention
result:     8 PASS, 2 SKIP, 0 FAIL, exit 0
assertions: Access reservation/ready-byte/plan deltas; Host cache hit/miss,
            verify and re-upload deltas; 32 MiB accepted; 33 MiB rejected with
            no row and no spool leak; device A and B get distinct objects and a
            third device gets 403; Host and Access restarts are cache hits;
            ENOSPC leaves no spool and recovers; retention sweep removes the
            object and re-materialization creates a new one.
```

The COS-only scenarios were not run in that check because no COS credentials
were available. `--self-test`, `--dry-run --backend files`, `actionlint` on the
changed workflow and `shellcheck -x -S warning` on the harness are clean. This
was a **macOS** run: the Linux job has not executed on GitHub yet, so it is not
Linux CI evidence, and the ENOSPC scenario above used the macOS `hdiutil` path
(the Linux job records `DRILL` instead; see the caveat above).

## Known dependencies (reported as BLOCKED, not hidden)

| Dependency | Scenario | State |
| --- | --- | --- |
| `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS` | `retention` | Implemented in current Host; `BLOCKED` when `--no-build` reuses a binary without it. |
| Device-scoped cache key | `devices` | Implemented in current Host; `BLOCKED` when an older Host reuses device A's object. |
| Host `/metrics` at `WHALEREIN_HUB_METRICS_ADDR` | `host_metrics` | Implemented; the files run asserts the cache hit/miss deltas. Without an endpoint the scenario records `SKIP`. |
| Stale-reservation sweep | `multipart` | Implemented via `upload_timeout`/`Recover`; COS-only and not yet exercised here without credentials. |
| Empty-media normalization | `image` | Implemented (Host maps empty to `application/octet-stream`); verified with the files backend. |

## Not automated here

- Real browser drag/drop and live model turns (E1). The harness uses the same
  DSH upload HTTP route; see the manual UI drill.
- AWS S3 and MinIO provider runs (E2). The same script accepts their endpoint
  and credentials; MinIO is documented in the drill page.
- Production ingress, TLS, multi-node owner paths and multi-node HA.
- Destructive provider policy changes (bucket lifecycle, IAM).

See [`docs/operations/attachment-drills.md`](../../../docs/operations/attachment-drills.md)
for manual drills (Access restart, DNS, partition, clock skew, ENOSPC,
S3-compatible providers) and
[`docs/operations/attachments.md`](../../../docs/operations/attachments.md)
for the deployment runbook, COS permissions and troubleshooting.
