#!/usr/bin/env bash
# shellcheck disable=SC2034  # globals are shared across sourced files
# Shared helpers for the WhaleRein attachment object E2E harness.
#
# This file is sourced by run.sh. It deliberately contains no scenario logic:
# provenance, bounded polling, race-checked ports, process-group lifecycle,
# Prometheus text parsing and COS credential scoping live here so every
# scenario uses the same rules.

# ---------------------------------------------------------------------------
# Logging and result accounting.
# ---------------------------------------------------------------------------
e2e_log() {
    printf '%s\n' "$*"
}

e2e_note() {
    printf 'NOTE %s\n' "$*"
}

die() {
    printf 'ERROR: %s\n' "$*" >&2
    exit 1
}

# Results are semicolon-free key/value records consumed by finalize_results.
declare -a E2E_RESULTS=()

record_result() {
    local name="$1" status="$2" reason="${3:-}"
    E2E_RESULTS+=("$name|$status|$reason")
    printf 'SCENARIO name=%s status=%s%s\n' "$name" "$status" \
        "$( [ -n "$reason" ] && printf ' reason=%s' "$reason" )"
}

# ---------------------------------------------------------------------------
# Time and bounded polling. No fixed sleep is used to synchronise with an
# asynchronous side effect: every wait polls a concrete condition until a
# deadline derived from E2E_TOTAL_TIMEOUT.
# ---------------------------------------------------------------------------
now_ms() {
    python3 -c 'import time; print(int(time.time()*1000))'
}

iso_now() {
    python3 -c 'import datetime; print(datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00","Z"))'
}

init_deadline() {
    E2E_START_MS=$(now_ms)
    E2E_START_ISO=$(iso_now)
    E2E_DEADLINE_MS=$((E2E_START_MS + E2E_TOTAL_TIMEOUT * 1000))
}

remaining_seconds() {
    local left=$(((E2E_DEADLINE_MS - $(now_ms)) / 1000))
    if [ "$left" -lt 0 ]; then
        left=0
    fi
    printf '%s' "$left"
}

check_deadline() {
    if [ "$(now_ms)" -ge "$E2E_DEADLINE_MS" ]; then
        die "total timeout of ${E2E_TOTAL_TIMEOUT}s expired during: ${1:-run}"
    fi
}

# wait_until <timeout-seconds> <description> <command...>
wait_until() {
    local timeout="$1" description="$2"
    shift 2
    local end=$(( $(now_ms) + timeout * 1000 ))
    while :; do
        if "$@"; then
            return 0
        fi
        check_deadline "$description"
        if [ "$(now_ms)" -ge "$end" ]; then
            return 1
        fi
        sleep 0.1
    done
}

# wait_until_epoch_ms <epoch-ms> <description>
# Time-based waits are only used for clock-defined deadlines (a presign TTL),
# never as a substitute for observing an asynchronous side effect.
wait_until_epoch_ms() {
    local target="$1" description="$2"
    while [ "$(now_ms)" -lt "$target" ]; do
        check_deadline "$description"
        sleep 0.1
    done
}

# Wait until a counter observed by a callback is unchanged for a quiet window.
# This proves "no new reservation happened" without a fixed sleep: the value is
# polled and only accepted after it has been stable for the whole window.
wait_stable_value() {
    local timeout="$1" quiet_ms="$2" description="$3"
    shift 3
    local end=$(( $(now_ms) + timeout * 1000 ))
    local last="" stable_since=0 value
    while :; do
        value=$("$@") || return 1
        local now
        now=$(now_ms)
        if [ "$value" = "$last" ]; then
            if [ $((now - stable_since)) -ge "$quiet_ms" ]; then
                return 0
            fi
        else
            last="$value"
            stable_since="$now"
        fi
        check_deadline "$description"
        if [ "$now" -ge "$end" ]; then
            return 1
        fi
        sleep 0.1
    done
}

# ---------------------------------------------------------------------------
# Files, digests and free space.
# ---------------------------------------------------------------------------
sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

free_bytes() {
    df -Pk "$1" 2>/dev/null | awk 'NR==2 {print $4 * 1024}'
}

require_min_free_disk() {
    local threshold="$1"
    local saw=0
    for path in "$WORK_DIR" "$REPO_ROOT" "${TMPDIR:-/tmp}"; do
        local bytes
        bytes=$(free_bytes "$path")
        [ -n "$bytes" ] || continue
        saw=1
        if [ "$bytes" -lt "$threshold" ]; then
            die "free disk below the configured threshold at $path: $bytes < $threshold bytes"
        fi
        e2e_log "DISK path=$path free_bytes=$bytes threshold_bytes=$threshold"
    done
    [ "$saw" = 1 ] || die "could not determine free disk space"
}

record_binary() {
    local name="$1" path="$2"
    [ -f "$path" ] || die "binary not found: $name=$path"
    [ -x "$path" ] || die "binary is not executable: $name=$path"
    local digest
    digest=$(sha256_file "$path")
    [ "${#digest}" = 64 ] || die "could not compute sha256 for $name"
    E2E_BINARIES+=("$name|$path|$digest")
}

assert_binaries_stable() {
    local entry name path expected actual
    if [ "${#E2E_BINARIES[@]}" -eq 0 ]; then
        return 0
    fi
    for entry in "${E2E_BINARIES[@]}"; do
        IFS='|' read -r name path expected <<<"$entry"
        actual=$(sha256_file "$path")
        if [ "$actual" != "$expected" ]; then
            die "binary changed during the run: $name ($path)"
        fi
    done
}

# ---------------------------------------------------------------------------
# Provenance: revision, dirty state, start time, timeout, binaries.
# ---------------------------------------------------------------------------
write_provenance() {
    local revision branch dirty status_text
    revision=$(git -C "$REPO_ROOT" rev-parse HEAD)
    case "$revision" in
        *[!0-9a-f]* | "") die "git HEAD is not a full hex revision: $revision" ;;
    esac
    [ "${#revision}" = 40 ] || die "git HEAD is not a 40-character revision: $revision"
    branch=$(git -C "$REPO_ROOT" rev-parse --abbrev-ref HEAD)
    status_text=$(git -C "$REPO_ROOT" status --porcelain)
    dirty=0
    [ -z "$status_text" ] || dirty=1
    if [ "$dirty" = 1 ] && [ "${WHALEREIN_E2E_REQUIRE_CLEAN:-0}" = 1 ]; then
        printf '%s\n' "$status_text" >&2
        die "working tree is dirty and WHALEREIN_E2E_REQUIRE_CLEAN=1"
    fi
    printf '%s\n' "$status_text" >"$RUN_DIR/git-status.txt"
    printf '%s\n' "$revision" >"$RUN_DIR/git-revision.txt"
    {
        printf 'revision=%s\n' "$revision"
        printf 'branch=%s\n' "$branch"
        printf 'dirty=%s\n' "$dirty"
        printf 'started_at=%s\n' "$E2E_START_ISO"
        printf 'total_timeout_seconds=%s\n' "$E2E_TOTAL_TIMEOUT"
        printf 'min_free_bytes=%s\n' "$E2E_MIN_FREE_BYTES"
        printf 'backend=%s\n' "$E2E_BACKEND"
        printf 'cos_prefix=%s\n' "$COS_PREFIX"
        printf 'dsh_version=%s\n' "$DSH_VERSION"
        printf 'dsh_expected=%s\n' "$DSH_EXPECTED_VERSION"
    } >"$RUN_DIR/provenance.env"
    python3 - "$RUN_DIR/provenance.env" "$RUN_DIR/provenance.json" ${E2E_BINARIES[@]+"${E2E_BINARIES[@]}"} <<'PY'
import json
import pathlib
import sys

env_path, json_path = sys.argv[1], sys.argv[2]
fields = {}
for line in pathlib.Path(env_path).read_text().splitlines():
    if "=" in line:
        key, value = line.split("=", 1)
        fields[key] = value
binaries = {}
for entry in sys.argv[3:]:
    name, path, digest = entry.split("|", 2)
    binaries[name] = {"path": path, "sha256": digest}
fields["binaries"] = binaries
pathlib.Path(json_path).write_text(json.dumps(fields, indent=2, sort_keys=True) + "\n")
PY
    if [ "${#E2E_BINARIES[@]}" -gt 0 ]; then
        for entry in "${E2E_BINARIES[@]}"; do
            IFS='|' read -r name path digest <<<"$entry"
            e2e_log "PROVENANCE binary=$name sha256=$digest path=$path"
        done
    fi
    e2e_log "PROVENANCE revision=$revision branch=$branch dirty=$dirty started_at=$E2E_START_ISO timeout_s=$E2E_TOTAL_TIMEOUT min_free_bytes=$E2E_MIN_FREE_BYTES"
}

# ---------------------------------------------------------------------------
# Ports. Allocation binds a port, records it, and releases it immediately
# before the owning process starts. A process that loses the race is detected
# and the caller retries with a freshly checked range (see start_checked).
# ---------------------------------------------------------------------------
pick_port() {
    python3 - <<'PY'
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

port_is_free() {
    local port="$1"
    python3 - "$port" <<'PY'
import socket
import sys
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
try:
    s.bind(("127.0.0.1", int(sys.argv[1])))
except OSError:
    raise SystemExit(1)
finally:
    s.close()
PY
}

allocate_ports() {
    local count="$1" name
    shift
    local -a chosen=()
    local attempts=0
    while [ "${#chosen[@]}" -lt "$count" ]; do
        attempts=$((attempts + 1))
        [ "$attempts" -le 200 ] || die "could not allocate $count distinct free ports"
        local candidate
        candidate=$(pick_port)
        local duplicate=0
        for name in ${chosen[@]+"${chosen[@]}"}; do
            [ "$candidate" = "$name" ] && duplicate=1
        done
        [ "$duplicate" = 0 ] || continue
        port_is_free "$candidate" || continue
        chosen+=("$candidate")
    done
    printf '%s\n' "${chosen[@]}"
}

assert_ports_free() {
    local port
    for port in "$@"; do
        port_is_free "$port" || die "selected port $port is already in use"
    done
}

# ---------------------------------------------------------------------------
# Process lifecycle: one process group per service. Cleanup signals the group,
# never only the recorded PID, so a Server/supervisor that forks children is
# also stopped.
# ---------------------------------------------------------------------------
STARTED_PID=""

start_group() {
    local log="$1"
    shift
    local pid
    if command -v setsid >/dev/null 2>&1; then
        setsid "$@" >>"$log" 2>&1 &
        pid=$!
    else
        # macOS has no setsid(1). Perl's setpgrp makes the child a process
        # group leader before exec, so the group id equals $pid.
        perl -e 'setpgrp(0, 0); exec @ARGV or die "exec failed: $!\n"' -- "$@" >>"$log" 2>&1 &
        pid=$!
    fi
    STARTED_PID=$pid
}

group_alive() {
    local pid="$1"
    [ -n "$pid" ] || return 1
    kill -0 -- "-$pid" 2>/dev/null
}

stop_group() {
    local pid="$1" name="$2"
    [ -n "$pid" ] || return 0
    if group_alive "$pid"; then
        kill -TERM -- "-$pid" 2>/dev/null || true
        local i=0
        while [ "$i" -lt 50 ] && group_alive "$pid"; do
            sleep 0.1
            i=$((i + 1))
        done
        if group_alive "$pid"; then
            kill -KILL -- "-$pid" 2>/dev/null || true
            i=0
            while [ "$i" -lt 50 ] && group_alive "$pid"; do
                sleep 0.1
                i=$((i + 1))
            done
        fi
    fi
    wait "$pid" 2>/dev/null || true
    if group_alive "$pid"; then
        printf 'ERROR: %s process group %s is still alive\n' "$name" "$pid" >&2
        return 1
    fi
    return 0
}

wait_http() {
    local url="$1" timeout="$2" description="$3"
    wait_until "$timeout" "$description" curl -fsS --max-time 2 -o /dev/null "$url"
}

wait_tcp() {
    local host="$1" port="$2" timeout="$3" description="$4"
    wait_until "$timeout" "$description" python3 - "$host" "$port" <<'PY'
import socket
import sys
try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), 0.2).close()
except OSError:
    raise SystemExit(1)
PY
}

wait_file_pattern() {
    local file="$1" pattern="$2" timeout="$3" description="$4"
    wait_until "$timeout" "$description" grep -q -- "$pattern" "$file"
}

# ---------------------------------------------------------------------------
# Prometheus text exposition helpers. Counters are always compared as relative
# deltas: no scenario asserts an absolute process-lifetime total.
# ---------------------------------------------------------------------------
metrics_fetch() {
    local url="$1" output="$2"
    curl -fsS --max-time 5 "$url" >"$output"
}

# metric_sum <file> <metric> [label=value ...]
# Prints the sum of matching samples, or NA when the family/label set is absent.
metric_sum() {
    local file="$1" metric="$2"
    shift 2
    python3 - "$file" "$metric" "$@" <<'PY'
import re
import sys

path, metric = sys.argv[1], sys.argv[2]
wanted = {}
for item in sys.argv[3:]:
    key, value = item.split("=", 1)
    wanted[key] = value
label_pattern = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:[^"\\]|\\.)*)"')
total = 0.0
family_seen = False
sample_seen = False
try:
    lines = open(path, errors="replace")
except FileNotFoundError:
    print("NA")
    raise SystemExit(0)
for line in lines:
    if not line:
        continue
    if line.startswith("# TYPE "):
        parts = line.split()
        if len(parts) >= 3 and parts[2] == metric:
            family_seen = True
        continue
    if line.startswith("#"):
        continue
    match = re.match(r"^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+(\S+)", line)
    if match is None or match.group(1) != metric:
        continue
    family_seen = True
    labels = dict(label_pattern.findall(match.group(2) or ""))
    if any(labels.get(key) != value for key, value in wanted.items()):
        continue
    try:
        total += float(match.group(3))
    except ValueError:
        continue
    sample_seen = True
# A known family with no matching label combination is zero, not absent. An
# unknown family is NA so callers can report a metrics-contract dependency.
if sample_seen or family_seen:
    print(int(total) if total.is_integer() else total)
else:
    print("NA")
PY
}

metric_family_present() {
    local file="$1" metric="$2"
    [ "$(metric_sum "$file" "$metric")" != "NA" ]
}

# metric_delta <before> <after> <metric> [label=value ...]
metric_delta() {
    local before="$1" after="$2" metric="$3"
    shift 3
    local a b
    a=$(metric_sum "$before" "$metric" "$@")
    b=$(metric_sum "$after" "$metric" "$@")
    if [ "$a" = "NA" ] || [ "$b" = "NA" ]; then
        printf 'NA\n'
        return 0
    fi
    python3 -c 'import sys; print(int(float(sys.argv[2])-float(sys.argv[1])))' "$a" "$b"
}

# Access CounterVec families are created lazily: a label combination that has
# never been observed is absent from the first scrape. Treat that as zero for
# Access-owned counters. Host metrics use metric_delta so an absent endpoint or
# family is still distinguishable from a zero counter.
access_metric_delta() {
    local before="$1" after="$2" metric="$3"
    shift 3
    local a b
    a=$(metric_sum "$before" "$metric" "$@")
    b=$(metric_sum "$after" "$metric" "$@")
    if [ "$a" = "NA" ]; then
        a=0
    fi
    if [ "$b" = "NA" ]; then
        b=0
    fi
    python3 -c 'import sys; print(int(float(sys.argv[2])-float(sys.argv[1])))' "$a" "$b"
}

require_delta() {
    local label="$1" actual="$2" minimum="$3" maximum="${4:-}"
    [ "$actual" != "NA" ] || die "metric delta is absent: $label"
    if [ "$actual" -lt "$minimum" ]; then
        die "metric delta too small: $label=$actual expected >=$minimum"
    fi
    if [ -n "$maximum" ] && [ "$actual" -gt "$maximum" ]; then
        die "metric delta too large: $label=$actual expected <=$maximum"
    fi
    e2e_log "METRIC_DELTA $label=$actual"
}

access_metrics_snapshot() {
    local tag="$1"
    metrics_fetch "http://127.0.0.1:$ACCESS_PORT/metrics" "$RUN_DIR/metrics-access-$tag.prom" ||
        die "could not read Access /metrics"
}

# Host metrics are optional until the Host exposes WHALEREIN_HUB_METRICS_ADDR.
# Names are documented in host-metrics-contract.md and can be overridden.
host_metrics_url() {
    local addr="${WHALEREIN_HUB_METRICS_ADDR:-}"
    [ -n "$addr" ] || return 1
    case "$addr" in
        http://* | https://*) printf '%s/metrics\n' "${addr%/}" ;;
        *) printf 'http://%s/metrics\n' "$addr" ;;
    esac
}

host_metrics_available() {
    local url
    url=$(host_metrics_url) || return 1
    curl -fsS --max-time 2 -o /dev/null "$url" 2>/dev/null
}

host_metrics_snapshot() {
    local tag="$1" url
    url=$(host_metrics_url) || return 1
    metrics_fetch "$url" "$RUN_DIR/metrics-host-$tag.prom"
}

# host_metric_name <semantic> prints the configured metric name.
host_metric_name() {
    case "$1" in
        cache_hit) printf '%s' "${HOST_METRIC_CACHE_HIT:-whalerein_hub_attachment_cache_hits_total}" ;;
        cache_miss) printf '%s' "${HOST_METRIC_CACHE_MISS:-whalerein_hub_attachment_cache_misses_total}" ;;
        verify_found) printf '%s' "${HOST_METRIC_VERIFY_FOUND:-whalerein_hub_attachment_verify_total}" ;;
        verify_missing) printf '%s' "${HOST_METRIC_VERIFY_MISSING:-whalerein_hub_attachment_verify_total}" ;;
        reupload) printf '%s' "${HOST_METRIC_REUPLOAD:-whalerein_hub_attachment_reuploads_total}" ;;
        upload_failure) printf '%s' "${HOST_METRIC_UPLOAD_FAILURE:-whalerein_hub_attachment_upload_failures_total}" ;;
        flights) printf '%s' "${HOST_METRIC_FLIGHTS:-whalerein_hub_attachment_flights}" ;;
        *) die "unknown host metric semantic: $1" ;;
    esac
}

host_metric_delta() {
    local before="$1" after="$2" semantic="$3"
    case "$semantic" in
        verify_found) metric_delta "$before" "$after" "$(host_metric_name "$semantic")" 'result=found' ;;
        verify_missing) metric_delta "$before" "$after" "$(host_metric_name "$semantic")" 'result=missing' ;;
        *) metric_delta "$before" "$after" "$(host_metric_name "$semantic")" ;;
    esac
}

# ---------------------------------------------------------------------------
# COS credential scoping. Credentials stay in this process's inherited
# environment and are handed only to the processes that need them: Access
# (which expands ${WHALEREIN_S3_*}) and the cleanup helper. They are never
# exported globally, so DSH, the Host, the CLI and Mosquitto do not inherit
# cloud credentials.
# ---------------------------------------------------------------------------
cos_env() {
    printf 'COS_BUCKET=%s\n' "$COS_BUCKET"
    printf 'COS_REGION=%s\n' "$COS_REGION"
    printf 'COS_ENDPOINT=%s\n' "$COS_ENDPOINT"
}

run_cos_cleanup() {
    [ -x "${COS_CLEANUP_BIN:-}" ] || die "COS cleanup helper is not built"
    local extra=()
    if [ "${E2E_S3_FORCE_PATH_STYLE:-0}" = 1 ]; then
        extra+=(-force-path-style)
    fi
    # Bash 3.2 (macOS) treats an empty array as unset under `set -u`; only
    # expand the optional flag when it exists.
    if [ "${#extra[@]}" -gt 0 ]; then
        env \
            COS_SECRET_ID="${E2E_COS_SECRET_ID:-}" \
            COS_SECRET_KEY="${E2E_COS_SECRET_KEY:-}" \
            COS_SESSION_TOKEN="${E2E_COS_SESSION_TOKEN:-}" \
            COS_BUCKET="$COS_BUCKET" \
            COS_REGION="$COS_REGION" \
            COS_ENDPOINT="$COS_ENDPOINT" \
            "$COS_CLEANUP_BIN" "${extra[@]}" "$@"
    else
        env \
            COS_SECRET_ID="${E2E_COS_SECRET_ID:-}" \
            COS_SECRET_KEY="${E2E_COS_SECRET_KEY:-}" \
            COS_SESSION_TOKEN="${E2E_COS_SESSION_TOKEN:-}" \
            COS_BUCKET="$COS_BUCKET" \
            COS_REGION="$COS_REGION" \
            COS_ENDPOINT="$COS_ENDPOINT" \
            "$COS_CLEANUP_BIN" "$@"
    fi
}

# ---------------------------------------------------------------------------
# Access SQLite helpers (read-only). The harness never mutates Access state.
# ---------------------------------------------------------------------------
access_sql() {
    python3 - "$WORK_DIR/data/access.db" "$1" <<'PY'
import sqlite3
import sys
connection = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
row = connection.execute(sys.argv[2]).fetchone()
if row is None:
    print("")
else:
    print("\t".join("" if value is None else str(value) for value in row))
PY
}

host_cache_count() {
    python3 - "$WORK_DIR/hoststate/host/hub.sqlite3" <<'PY'
import pathlib
import sqlite3
import sys

path = pathlib.Path(sys.argv[1])
if not path.exists():
    print(0)
    raise SystemExit(0)
connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
try:
    print(connection.execute("SELECT count(*) FROM attachment_objects").fetchone()[0])
except sqlite3.Error:
    print(0)
PY
}

spool_leaks() {
    local root="$1"
    [ -d "$root" ] || {
        printf '0\n'
        return 0
    }
    find "$root" -maxdepth 1 -name 'whalerein-attachment-*' -type f | wc -l | tr -d ' '
}

# ---------------------------------------------------------------------------
# Cleanup watchdog and final summary.
# ---------------------------------------------------------------------------
start_watchdog() {
    (
        sleep "$E2E_TOTAL_TIMEOUT"
        printf 'watchdog fired after %ss\n' "$E2E_TOTAL_TIMEOUT" >"$RUN_DIR/watchdog-fired"
        kill -TERM "$E2E_MAIN_PID" 2>/dev/null || true
    ) &
    E2E_WATCHDOG_PID=$!
}

stop_watchdog() {
    if [ -n "${E2E_WATCHDOG_PID:-}" ]; then
        kill -TERM "$E2E_WATCHDOG_PID" 2>/dev/null || true
        wait "$E2E_WATCHDOG_PID" 2>/dev/null || true
        E2E_WATCHDOG_PID=""
    fi
}

finalize_results() {
    local exit_code="${1:-0}"
    python3 - "$RUN_DIR/results.json" "$RUN_DIR/provenance.json" "$exit_code" ${E2E_RESULTS[@]+"${E2E_RESULTS[@]}"} <<'PY'
import json
import pathlib
import sys

out, provenance_path, exit_code = sys.argv[1], sys.argv[2], int(sys.argv[3])
scenarios = []
for record in sys.argv[4:]:
    name, status, reason = (record.split("|", 2) + ["", ""])[:3]
    scenarios.append({"name": name, "status": status, "reason": reason})
payload = {
    "result": "PASS" if exit_code == 0 else "FAIL",
    "exit_code": exit_code,
}
try:
    payload["provenance"] = json.loads(pathlib.Path(provenance_path).read_text())
except FileNotFoundError:
    payload["provenance"] = {}
payload["scenarios"] = scenarios
pathlib.Path(out).write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n")
counts = {}
for item in scenarios:
    counts[item["status"]] = counts.get(item["status"], 0) + 1
print("SUMMARY " + " ".join(f"{key}={counts[key]}" for key in sorted(counts)))
for item in scenarios:
    suffix = f" reason={item['reason']}" if item["reason"] else ""
    print(f"RESULT {item['name']}={item['status']}{suffix}")
PY
}
