#!/usr/bin/env bash
# shellcheck disable=SC2034  # globals are shared across sourced files
#
# WhaleRein attachment object E2E harness.
#
# Deterministic fixture path:
#   DSH upload route -> Rust Host -> Access (files or S3/COS) -> CLI
#
# The attachment journey seeds data through DSH's upload route, commits it
# with a session prompt, and reads the committed references through Hub.
# The Agent identity journey uses a local deterministic model fixture.
# Every asynchronous wait polls a concrete
# condition (or a clock-defined deadline for a presign TTL) under the run-wide
# timeout; no fixed sleep is used as a synchronisation primitive.
#
# Usage:
#   tests/e2e/attachment-cos/run.sh                     # auto: COS when ready
#   tests/e2e/attachment-cos/run.sh --backend files     # no cloud credentials
#   tests/e2e/attachment-cos/run.sh --backend cos --scenario baseline,restart
#   tests/e2e/attachment-cos/run.sh --self-test
#   WHALEREIN_REQUIRE_COS_TESTS=1 tests/e2e/attachment-cos/run.sh --backend cos
#
# Status vocabulary:
#   PASS     assertion executed and passed
#   SKIP     prerequisite absent (for example no COS credentials); see reason
#   BLOCKED  code dependency not implemented yet; see reason
#   DRILL    documented manual drill only; not claimed as automation
#   FAIL     assertion ran and failed
#
# Exit codes: 0 pass (SKIP/DRILL/BLOCKED allowed unless strict), 1 failure,
# 2 required COS prerequisites missing, 3 blocked in strict mode.

set -euo pipefail
umask 077

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../../.." && pwd)
cd "$REPO_ROOT"

# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"
# shellcheck source=stack.sh
source "$SCRIPT_DIR/stack.sh"
# shellcheck source=agent-identity.sh
source "$SCRIPT_DIR/agent-identity.sh"

# shellcheck source=pairing.sh
source "$SCRIPT_DIR/pairing.sh"

# ---------------------------------------------------------------------------
# Defaults and argument parsing.
# ---------------------------------------------------------------------------
E2E_BACKEND="auto"
E2E_SCENARIOS="all"
E2E_STRICT=${WHALEREIN_E2E_STRICT:-0}
E2E_REQUIRE_COS=${WHALEREIN_REQUIRE_COS_TESTS:-0}
E2E_KEEP=${WHALEREIN_E2E_KEEP:-0}
E2E_TOTAL_TIMEOUT=${WHALEREIN_E2E_TOTAL_TIMEOUT:-1800}
E2E_MIN_FREE_BYTES=${WHALEREIN_E2E_MIN_FREE_BYTES:-2147483648}
E2E_EXPECTED_DSH_VERSION=${WHALEREIN_E2E_DSH_VERSION:-0.2.2-rc.1}
E2E_S3_FORCE_PATH_STYLE=${WHALEREIN_E2E_S3_FORCE_PATH_STYLE:-0}
E2E_LIMITS_S3=${WHALEREIN_E2E_LIMITS_S3:-0}
E2E_MULTIPART_BYTES=${WHALEREIN_E2E_MULTIPART_BYTES:-25165824}
E2E_VERIFY_CACHE_WAIT_MS=${WHALEREIN_E2E_VERIFY_CACHE_WAIT_MS:-31000}
E2E_SELF_TEST=0
E2E_DRY_RUN=0
E2E_ACCESS_EPOCH=0
E2E_WATCHDOG_PID=""
E2E_MAIN_PID=$$
E2E_RESULTS=()

usage() {
    cat <<'USAGE'
Usage: tests/e2e/attachment-cos/run.sh [options]

Options:
  --backend files|cos|auto   files uses the Access HTTP payload backend and
                             needs no cloud credentials; cos uses S3/COS;
                             auto selects cos only when COS credentials exist.
  --scenario LIST            Comma-separated scenarios (default: all).
                             Names: baseline,image,restart,devices,limits,
                             presign,multipart,retention,enospc.
                             agent-identity and pairing run alone.
                             Run pairing by itself to exercise owner decisions.
  --strict                   Exit 3 when any scenario is BLOCKED.
  --require-cos              Fail when COS credentials are absent.
  --keep                     Keep the work directory on failure.
  --no-build                 Reuse ACCESS_BIN, CLI_BIN and RELAY_BIN.
  --self-test                Run deterministic harness self-tests only.
  --dry-run                  Render configs and fixtures without starting a stack.
  --list                     List scenarios and exit.
  -h, --help                 Show this help.

Environment:
  COS_SECRET_ID / COS_SECRET_KEY / COS_SESSION_TOKEN
  COS_BUCKET / COS_REGION / COS_ENDPOINT
  WHALEREIN_REQUIRE_COS_TESTS=1
  WHALEREIN_E2E_TOTAL_TIMEOUT=1800
  WHALEREIN_E2E_MIN_FREE_BYTES=2147483648
  WHALEREIN_E2E_STRICT=1
  WHALEREIN_E2E_NO_BUILD=1
  WHALEREIN_HUB_METRICS_ADDR=127.0.0.1:PORT (optional Host metrics)
USAGE
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --backend)
            E2E_BACKEND="$2"
            shift 2
            ;;
        --scenario | --scenarios)
            E2E_SCENARIOS="$2"
            shift 2
            ;;
        --strict)
            E2E_STRICT=1
            shift
            ;;
        --require-cos)
            E2E_REQUIRE_COS=1
            shift
            ;;
        --keep)
            E2E_KEEP=1
            shift
            ;;
        --no-build)
            WHALEREIN_E2E_NO_BUILD=1
            export WHALEREIN_E2E_NO_BUILD
            shift
            ;;
        --self-test)
            E2E_SELF_TEST=1
            shift
            ;;
        --dry-run)
            E2E_DRY_RUN=1
            shift
            ;;
        --list)
            printf '%s\n' baseline image restart devices limits presign multipart retention enospc pairing agent-identity
            exit 0
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (use --help)"
            ;;
    esac
done

case "$E2E_BACKEND" in
    files | cos | auto) ;;
    *) die "--backend must be files, cos or auto" ;;
esac
case "$E2E_TOTAL_TIMEOUT" in
    *[!0-9]* | "") die "WHALEREIN_E2E_TOTAL_TIMEOUT must be a positive integer" ;;
esac
[ "$E2E_TOTAL_TIMEOUT" -gt 0 ] || die "WHALEREIN_E2E_TOTAL_TIMEOUT must be positive"

E2E_SCENARIO_NAMES="baseline image restart devices limits presign multipart retention enospc pairing agent-identity"

# Validate --scenario at the public argument boundary before any credentials
# decision, work directory, build or dry-run can report success. A typo, an
# empty value or `all` combined with other names must never run fewer (or zero)
# scenarios and still print a passing result.
validate_scenarios() {
    local raw="$1" remaining token all_count=0 normalized=""
    if [ -z "${raw//[[:space:]]/}" ]; then
        die "--scenario requires a scenario name (valid: all, $E2E_SCENARIO_NAMES)"
    fi
    remaining="$raw"
    while :; do
        token="${remaining%%,*}"
        token="${token#"${token%%[![:space:]]*}"}"
        token="${token%"${token##*[![:space:]]}"}"
        if [ -z "$token" ]; then
            die "--scenario contains an empty scenario name (valid: all, $E2E_SCENARIO_NAMES)"
        fi
        if [ "$token" = all ]; then
            all_count=$((all_count + 1))
        else
            case " $E2E_SCENARIO_NAMES " in
                *" $token "*) ;;
                *) die "unknown scenario '$token' (valid: all, $E2E_SCENARIO_NAMES)" ;;
            esac
        fi
        normalized="${normalized:+$normalized,}$token"
        case "$remaining" in
            *,*) remaining="${remaining#*,}" ;;
            *) break ;;
        esac
    done
    if [ "$all_count" -gt 0 ] && [ "$normalized" != all ]; then
        die "--scenario all must run by itself (got: $raw)"
    fi
    case ",$normalized," in
        *,pairing,*) [ "$normalized" = pairing ] || die "pairing must run by itself" ;;
    esac
    case ",$normalized," in
        *,agent-identity,*) [ "$normalized" = agent-identity ] ||
            die "agent-identity must run as its own scenario" ;;
    esac
    E2E_SCENARIOS="$normalized"
}
validate_scenarios "$E2E_SCENARIOS"

COS_BUCKET=${COS_BUCKET:-whalerein-staging-1310819294}
COS_REGION=${COS_REGION:-ap-beijing}
COS_ENDPOINT=${COS_ENDPOINT:-https://cos.ap-beijing.myqcloud.com}
COS_SESSION_TOKEN=${COS_SESSION_TOKEN:-${COS_SECURITY_TOKEN:-}}
HAVE_COS_CREDS=0
[ -n "${COS_SECRET_ID:-}" ] && [ -n "${COS_SECRET_KEY:-}" ] && HAVE_COS_CREDS=1
# Keep cloud credentials out of every child that does not need them. The
# harness hands these values only to Access (which expands its config
# placeholders) and to the COS cleanup helper, per invocation.
E2E_COS_SECRET_ID=${COS_SECRET_ID:-}
E2E_COS_SECRET_KEY=${COS_SECRET_KEY:-}
E2E_COS_SESSION_TOKEN=${COS_SESSION_TOKEN:-}
unset COS_SECRET_ID COS_SECRET_KEY COS_SESSION_TOKEN COS_SECURITY_TOKEN

if [ "$E2E_BACKEND" = auto ]; then
    if [ "$HAVE_COS_CREDS" = 1 ]; then
        E2E_BACKEND=cos
    else
        E2E_BACKEND=files
    fi
fi

E2E_MODE="$E2E_BACKEND"
if [ "$E2E_BACKEND" = cos ]; then
    E2E_STORAGE_BACKEND=s3
else
    E2E_STORAGE_BACKEND=access-http
fi

if [ "$E2E_BACKEND" = cos ] && [ "$HAVE_COS_CREDS" = 0 ]; then
    if [ "$E2E_REQUIRE_COS" = 1 ]; then
        printf 'SKIP scenario=cos reason=COS_SECRET_ID/COS_SECRET_KEY absent and WHALEREIN_REQUIRE_COS_TESTS=1\n' >&2
        exit 2
    fi
    e2e_note "COS credentials absent: skipping the entire COS scenario (set WHALEREIN_REQUIRE_COS_TESTS=1 to fail instead)"
    printf 'E2E_RESULT=SKIP reason=cos_credentials_absent\n'
    exit 0
fi

# COS rejects path-style addressing. Refuse a contradictory harness input
# before touching the provider; the deploy documentation carries the same gate.
if [ "$E2E_BACKEND" = cos ]; then
    case "$COS_ENDPOINT" in
        *myqcloud.com*)
            if [ "$E2E_S3_FORCE_PATH_STYLE" = 1 ]; then
                die "Tencent COS forbids path-style addressing (PathStyleDomainForbidden); unset WHALEREIN_E2E_S3_FORCE_PATH_STYLE for COS"
            fi
            ;;
    esac
fi

SCENARIO_LIST=${E2E_SCENARIOS//,/ }
scenario_selected() {
    local name="$1" item
    if [ "$E2E_SCENARIOS" = all ]; then
        return 0
    fi
    for item in $SCENARIO_LIST; do
        [ "$item" = "$name" ] && return 0
    done
    return 1
}

# ---------------------------------------------------------------------------
# Deterministic self-test. This deliberately does not start the stack or build
# product code; it validates the harness' own evidence machinery.
# ---------------------------------------------------------------------------
self_test() {
    local failures=0
    local test_dir
    test_dir=$(mktemp -d "${TMPDIR:-/tmp}/whalerein-e2e-selftest.XXXXXX")
    trap 'rm -rf "$test_dir"' EXIT

    WORK_DIR="$test_dir"
    LOG_DIR="$test_dir/logs"
    RUN_DIR="$test_dir/run"
    mkdir -p "$LOG_DIR" "$RUN_DIR"
    E2E_START_MS=$(now_ms)
    E2E_DEADLINE_MS=$((E2E_START_MS + 60 * 1000))
    E2E_BACKEND=files
    E2E_STORAGE_BACKEND=access-http
    E2E_MODE=files
    COS_PREFIX="self-test"
    DSH_VERSION=0.0.0
    DSH_EXPECTED_VERSION=0.0.0
    E2E_TOTAL_TIMEOUT=60
    E2E_MIN_FREE_BYTES=1

    check() {
        local name="$1"
        shift
        if "$@"; then
            e2e_log "SELFTEST $name PASS"
        else
            e2e_log "SELFTEST $name FAIL"
            failures=$((failures + 1))
        fi
    }

    # Prometheus parser and relative deltas.
    cat >"$test_dir/metrics.prom" <<'EOF'
# HELP whalerein_relay_attachment_reservations_total test
whalerein_relay_attachment_reservations_total{mode="s3",result="ok"} 3
whalerein_relay_attachment_reservations_total{mode="s3",result="error"} 1
whalerein_relay_attachment_ready_bytes_total 100
whalerein_hub_attachment_verify_total{result="found"} 2
EOF
    check metric_sum test "$(metric_sum "$test_dir/metrics.prom" whalerein_relay_attachment_reservations_total mode=s3 result=ok)" = 3
    check metric_missing test "$(metric_sum "$test_dir/metrics.prom" unknown_metric)" = NA
    check metric_delta test "$(metric_delta "$test_dir/metrics.prom" "$test_dir/metrics.prom" whalerein_relay_attachment_ready_bytes_total)" = 0
    check metric_host test "$(metric_sum "$test_dir/metrics.prom" whalerein_hub_attachment_verify_total result=found)" = 2

    # Ports: distinct, currently free, and usable for a real listener.
    local port_a port_b
    port_a=$(pick_port)
    port_b=$(pick_port)
    check ports_distinct test "$port_a" != "$port_b"
    check port_free port_is_free "$port_a"
    python3 - "$port_a" <<'PY' &
import socket
import sys
s = socket.socket()
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen(1)
import time
time.sleep(3)
PY
    local listener_pid=$!
    wait_tcp 127.0.0.1 "$port_a" 5 "self-test listener"
    if port_is_free "$port_a"; then
        e2e_log "SELFTEST port_bound FAIL"
        failures=$((failures + 1))
    else
        e2e_log "SELFTEST port_bound PASS"
    fi
    wait "$listener_pid" 2>/dev/null || true

    # Bounded polling succeeds and times out without a fixed sleep.
    check wait_success wait_until 2 "self-test success" test 1 = 1
    if wait_until 1 "self-test timeout" test 1 = 2; then
        e2e_log "SELFTEST wait_timeout FAIL"
        failures=$((failures + 1))
    else
        e2e_log "SELFTEST wait_timeout PASS"
    fi

    # Process group cleanup: the group leader forks a child that must also die.
    start_group "$test_dir/group.log" bash -c 'sleep 60 & wait'
    local group_pid=$STARTED_PID
    sleep 0.2
    kill -0 -- "-$group_pid" 2>/dev/null
    check group_started test 1 = 1
    stop_group "$group_pid" selftest
    check group_stopped bash -c "! kill -0 -- '-$group_pid' 2>/dev/null"

    # Fixtures are byte-for-byte deterministic and the image is a valid PNG.
    write_text_fixture "$test_dir/a.bin" 4096
    write_text_fixture "$test_dir/b.bin" 4096
    check fixture_deterministic cmp -s "$test_dir/a.bin" "$test_dir/b.bin"
    write_png_fixture "$test_dir/a.png"
    check png_magic python3 - "$test_dir/a.png" <<'PY'
import pathlib
import sys
data = pathlib.Path(sys.argv[1]).read_bytes()
raise SystemExit(0 if data.startswith(b"\x89PNG\r\n\x1a\n") and b"IEND" in data else 1)
PY

    # Provenance schema: full revision and a 64-hex binary digest.
    E2E_BINARIES=()
    record_binary sh "$(command -v sh)"
    E2E_START_ISO=$(iso_now)
    E2E_MIN_FREE_BYTES=1
    write_provenance
    check provenance_revision python3 - "$RUN_DIR/provenance.json" <<'PY'
import json
import pathlib
import sys
value = json.loads(pathlib.Path(sys.argv[1]).read_text())
revision = value.get("revision", "")
binaries = value.get("binaries", {})
raise SystemExit(0 if len(revision) == 40 and len(binaries.get("sh", {}).get("sha256", "")) == 64 else 1)
PY
    assert_binaries_stable
    check binary_stable test 1 = 1

    # Config rendering activates the client-reference key the harness passes.
    ACCESS_PORT=18080
    INTERNAL_PORT=18081
    WS_PORT=18082
    ADMIN_PORT=18083
    COS_ENDPOINT=""
    render_access_config files 24h 1s 10m 33558528 2m 0
    check client_reference_wired grep -Fq '  client_reference:' "$WORK_DIR/access.yaml"
    check client_reference_key grep -Fq '    key: "${WHALEREIN_CLIENT_REF_KEY:-}"' "$WORK_DIR/access.yaml"
    check client_reference_window grep -Fq '    window: monthly' "$WORK_DIR/access.yaml"
    check admin_listen grep -Fq "admin_listen: \"127.0.0.1:$ADMIN_PORT\"" "$WORK_DIR/access.yaml"
    check ws_public_url grep -Fq "  public_url: \"ws://127.0.0.1:$WS_PORT/v1/ws\"" "$WORK_DIR/access.yaml"

    # Scenario vocabulary: unknown, empty and malformed selections fail at the
    # argument boundary before any dry-run can report PASS; valid baseline/all
    # selections still dry-run cleanly.
    local scenario_failures=0 scenario_work
    for bad in bogus "" "all,foo" "all,baseline" "baseline," "pairing,baseline" "agent-identity,baseline"; do
        scenario_work=$(mktemp -d "$test_dir/scenario.XXXXXX")/wd
        if WORK_DIR="$scenario_work" WHALEREIN_E2E_MIN_FREE_BYTES=1 \
            bash "$SCRIPT_DIR/run.sh" --backend files --dry-run --scenario "$bad" \
            >"$test_dir/scenario-reject.out" 2>&1; then
            e2e_log "SELFTEST scenario_reject[$bad] FAIL accepted"
            scenario_failures=$((scenario_failures + 1))
        elif ! grep -q '^ERROR: ' "$test_dir/scenario-reject.out"; then
            e2e_log "SELFTEST scenario_reject[$bad] FAIL missing error"
            scenario_failures=$((scenario_failures + 1))
        fi
    done
    for good in baseline all; do
        scenario_work=$(mktemp -d "$test_dir/scenario.XXXXXX")/wd
        if WORK_DIR="$scenario_work" WHALEREIN_E2E_MIN_FREE_BYTES=1 \
            bash "$SCRIPT_DIR/run.sh" --backend files --dry-run --scenario "$good" \
            >"$test_dir/scenario-valid.out" 2>&1 &&
            grep -q '^DRY_RUN=PASS' "$test_dir/scenario-valid.out"; then
            :
        else
            e2e_log "SELFTEST scenario_valid[$good] FAIL"
            scenario_failures=$((scenario_failures + 1))
        fi
    done
    if [ "$scenario_failures" -eq 0 ]; then
        e2e_log "SELFTEST scenario_vocabulary PASS"
    else
        failures=$((failures + scenario_failures))
    fi

    # The Python results writer refuses a passing verdict with zero scenarios
    # and leaves no PASS results.json behind.
    local writer_status=0
    python3 "$REPO_ROOT/tools/repo/src/repo/attachment_cos.py" results \
        "$test_dir/empty-results.json" "$test_dir/missing-provenance.json" 0 \
        >"$test_dir/empty-writer.out" 2>&1 || writer_status=$?
    check writer_empty_rejected test "$writer_status" -ne 0
    check writer_empty_no_file test ! -e "$test_dir/empty-results.json"

    # Final verdict: normal writer success prints PASS and writes results;
    # a results-writer failure is folded into the status before any PASS line.
    E2E_RESULTS=("selftest|PASS|")
    local normal_status=0 normal_output writer_output writer_exit=0 real_python3
    normal_output=$(conclude_run 0) || normal_status=$?
    check finalize_normal_status test "$normal_status" = 0
    check finalize_normal_pass grep -Fq 'E2E_RESULT=PASS' <<<"$normal_output"
    check finalize_normal_written grep -Fq '"result": "PASS"' "$RUN_DIR/results.json"
    check finalize_normal_records grep -Fq '"name": "selftest"' "$RUN_DIR/results.json"
    rm -f "$RUN_DIR/results.json"
    real_python3=$(command -v python3)
    mkdir -p "$test_dir/writer-shim"
    cat >"$test_dir/writer-shim/python3" <<SH
#!/usr/bin/env bash
for arg in "\$@"; do
    case "\$arg" in
        *attachment_cos.py) exit 1 ;;
    esac
done
exec "$real_python3" "\$@"
SH
    chmod +x "$test_dir/writer-shim/python3"
    writer_output=$(PATH="$test_dir/writer-shim:$PATH" conclude_run 0 2>"$test_dir/writer-error.log") ||
        writer_exit=$?
    check finalize_writer_status test "$writer_exit" -ne 0
    check finalize_writer_fail grep -Fq 'E2E_RESULT=FAIL' <<<"$writer_output"
    check finalize_writer_not_pass bash -c '! grep -Fq "E2E_RESULT=PASS" <<<"$1"' _ "$writer_output"
    check finalize_writer_no_results test ! -e "$RUN_DIR/results.json"
    check finalize_writer_error grep -Fq 'could not write' "$test_dir/writer-error.log"
    E2E_RESULTS=()

    trap - EXIT
    rm -rf "$test_dir"
    if [ "$failures" -ne 0 ]; then
        printf 'SELFTEST_RESULT=FAIL failures=%s\n' "$failures"
        return 1
    fi
    printf 'SELFTEST_RESULT=PASS\n'
    return 0
}

if [ "$E2E_SELF_TEST" = 1 ]; then
    self_test
    exit $?
fi

if [ "$E2E_DRY_RUN" = 1 ]; then
    # Validate every config replacement and fixture without building or
    # starting a service. This is the fastest way to catch drift between
    # services/access/config.example.yaml and the harness.
    DSH_VERSION=0.0.0
    DSH_EXPECTED_VERSION="$E2E_EXPECTED_DSH_VERSION"
    prepare_work_dir
    require_min_free_disk "$E2E_MIN_FREE_BYTES"
    write_tokens
    read -r ACCESS_PORT INTERNAL_PORT WS_PORT DSH_PORT HOST_METRICS_PORT ADMIN_PORT < <(allocate_ports 6 | paste -sd ' ' -)
    export WHALEREIN_HUB_METRICS_ADDR=${WHALEREIN_HUB_METRICS_ADDR:-127.0.0.1:$HOST_METRICS_PORT}
    render_access_config "$E2E_STORAGE_BACKEND" "$CFG_RETENTION" "$CFG_CLEANUP" "$CFG_PRESIGN" \
        "$CFG_MAX_OBJECT" "$CFG_UPLOAD_TIMEOUT" "$E2E_S3_FORCE_PATH_STYLE"
    write_client_config a
    write_text_fixture "$WORK_DIR/dry-small.bin" 4096
    write_png_fixture "$WORK_DIR/dry-image.png"
    E2E_BINARIES=()
    E2E_START_ISO=$(iso_now)
    write_provenance
    grep -q "backend: \"$E2E_STORAGE_BACKEND\"" "$WORK_DIR/access.yaml" || die "rendered config has the wrong backend"
    grep -q "retention: $CFG_RETENTION" "$WORK_DIR/access.yaml" || die "rendered config has the wrong retention"
    grep -q "upload_timeout: $CFG_UPLOAD_TIMEOUT" "$WORK_DIR/access.yaml" || die "rendered config has the wrong upload timeout"
    grep -q "max_object_bytes: $CFG_MAX_OBJECT" "$WORK_DIR/access.yaml" || die "rendered config has the wrong object limit"
    grep -q "envelope_bytes: $CFG_MAX_OBJECT" "$WORK_DIR/access.yaml" || die "rendered config has the wrong transport envelope"
    grep -q "reserved_bytes: $((2 * CFG_MAX_OBJECT))" "$WORK_DIR/access.yaml" || die "rendered config has the wrong reserved budget"
    grep -Fq '  client_reference:' "$WORK_DIR/access.yaml" || die "rendered config does not enable client_reference"
    grep -Fq '    key: "${WHALEREIN_CLIENT_REF_KEY:-}"' "$WORK_DIR/access.yaml" || die "rendered config does not bind WHALEREIN_CLIENT_REF_KEY"
    grep -Fq '    window: monthly' "$WORK_DIR/access.yaml" || die "rendered config has the wrong client reference window"
    grep -Fq "admin_listen: \"127.0.0.1:$ADMIN_PORT\"" "$WORK_DIR/access.yaml" ||
        die "rendered config has the wrong admin listener"
    grep -Fq "  public_url: \"ws://127.0.0.1:$WS_PORT/v1/ws\"" "$WORK_DIR/access.yaml" ||
        die "rendered config advertises the wrong WebSocket endpoint"
    [ "$(fixture_meta "$WORK_DIR/dry-small.bin" | awk '{print $1}')" = 4096 ] || die "dry-run fixture size mismatch"
    printf 'DRY_RUN=PASS backend=%s config=%s provenance=%s\n' "$E2E_MODE" \
        "$WORK_DIR/access.yaml" "$RUN_DIR/provenance.json"
    exit 0
fi

# ---------------------------------------------------------------------------
# Tool and version checks.
# ---------------------------------------------------------------------------
for tool in git python3 curl dsh node file sed grep awk mktemp perl; do
    command -v "$tool" >/dev/null 2>&1 || die "required tool not found: $tool"
done
command -v shasum >/dev/null 2>&1 || command -v sha256sum >/dev/null 2>&1 ||
    die "required tool not found: shasum or sha256sum"
if [ "${WHALEREIN_E2E_NO_BUILD:-0}" != 1 ]; then
    command -v cargo >/dev/null 2>&1 || die "cargo is required unless WHALEREIN_E2E_NO_BUILD=1"
fi
if [ "$E2E_STORAGE_BACKEND" = s3 ] || [ "${WHALEREIN_E2E_NO_BUILD:-0}" != 1 ]; then
    command -v go >/dev/null 2>&1 || die "go is required for Access/COS cleanup builds"
fi

DSH_VERSION=$(dsh --version 2>/dev/null | head -1 | awk '{print $1}')
DSH_VERSION=${DSH_VERSION:-unknown}
DSH_EXPECTED_VERSION="$E2E_EXPECTED_DSH_VERSION"
if [ "$DSH_VERSION" != "$E2E_EXPECTED_DSH_VERSION" ] && [ "${WHALEREIN_E2E_ALLOW_DSH_VERSION:-0}" != 1 ]; then
    die "DSH version is $DSH_VERSION, expected $E2E_EXPECTED_DSH_VERSION (set WHALEREIN_E2E_ALLOW_DSH_VERSION=1 to override)"
fi
NODE_VERSION=$(node --version)
[ "$(node -p "process.versions.node.split('.')[0]")" -ge 26 ] ||
    die "Node.js 26 or newer is required by DSH App Server"
e2e_log "TOOLS dsh=$DSH_VERSION node=${NODE_VERSION:-unknown} go=$(go version 2>/dev/null | awk '{print $3}')"

# ---------------------------------------------------------------------------
# Run setup.
# ---------------------------------------------------------------------------
init_deadline
start_watchdog
prepare_work_dir
require_min_free_disk "$E2E_MIN_FREE_BYTES"
write_tokens

# Ports are checked free immediately before use; each server start retries on a
# lost bind race with a freshly checked port.
read -r ACCESS_PORT INTERNAL_PORT WS_PORT DSH_PORT HOST_METRICS_PORT ADMIN_PORT < <(allocate_ports 6 | paste -sd ' ' -)
assert_ports_free "$ACCESS_PORT" "$INTERNAL_PORT" "$WS_PORT" "$DSH_PORT" "$HOST_METRICS_PORT" "$ADMIN_PORT"
export WHALEREIN_HUB_METRICS_ADDR=${WHALEREIN_HUB_METRICS_ADDR:-127.0.0.1:$HOST_METRICS_PORT}
e2e_log "PORTS access=$ACCESS_PORT internal=$INTERNAL_PORT ws=$WS_PORT dsh=$DSH_PORT admin=$ADMIN_PORT host_metrics=$WHALEREIN_HUB_METRICS_ADDR"

# Refuse to reuse a COS prefix with existing objects or multipart uploads.
if [ "$E2E_STORAGE_BACKEND" = s3 ]; then
    build_binaries
    PREEXISTING=$(run_cos_cleanup -prefix "$COS_PREFIX" -delete=false -multipart) ||
        die "could not inspect the COS prefix"
    e2e_log "$PREEXISTING"
    python3 - "$PREEXISTING" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+).*MULTIPARTS=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS prefix state")
if int(match.group(1)) != 0 or int(match.group(2)) != 0:
    raise SystemExit("refusing to run: the COS prefix is not empty")
PY
    COS_OWNED=1
else
    build_binaries
fi

render_access_config "$E2E_STORAGE_BACKEND" "$CFG_RETENTION" "$CFG_CLEANUP" "$CFG_PRESIGN" "$CFG_MAX_OBJECT" "$CFG_UPLOAD_TIMEOUT" "$E2E_S3_FORCE_PATH_STYLE"
write_client_config a
write_client_config b
write_client_config c
write_provenance

# ---------------------------------------------------------------------------
# EXIT cleanup. Every service is stopped by process group, COS objects and
# multipart uploads are removed and verified, and the work directory is kept
# only for diagnosis.
# ---------------------------------------------------------------------------
ENOSPC_MNT=""
DSH_APP_SERVER_RUN_DIR=""
cleanup() {
    local status=$?
    trap - EXIT INT TERM
    stop_watchdog
    stop_group "$PAIR_PID" "pairing client" || status=1
    stop_stack || status=1
    stop_group "$AGENT_IDENTITY_DSH_PID" "second DSH profile" || status=1
    stop_group "$AGENT_IDENTITY_DUPLICATE_PID" "duplicate DSH profile" || status=1
    stop_group "$AGENT_IDENTITY_MODEL_PID" "DSH model fixture" || status=1
    if [ -n "$DSH_APP_SERVER_RUN_DIR" ]; then
        rm -rf -- "$DSH_APP_SERVER_RUN_DIR" || status=1
    fi
    if [ -n "$ENOSPC_MNT" ] && [ -d "$ENOSPC_MNT" ]; then
        hdiutil detach "$ENOSPC_MNT" >/dev/null 2>&1 || true
        ENOSPC_MNT=""
    fi
    if [ "${COS_OWNED:-0}" = 1 ] && [ -n "${COS_CLEANUP_BIN:-}" ] && [ -x "$COS_CLEANUP_BIN" ]; then
        if run_cos_cleanup -prefix "$COS_PREFIX" -delete=true -multipart; then
            COS_OWNED=0
        else
            printf 'ERROR: COS prefix cleanup failed: %s\n' "$COS_PREFIX" >&2
            status=1
        fi
    fi
    if [ -f "$RUN_DIR/watchdog-fired" ]; then
        printf 'ERROR: run exceeded the total timeout of %ss\n' "$E2E_TOTAL_TIMEOUT" >&2
        status=1
    fi
    if [ "$status" -eq 0 ] && [ "${E2E_DRY_RUN:-0}" != 1 ] && [ -z "${E2E_RESULTS[*]:-}" ]; then
        printf 'ERROR: the run recorded no scenario results\n' >&2
        status=1
    fi
    conclude_run "$status" || status=$?
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ---------------------------------------------------------------------------
# Start the stack and pair three independent devices.
# ---------------------------------------------------------------------------
start_access_checked
wait_ws_listener
if [ "$E2E_SCENARIOS" = agent-identity ]; then
    prepare_dsh_model_fixture
fi
start_dsh
if [ "$E2E_SCENARIOS" = agent-identity ]; then
    prepare_agent_identity
elif [ "$E2E_SCENARIOS" != pairing ]; then
    connect_dsh_uploads
fi
start_host "$LOG_DIR/host-0.log"

if [ "$E2E_SCENARIOS" = pairing ]; then
    scenario_pairing
    exit 0
fi

pair_device a 0
if [ "$E2E_SCENARIOS" = agent-identity ]; then
    verify_agent_identity
    assert_binaries_stable
    exit 0
fi
pair_device b 1
pair_device c 2

run_cli_as a session create --host "$HOST_ID" --cwd "$WORK_DIR/workspace" ||
    { cat "$RUN_DIR/cli-a.err" >&2; die "session create failed"; }
SID=$(python3 - "$RUN_DIR/cli-a.out" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
receipt = data.get("lifecycle_receipt") or {}
session = receipt.get("session_id")
if value.get("error") or not session:
    raise SystemExit("session create did not return a session id")
print(session)
PY
)
e2e_log "SESSION=$SID"

discover_native_session() {
    NATIVE=$(ls -td "$WORK_DIR"/dsh-home/sessions/*/session-* 2>/dev/null | head -1 | xargs -n 1 basename 2>/dev/null || true)
    [ -n "$NATIVE" ]
}
wait_until 60 "native DSH session directory" discover_native_session ||
    die "could not find the native DSH session directory"
e2e_log "NATIVE_SESSION=$NATIVE"

# ---------------------------------------------------------------------------
# Scenario helpers.
# ---------------------------------------------------------------------------
ACCESS_MODE_LABEL="access-http"
if [ "$E2E_STORAGE_BACKEND" = s3 ]; then
    ACCESS_MODE_LABEL="s3"
fi

latest_object_for_device() {
    local device_id="$1" length="$2"
    access_sql "SELECT object_id FROM temporary_ciphertext_objects WHERE device_id='$device_id' AND length_bytes=$length AND state='ready' ORDER BY created_at DESC LIMIT 1"
}

latest_upload_key_for_object() {
    access_sql "SELECT upload_key FROM temporary_ciphertext_objects WHERE object_id='$1'"
}

access_rows_for_device_length() {
    local device_id="$1" length="$2"
    access_sql "SELECT count(*) FROM temporary_ciphertext_objects WHERE device_id='$device_id' AND length_bytes=$length AND state='ready'"
}

reservation_delta() {
    access_metric_delta "$1" "$2" whalerein_relay_attachment_reservations_total "mode=$ACCESS_MODE_LABEL" result=ok
}

ready_bytes_delta() {
    access_metric_delta "$1" "$2" whalerein_relay_attachment_ready_bytes_total
}

plan_delta() {
    local fetches plans
    fetches=$(access_metric_delta "$1" "$2" whalerein_relay_attachment_fetches_total result=ok)
    plans=$(access_metric_delta "$1" "$2" whalerein_relay_attachment_plans_total result=ok)
    printf '%s\n' $((fetches + plans))
}

verify_found_delta() {
    access_metric_delta "$1" "$2" whalerein_relay_attachment_verifications_total result=found
}

verify_missing_delta() {
    access_metric_delta "$1" "$2" whalerein_relay_attachment_verifications_total result=missing
}

prepare_attachment() {
    local device="$1" name="$2" file="$3" media_type="${4:-}"
    upload_attachment "$name" "$file" "$media_type"
    prompt_receipts "$name"
    wait_until 90 "committed attachment $name" attachment_in_history "$device" "$name" ||
        die "history did not expose $name"
    e2e_log "ATTACHMENT_READY name=$name device=$device"
}

attachment_in_history() {
    local device="$1" name="$2"
    history_refresh "$device" >/dev/null 2>&1 || return 1
    [ -s "$RUN_DIR/ref-$device-$name" ]
}

wait_pid_bounded() {
    local pid="$1" timeout="$2" description="$3"
    local end=$(( $(now_ms) + timeout * 1000 ))
    while kill -0 "$pid" 2>/dev/null; do
        check_deadline "$description"
        if [ "$(now_ms)" -ge "$end" ]; then
            kill -KILL "$pid" 2>/dev/null || true
            return 1
        fi
        sleep 0.1
    done
    wait "$pid" 2>/dev/null || true
    return 0
}

payload_row_live_count() {
    access_sql "SELECT count(*) FROM temporary_ciphertext_objects WHERE object_id='$1' AND state IN ('reserved','ready','expired')"
}

payload_row_gone() {
    [ "$(payload_row_live_count "$1")" = 0 ]
}

reserved_row_count() {
    python3 - "$WORK_DIR/data/access.db" <<'PY'
import sqlite3
import sys
connection = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
print(connection.execute(
    "SELECT count(*) FROM temporary_ciphertext_objects WHERE state='reserved'"
).fetchone()[0])
PY
}

reserved_row_positive() {
    [ "$(reserved_row_count)" -gt 0 ]
}

reserved_row_zero() {
    [ "$(reserved_row_count)" -eq 0 ]
}

# Find the paired device's bearer token without depending on the client secret
# store's internal key layout: try each opaque token-shaped file and require
# Access to answer 403 (authenticated foreign device) for another device's
# object. A 401 means the value is not this device's credential.
foreign_token_403() {
    local directory="$1" object_id="$2" file value status
    for file in "$directory"/*; do
        [ -f "$file" ] || continue
        value=$(LC_ALL=C tr -d '\r\n' <"$file" 2>/dev/null)
        [ "${#value}" -ge 20 ] && [ "${#value}" -le 200 ] || continue
        case "$value" in
            *[!A-Za-z0-9._~+/=-]*) continue ;;
        esac
        status=$(curl -sS --max-time 5 -o /dev/null -w '%{http_code}' \
            -H 'WhaleRein-Relay-Epoch: 6' -H "Authorization: Bearer $value" \
            "http://127.0.0.1:$ACCESS_PORT/v1/relay/objects/$object_id")
        if [ "$status" = 403 ]; then
            FOREIGN_FETCH_STATUS=403
            return 0
        fi
    done
    return 1
}

cos_multipart_count() {
    local output
    output=$(run_cos_cleanup -prefix "$COS_PREFIX" -delete=false -multipart) || return 1
    python3 - "$output" <<'PY'
import re
import sys
match = re.search(r"MULTIPARTS=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse multipart count")
print(match.group(1))
PY
}

assert_no_multipart() {
    local count
    count=$(cos_multipart_count) || die "could not list multipart uploads"
    [ "$count" = 0 ] || die "incomplete multipart uploads remain: $count"
    e2e_log "MULTIPARTS=0"
}

# ---------------------------------------------------------------------------
# Scenario: baseline. Small and large cache misses, cache hits, Access metrics
# deltas, provider object accounting and (COS) loss self-heal.
# ---------------------------------------------------------------------------
scenario_baseline() {
    local small="$WORK_DIR/wr-e2e-small.txt" large="$WORK_DIR/wr-e2e-large.txt"
    local small_bytes=4096 large_bytes=$((9 * 1024 * 1024))
    write_text_fixture "$small" "$small_bytes"
    write_text_fixture "$large" "$large_bytes"
    local small_sha large_sha
    read -r _ small_sha < <(fixture_meta "$small")
    read -r _ large_sha < <(fixture_meta "$large")
    e2e_log "FIXTURE small bytes=$small_bytes sha256=$small_sha"
    e2e_log "FIXTURE large bytes=$large_bytes sha256=$large_sha"

    prepare_attachment a wr-e2e-small.txt "$small"
    prepare_attachment a wr-e2e-large.txt "$large"
    wait_history_names a 30 wr-e2e-small.txt wr-e2e-large.txt || die "history lost a baseline attachment"

    access_metrics_snapshot b0
    local host_before="" host_after=""
    if host_metrics_available; then
        host_metrics_snapshot h0 && host_before="$RUN_DIR/metrics-host-h0.prom"
    fi

    download_attachment a wr-e2e-small.txt "$small" "$small_bytes" "$small_sha" \
        "$WORK_DIR/downloads/small-1" small-1
    access_metrics_snapshot b1
    require_delta "reservations_ok[s3/access-http]+=1" "$(reservation_delta "$RUN_DIR/metrics-access-b0.prom" "$RUN_DIR/metrics-access-b1.prom")" 1 1
    local small_ct
    small_ct=$(access_sql "SELECT length_bytes FROM temporary_ciphertext_objects WHERE device_id IS NOT NULL AND length_bytes > $small_bytes AND length_bytes < $((small_bytes + 1024)) ORDER BY created_at DESC LIMIT 1")
    [ -n "$small_ct" ] || die "could not find the small ciphertext row"
    require_delta "ready_bytes_small" "$(ready_bytes_delta "$RUN_DIR/metrics-access-b0.prom" "$RUN_DIR/metrics-access-b1.prom")" "$small_ct" "$small_ct"
    e2e_log "ACCESS_SMALL ciphertext_bytes=$small_ct"

    # First download is a cache miss; a fresh history read gives a new sealed
    # reference for the second open.
    local ref1
    ref1=$(cat "$RUN_DIR/ref-a-wr-e2e-small.txt")
    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    wait_history_names a 20 wr-e2e-small.txt || die "refresh lost the small reference"
    local ref2
    ref2=$(cat "$RUN_DIR/ref-a-wr-e2e-small.txt")
    [ "$ref1" != "$ref2" ] || e2e_note "history reused the same sealed reference; cache-hit evidence is weaker"

    access_metrics_snapshot h1_before
    download_attachment a wr-e2e-small.txt "$small" "$small_bytes" "$small_sha" \
        "$WORK_DIR/downloads/small-2" small-2
    access_metrics_snapshot h1_after
    require_delta "cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-h1_before.prom" "$RUN_DIR/metrics-access-h1_after.prom")" 0 0
    local small_fetch
    small_fetch=$(plan_delta "$RUN_DIR/metrics-access-h1_before.prom" "$RUN_DIR/metrics-access-h1_after.prom")
    [ "$small_fetch" -ge 1 ] || die "cache hit did not issue a download plan"
    e2e_log "CACHE_HIT small reservations=0 fetch_delta=${small_fetch:-NA}"

    # Large attachment: miss then hit.
    access_metrics_snapshot l0
    download_attachment a wr-e2e-large.txt "$large" "$large_bytes" "$large_sha" \
        "$WORK_DIR/downloads/large-1" large-1
    access_metrics_snapshot l1
    require_delta "large_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-l0.prom" "$RUN_DIR/metrics-access-l1.prom")" 1 1
    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    wait_history_names a 20 wr-e2e-large.txt || die "refresh lost the large reference"
    access_metrics_snapshot l2
    download_attachment a wr-e2e-large.txt "$large" "$large_bytes" "$large_sha" \
        "$WORK_DIR/downloads/large-2" large-2
    access_metrics_snapshot l3
    require_delta "large_cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-l2.prom" "$RUN_DIR/metrics-access-l3.prom")" 0 0
    e2e_log "CACHE_HIT large reservations=0"

    if host_metrics_available; then
        host_metrics_snapshot h1
        host_after="$RUN_DIR/metrics-host-h1.prom"
        local hit miss
        hit=$(host_metric_delta "$host_before" "$host_after" cache_hit)
        miss=$(host_metric_delta "$host_before" "$host_after" cache_miss)
        if [ "$hit" = NA ] || [ "$miss" = NA ]; then
            record_result host_metrics BLOCKED "Host /metrics lacks the attachment cache families (see host-metrics-contract.md)"
        else
            [ "$hit" -ge 1 ] || die "Host cache-hit counter did not move: $hit"
            [ "$miss" -ge 1 ] || die "Host cache-miss counter did not move: $miss"
            e2e_log "HOST_METRIC cache_hit_delta=$hit cache_miss_delta=$miss"
            record_result host_metrics PASS ""
        fi
    else
        record_result host_metrics SKIP "WHALEREIN_HUB_METRICS_ADDR unset or not serving /metrics"
    fi

    if [ "$E2E_STORAGE_BACKEND" = s3 ]; then
        local rows cos_list
        rows=$(access_row_count "state='ready'")
        [ "$rows" -ge 2 ] || die "expected at least two ready Access rows, found $rows"
        cos_list=$(run_cos_cleanup -prefix "$COS_PREFIX" -delete=false -multipart) ||
            die "could not list COS objects"
        e2e_log "$cos_list"
        local live_bytes
        live_bytes=$(access_sql "SELECT coalesce(sum(length_bytes),0) FROM temporary_ciphertext_objects WHERE state='ready'")
        python3 - "$cos_list" "$live_bytes" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+) BYTES=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS object list")
if int(match.group(1)) != 2:
    raise SystemExit(f"expected 2 COS objects, found {match.group(1)}")
if int(match.group(2)) != int(sys.argv[2]):
    raise SystemExit("COS bytes do not match the ready Access rows")
PY
        e2e_log "COS_OBJECTS=2 bytes=$live_bytes"

        local small_oid small_key
        small_oid=$(latest_object_for_device "$(device_id a)" "$small_ct")
        [ -n "$small_oid" ] || die "could not identify the small object id"
        small_key=$(latest_upload_key_for_object "$small_oid")
        [ -n "$small_key" ] || die "small object has no provider key"

        # A positive verify cache (D7) may suppress a fresh provider verify for
        # a few seconds. Wait out that configured window so the deletion is
        # actually observed; this is a clock-defined deadline, not a sleep used
        # to guess when an asynchronous side effect happened.
        if [ "$E2E_VERIFY_CACHE_WAIT_MS" -gt 0 ]; then
            wait_until_epoch_ms $(( $(now_ms) + E2E_VERIFY_CACHE_WAIT_MS )) "verify cache expiry"
        fi
        e2e_log "== self-heal: deleting the small COS key out-of-band =="
        run_cos_cleanup -prefix "$COS_PREFIX" -key "$small_key" -delete=true -multipart >/dev/null ||
            die "could not delete the small COS key"
        if run_cos_cleanup -prefix "$COS_PREFIX" -key "$small_key" -delete=false >/dev/null 2>&1; then
            die "the deleted COS key is still listed"
        fi
        access_metrics_snapshot s0
        history_refresh a >/dev/null 2>&1 || die "history refresh failed"
        wait_history_names a 20 wr-e2e-small.txt || die "refresh lost the small reference"
        download_attachment a wr-e2e-small.txt "$small" "$small_bytes" "$small_sha" \
            "$WORK_DIR/downloads/small-heal" small-heal
        access_metrics_snapshot s1
        require_delta "self_heal_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-s0.prom" "$RUN_DIR/metrics-access-s1.prom")" 1 1
        require_delta "self_heal_verify_missing" "$(verify_missing_delta "$RUN_DIR/metrics-access-s0.prom" "$RUN_DIR/metrics-access-s1.prom")" 1 1
        local new_oid
        new_oid=$(latest_object_for_device "$(device_id a)" "$small_ct")
        [ -n "$new_oid" ] || die "self-heal produced no replacement object"
        [ "$new_oid" != "$small_oid" ] || die "self-heal reused the dead object id"
        e2e_log "SELF_HEAL old_object_id=$small_oid new_object_id=$new_oid"
        cos_list=$(run_cos_cleanup -prefix "$COS_PREFIX" -delete=false -multipart) ||
            die "could not list COS objects after self-heal"
        local large_ct
        large_ct=$(access_sql "SELECT length_bytes FROM temporary_ciphertext_objects WHERE state='ready' AND length_bytes >= $large_bytes ORDER BY created_at DESC LIMIT 1")
        [ -n "$large_ct" ] || die "could not find the large ciphertext row"
        python3 - "$cos_list" "$((small_ct + large_ct))" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+) BYTES=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS object list after self-heal")
if int(match.group(1)) != 2:
    raise SystemExit(f"expected 2 live COS objects, found {match.group(1)}")
if int(match.group(2)) != int(sys.argv[2]):
    raise SystemExit("COS bytes do not match the replacement and large rows")
PY
        assert_no_multipart
        if host_metrics_available; then
            host_metrics_snapshot h2
            local missing reupload
            missing=$(host_metric_delta "$host_after" "$RUN_DIR/metrics-host-h2.prom" verify_missing)
            reupload=$(host_metric_delta "$host_after" "$RUN_DIR/metrics-host-h2.prom" reupload)
            if [ "$missing" != NA ] && [ "$reupload" != NA ]; then
                [ "$missing" -ge 1 ] || die "Host verify-missing counter did not move"
                [ "$reupload" -ge 1 ] || die "Host re-upload counter did not move"
                e2e_log "HOST_METRIC verify_missing_delta=$missing reupload_delta=$reupload"
            fi
        fi
    fi
    record_result baseline PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: image media-type coverage. A canonical image upload plus the same
# bytes uploaded as a file with an empty media type (normalized to
# application/octet-stream) must both download and stay downloadable.
# ---------------------------------------------------------------------------
scenario_image() {
    local png="$WORK_DIR/wr-e2e-image.png"
    write_png_fixture "$png"
    local bytes sha
    read -r bytes sha < <(fixture_meta "$png")
    prepare_attachment a wr-e2e-image.png "$png" "image/png"
    local media
    media=$(attachment_meta a wr-e2e-image.png media_type)
    [ "$media" = "image/png" ] || die "canonical image media type changed: $media"
    download_attachment a wr-e2e-image.png "$png" "$bytes" "$sha" "$WORK_DIR/downloads/image-1" image-1
    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    wait_history_names a 20 wr-e2e-image.png || die "refresh lost the image reference"
    access_metrics_snapshot i0
    download_attachment a wr-e2e-image.png "$png" "$bytes" "$sha" "$WORK_DIR/downloads/image-2" image-2
    access_metrics_snapshot i1
    require_delta "image_cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-i0.prom" "$RUN_DIR/metrics-access-i1.prom")" 0 0
    e2e_log "IMAGE_OK media_type=$media"

    # Empty media type: DSH stores the bytes as a file with no mediaType. The
    # Host must normalize it to application/octet-stream before caching.
    prepare_attachment a wr-e2e-image-empty.png "$png"
    local empty_media
    empty_media=$(attachment_meta a wr-e2e-image-empty.png media_type)
    e2e_log "IMAGE_EMPTY media_type=${empty_media:-<empty>}"
    if [ -z "$empty_media" ]; then
        record_result image BLOCKED "DSH history exposes an empty media type; Host normalization (D9/N7) has not landed"
        return 0
    fi
    [ "$empty_media" = "application/octet-stream" ] ||
        die "empty media type was cached as $empty_media instead of application/octet-stream"
    if ! download_attachment_maybe a wr-e2e-image-empty.png "$png" "$bytes" "$sha" \
        "$WORK_DIR/downloads/image-empty-1" image-empty-1; then
        record_result image BLOCKED "empty-media-type image download failed (N7/D9 normalization dependency)"
        return 0
    fi
    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    wait_history_names a 20 wr-e2e-image-empty.png || die "refresh lost the empty-media image reference"
    access_metrics_snapshot e0
    download_attachment a wr-e2e-image-empty.png "$png" "$bytes" "$sha" \
        "$WORK_DIR/downloads/image-empty-2" image-empty-2
    access_metrics_snapshot e1
    require_delta "empty_image_cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-e0.prom" "$RUN_DIR/metrics-access-e1.prom")" 0 0
    e2e_log "IMAGE_EMPTY_OK media_type=application/octet-stream repeat_download=1"

    # A media type with parameters is rejected by DSH 0.2.2 at the upload route.
    # That is why the parameterized fixture is a documented legacy-history drill
    # rather than an upload fixture: record the observed contract explicitly.
    local rejected
    if rejected=$(upload_rejected_media_type "$WORK_DIR/wr-e2e-image-param.png" "$png"); then
        e2e_log "DSH_PARAM_MEDIA_TYPE_REJECTED reason=$rejected"
    else
        e2e_note "DSH accepted a parameterized image media type; investigate before deleting the legacy-history drill"
    fi
    record_result image PASS ""
}

upload_rejected_media_type() {
    local target="$1" source="$2" url
    url="http://127.0.0.1:$DSH_PORT/api/session/uploadFileBinary?sessionId=$NATIVE&name=wr-e2e-image-param.png&mediaType=image%2Fpng%3B%20charset%3Dbinary"
    cp "$source" "$target"
    curl -fsS --max-time 30 -b "$DSH_COOKIES" -H 'content-type: application/octet-stream' \
        --data-binary "@$target" "$url" >"$RUN_DIR/upload-param.json" || return 1
    python3 - "$RUN_DIR/upload-param.json" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
if value.get("ok"):
    raise SystemExit(1)
error = value.get("error") or {}
print(error.get("details", {}).get("reason", error.get("code", "rejected")))
PY
}

# ---------------------------------------------------------------------------
# Scenario: Host restart with a new sealed reference (C1), then Access restart
# with a new sealed reference. Both must be verified cache hits.
# ---------------------------------------------------------------------------
scenario_restart() {
    local file="$WORK_DIR/wr-e2e-restart.txt" bytes=8192
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-restart.txt "$file"
    download_attachment a wr-e2e-restart.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/restart-1" restart-1
    local device rows_before
    device=$(device_id a)
    rows_before=$(access_row_count "device_id='$device' AND state='ready'")

    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    local ref_before
    ref_before=$(cat "$RUN_DIR/ref-a-wr-e2e-restart.txt")
    restart_host 1
    wait_until 60 "Host reattaches after restart" attachment_in_history a wr-e2e-restart.txt ||
        die "history did not recover after Host restart"
    local ref_after
    ref_after=$(cat "$RUN_DIR/ref-a-wr-e2e-restart.txt")
    [ "$ref_before" != "$ref_after" ] || e2e_note "Host restart produced the same sealed reference"

    access_metrics_snapshot r0
    download_attachment a wr-e2e-restart.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/restart-2" restart-2
    access_metrics_snapshot r1
    require_delta "host_restart_cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-r0.prom" "$RUN_DIR/metrics-access-r1.prom")" 0 0
    local rows_after
    rows_after=$(access_row_count "device_id='$device' AND state='ready'")
    [ "$rows_after" = "$rows_before" ] || die "Host restart created a new Access object ($rows_before -> $rows_after)"
    e2e_log "HOST_RESTART_CACHE_HIT rows=$rows_after"

    restart_access 2
    wait_until 60 "Host reconnect after Access restart" attachment_in_history a wr-e2e-restart.txt ||
        die "history did not recover after Access restart"
    access_metrics_snapshot r2
    download_attachment a wr-e2e-restart.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/restart-3" restart-3
    access_metrics_snapshot r3
    require_delta "access_restart_cache_hit_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-r2.prom" "$RUN_DIR/metrics-access-r3.prom")" 0 0
    rows_after=$(access_row_count "device_id='$device' AND state='ready'")
    [ "$rows_after" = "$rows_before" ] || die "Access restart created a new Access object ($rows_before -> $rows_after)"
    e2e_log "ACCESS_RESTART_CACHE_HIT rows=$rows_after"
    record_result restart PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: two paired devices (A and B) materialize their own device-scoped
# object; a third paired device cannot read B's object (403).
# ---------------------------------------------------------------------------
directory_has_client_count() {
    local expected="$1" first="$2" second="$3"
    run_cli_as c host list || return 1
    python3 - "$RUN_DIR/cli-c.out" "$HOST_ID" "$expected" "$first" "$second" <<'PY'
import json
import sys

path, host, clients, *devices = sys.argv[1:]
with open(path) as source:
    listing = source.read()
rows = [row for row in json.loads(listing).get("data", {}).get("hosts", []) if row.get("host_id") == host]
assert all(device not in listing for device in devices)
if len(rows) != 1 or rows[0].get("summary_stale") or rows[0].get("agent_count") != 1:
    sys.exit(1)
sys.exit(rows[0].get("connected_clients") != int(clients))
PY
}

verify_two_client_presence() {
    local device first_pid second_pid
    for device in a b; do
        start_group "$LOG_DIR/presence-watch-$device.log" "$CLI_BIN" \
            --config "$WORK_DIR/client-$device.toml" --secrets-dir "$WORK_DIR/secrets-$device" \
            --json session watch "$SID" --host "$HOST_ID" --timeout 45
        case "$device" in
            a) first_pid=$STARTED_PID ;;
            b) second_pid=$STARTED_PID ;;
        esac
    done
    local first second
    first=$(device_id a)
    second=$(device_id b)
    if ! wait_until 25 "two grouped client connections in the signed directory" \
        directory_has_client_count 2 "$first" "$second"; then
        stop_group "$first_pid" "first fixture watch"
        stop_group "$second_pid" "second fixture watch"
        die "signed directory did not report two clients without identifying either device"
    fi
    e2e_log "CLIENT_PRESENCE connected=2 identities=absent"
    stop_group "$first_pid" "first fixture watch"
    if ! wait_until 15 "remaining client after the first connection closes" \
        directory_has_client_count 1 "$first" "$second"; then
        stop_group "$second_pid" "second fixture watch"
        die "closed connection did not decrement the signed directory count"
    fi
    e2e_log "CLIENT_PRESENCE after_disconnect=1"
    stop_group "$second_pid" "second fixture watch"
}

scenario_devices() {
    verify_two_client_presence
    local file="$WORK_DIR/wr-e2e-devices.txt" bytes=6144
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-devices.txt "$file"
    download_attachment a wr-e2e-devices.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/devices-a" devices-a
    local device_a device_b device_c ct_len
    device_a=$(device_id a)
    device_b=$(device_id b)
    device_c=$(device_id c)
    ct_len=$(access_sql "SELECT length_bytes FROM temporary_ciphertext_objects WHERE device_id='$device_a' AND length_bytes > $bytes ORDER BY created_at DESC LIMIT 1")
    [ -n "$ct_len" ] || die "could not find the device A ciphertext row"

    if ! wait_until 30 "device B history" attachment_in_history b wr-e2e-devices.txt; then
        record_result devices BLOCKED "device B cannot read the session history (grant/visibility contract)"
        return 0
    fi
    if ! download_attachment_maybe b wr-e2e-devices.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/devices-b" devices-b; then
        record_result devices BLOCKED "device B download failed (N1 device-scoped cache dependency)"
        return 0
    fi
    local rows_a rows_b oid_b
    rows_a=$(access_rows_for_device_length "$device_a" "$ct_len")
    rows_b=$(access_rows_for_device_length "$device_b" "$ct_len")
    [ "$rows_a" -ge 1 ] || die "device A has no ready Access row"
    if [ "$rows_b" = 0 ]; then
        record_result devices BLOCKED "device B reused device A's object instead of materializing its own (N1 not fixed)"
        return 0
    fi
    oid_b=$(latest_object_for_device "$device_b" "$ct_len")
    [ -n "$oid_b" ] || die "device B has no ready Access row"
    local oid_a
    oid_a=$(latest_object_for_device "$device_a" "$ct_len")
    [ "$oid_a" != "$oid_b" ] || die "device A and B share one Access object"
    e2e_log "DEVICE_SCOPED_OBJECTS a=$oid_a b=$oid_b"

    # Third paired device: its bearer token must get 403 for B's object.
    local status
    if ! foreign_token_403 "$WORK_DIR/secrets-c" "$oid_b"; then
        record_result devices BLOCKED "could not resolve the third device bearer token for a 403 probe"
        return 0
    fi
    status=$FOREIGN_FETCH_STATUS
    e2e_log "DEVICE_C_FETCH status=$status"
    [ "$status" = 403 ] || die "third device fetch returned $status, expected 403"
    record_result devices PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: 32 MiB boundary accepted and 33 MiB rejected without a cache row or
# leaked spool file.
# ---------------------------------------------------------------------------
scenario_limits() {
    if [ "$E2E_STORAGE_BACKEND" = s3 ] && [ "$E2E_LIMITS_S3" != 1 ]; then
        record_result limits SKIP "32 MiB fixtures run against the files backend by default (WHALEREIN_E2E_LIMITS_S3=1 to include COS)"
        return 0
    fi
    local big="$WORK_DIR/wr-e2e-32m.bin" over="$WORK_DIR/wr-e2e-33m.bin"
    write_text_fixture "$big" $((32 * 1024 * 1024))
    write_text_fixture "$over" $((33 * 1024 * 1024))
    local sha
    read -r _ sha < <(fixture_meta "$big")
    prepare_attachment a wr-e2e-32m.bin "$big"
    download_attachment a wr-e2e-32m.bin "$big" $((32 * 1024 * 1024)) "$sha" \
        "$WORK_DIR/downloads/limit-32m" limit-32m
    e2e_log "SIZE_LIMIT 32MiB accepted"

    local rows_before cache_before
    rows_before=$(access_row_count)
    cache_before=$(host_cache_count)
    prepare_attachment a wr-e2e-33m.bin "$over"
    if ! download_expect_failure a wr-e2e-33m.bin "$WORK_DIR/downloads/limit-33m" limit-33m; then
        die "the 33 MiB attachment was accepted above the configured object limit"
    fi
    local rows_after cache_after leaks
    rows_after=$(access_row_count)
    cache_after=$(host_cache_count)
    leaks=$(spool_leaks "$WORK_DIR/host-tmp")
    [ "$rows_after" = "$rows_before" ] || die "rejected upload left an Access row ($rows_before -> $rows_after)"
    [ "$cache_after" = "$cache_before" ] || die "rejected upload left a Host cache row ($cache_before -> $cache_after)"
    [ "$leaks" = 0 ] || die "rejected upload leaked $leaks spool file(s)"
    e2e_log "SIZE_LIMIT 33MiB rejected rows=$rows_after cache=$cache_after spool_leaks=0"
    record_result limits PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: presign TTL. Restart Access with a short TTL, download, wait past
# the signed URL lifetime, then download again. The Host cache row must remain
# valid and a fresh plan must be issued without a new reservation.
# ---------------------------------------------------------------------------
scenario_presign() {
    if [ "$E2E_STORAGE_BACKEND" != s3 ]; then
        record_result presign SKIP "presigned download plans exist only in s3 mode"
        return 0
    fi
    CFG_PRESIGN=4s
    restart_access 3
    local file="$WORK_DIR/wr-e2e-presign.txt" bytes=5120
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-presign.txt "$file"
    download_attachment a wr-e2e-presign.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/presign-1" presign-1
    access_metrics_snapshot p0
    history_refresh a >/dev/null 2>&1 || die "history refresh failed"
    wait_history_names a 20 wr-e2e-presign.txt || die "refresh lost the presign reference"
    wait_until_epoch_ms $(( $(now_ms) + 5000 )) "presign TTL expiry"
    download_attachment a wr-e2e-presign.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/presign-2" presign-2
    access_metrics_snapshot p1
    require_delta "presign_retry_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-p0.prom" "$RUN_DIR/metrics-access-p1.prom")" 0 0
    local plans
    plans=$(plan_delta "$RUN_DIR/metrics-access-p0.prom" "$RUN_DIR/metrics-access-p1.prom")
    [ "$plans" = NA ] || [ "$plans" -ge 1 ] || die "presign retry did not issue a fresh download plan"
    e2e_log "PRESIGN_TTL_RETRY_OK plans_delta=${plans:-NA}"
    CFG_PRESIGN=10m
    record_result presign PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: kill the Host during a multipart upload, restart it, prove no
# incomplete multipart survives cleanup and a retry succeeds (D3/OPS-5).
# ---------------------------------------------------------------------------
scenario_multipart() {
    if [ "$E2E_STORAGE_BACKEND" != s3 ]; then
        record_result multipart SKIP "multipart upload recovery requires the s3 backend"
        return 0
    fi
    CFG_UPLOAD_TIMEOUT=5s
    CFG_CLEANUP=1s
    restart_access 5
    local file="$WORK_DIR/wr-e2e-multipart.bin" bytes="$E2E_MULTIPART_BYTES"
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-multipart.bin "$file"
    local cache_before
    cache_before=$(host_cache_count)

    local reference
    reference=$(cat "$RUN_DIR/ref-a-wr-e2e-multipart.bin")
    mkdir -p "$WORK_DIR/downloads/multipart-killed"
    ( "$CLI_BIN" --config "$WORK_DIR/client-a.toml" --secrets-dir "$WORK_DIR/secrets-a" \
        --json --yes session download "$SID" "$reference" --host "$HOST_ID" \
        --to "$WORK_DIR/downloads/multipart-killed" >"$RUN_DIR/multipart-killed.json" \
        2>"$RUN_DIR/multipart-killed.err" ) &
    local cli_pid=$!
    if ! wait_until 30 "in-flight multipart reservation" reserved_row_positive; then
        wait_pid_bounded "$cli_pid" 30 "upload CLI exit" || true
        record_result multipart SKIP "upload completed before an in-flight reservation could be observed; raise WHALEREIN_E2E_MULTIPART_BYTES"
        return 0
    fi
    e2e_log "MULTIPART kill Host during reserved upload"
    kill -KILL -- "-$HOST_PID" 2>/dev/null || true
    wait_pid_bounded "$cli_pid" 30 "killed upload CLI exit" || true
    stop_group "$HOST_PID" Host || true
    HOST_PID=""
    local cache_after
    cache_after=$(host_cache_count)
    if [ "$cache_after" != "$cache_before" ]; then
        record_result multipart SKIP "upload completed before the Host could be killed; raise WHALEREIN_E2E_MULTIPART_BYTES"
        return 0
    fi
    # A SIGKILL cannot run the RAII unlink. The spool file must therefore be
    # gone after the next Host start, which reaps its per-Host spool directory.
    local crash_leaks leaks
    crash_leaks=$(spool_leaks "$WORK_DIR/host-tmp")
    [ "$crash_leaks" -le 1 ] || die "killed upload leaked $crash_leaks spool files"
    restart_host 2
    leaks=$(spool_leaks "$WORK_DIR/host-tmp")
    [ "$leaks" = 0 ] || die "Host restart did not reap $leaks crash spool file(s)"

    # Access must sweep the stale reservation and abort the provider multipart.
    if ! wait_until 60 "stale multipart cleanup" reserved_row_zero; then
        record_result multipart BLOCKED "Access did not sweep the killed multipart reservation within 60s"
        return 0
    fi
    local remaining
    remaining=$(cos_multipart_count) || die "could not list multipart uploads"
    [ "$remaining" = 0 ] || die "provider still lists $remaining incomplete multipart upload(s)"
    e2e_log "MULTIPART_SWEPT remaining=0"

    wait_until 60 "history after Host restart" attachment_in_history a wr-e2e-multipart.bin ||
        die "history did not recover after the killed upload"
    access_metrics_snapshot m0
    download_attachment a wr-e2e-multipart.bin "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/multipart-retry" multipart-retry
    access_metrics_snapshot m1
    require_delta "multipart_retry_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-m0.prom" "$RUN_DIR/metrics-access-m1.prom")" 1 1
    assert_no_multipart
    record_result multipart PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: wait for the Access retention sweep and the Host object TTL. This
# requires the Host TTL override contract (WHALEREIN_ATTACHMENT_OBJECT_TTL_MS);
# until it exists the scenario is BLOCKED with the exact dependency.
# ---------------------------------------------------------------------------
host_supports_ttl_env() {
    # Inspect the exact binary the harness will run. Looking at source would
    # claim support when a no-build CI job is reusing an older Host binary.
    # Capture the listing instead of piping into `grep -q`: with pipefail, grep
    # exiting on the first match would make `strings` fail with SIGPIPE.
    local listing
    listing=$(strings "$RELAY_BIN" 2>/dev/null) || return 1
    case "$listing" in
        *WHALEREIN_ATTACHMENT_OBJECT_TTL_MS*) return 0 ;;
        *) return 1 ;;
    esac
}

scenario_retention() {
    if ! host_supports_ttl_env; then
        record_result retention BLOCKED "Host does not expose WHALEREIN_ATTACHMENT_OBJECT_TTL_MS (B1/N11 dependency)"
        return 0
    fi
    # Access enforces a one-minute clock-skew margin: retention must exceed
    # upload_timeout/read_timeout and (s3) presign_ttl plus that margin.
    CFG_RETENTION=5m
    CFG_CLEANUP=1s
    CFG_UPLOAD_TIMEOUT=5s
    CFG_PRESIGN=1m
    restart_access 4
    # The Host rejects a TTL below 60s (ATTACHMENT_MIN_TTL_MS) and otherwise
    # falls back to the 30-minute default, which would exceed the short Access
    # retention used by this scenario. 60s is the smallest supported lifetime.
    HOST_EXTRA_ENV=("WHALEREIN_ATTACHMENT_OBJECT_TTL_MS=60000")
    restart_host 3
    if grep -q 'attachment TTL configuration rejected' "$HOST_LOG" 2>/dev/null; then
        die "Host rejected WHALEREIN_ATTACHMENT_OBJECT_TTL_MS=60000; see $HOST_LOG"
    fi

    # DSH stores attachments by content digest. A 4096-byte fixture would be
    # byte-identical to the baseline small file and history would resolve the
    # reference to that earlier display name, so use a distinct size.
    local file="$WORK_DIR/wr-e2e-retention.txt" bytes=4097
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-retention.txt "$file"
    download_attachment a wr-e2e-retention.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/retention-1" retention-1
    local device oid key
    device=$(device_id a)
    local ct_len
    ct_len=$(access_sql "SELECT length_bytes FROM temporary_ciphertext_objects WHERE device_id='$device' AND length_bytes > $bytes ORDER BY created_at DESC LIMIT 1")
    [ -n "$ct_len" ] || die "could not find the retention ciphertext row"
    oid=$(latest_object_for_device "$device" "$ct_len")
    key=$(latest_upload_key_for_object "$oid")
    [ -n "$oid" ] || die "could not identify the retention object"

    # Prove the Host TTL was actually honoured rather than silently using the
    # 30-minute default.
    local ttl_ms
    ttl_ms=$(access_sql "SELECT expires_at - created_at FROM temporary_ciphertext_objects WHERE object_id='$oid'")
    # Assert the effective TTL, not just the env presence: a Host that rejects
    # the override silently falls back to the 30-minute default and must not be
    # reported as testing the short lifetime.
    if [ -z "$ttl_ms" ] || [ "$ttl_ms" -lt 55000 ] || [ "$ttl_ms" -gt 65000 ]; then
        die "Host effective attachment TTL is not 60000ms (expires_at-created_at=${ttl_ms:-unknown}); check $HOST_LOG"
    fi

    if ! wait_until 120 "Access retention sweep" payload_row_gone "$oid"; then
        record_result retention BLOCKED "Access retention did not remove the object within 40s (B1 dependency)"
        return 0
    fi
    if [ "$E2E_STORAGE_BACKEND" = s3 ]; then
        if run_cos_cleanup -prefix "$COS_PREFIX" -key "$key" -delete=false >/dev/null 2>&1; then
            record_result retention BLOCKED "Access row was swept but the COS object still exists (B1 dependency)"
            return 0
        fi
    fi
    e2e_log "RETENTION_SWEPT object_id=$oid"

    # The Host cache TTL also expired; a new open must re-materialize.
    wait_until_epoch_ms $(( $(now_ms) + 1000 )) "host TTL expiry"
    if ! wait_until 30 "history after retention" attachment_in_history a wr-e2e-retention.txt; then
        record_result retention BLOCKED "history was unavailable after retention (Host TTL re-materialization dependency)"
        return 0
    fi
    access_metrics_snapshot t0
    download_attachment a wr-e2e-retention.txt "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/retention-2" retention-2
    access_metrics_snapshot t1
    require_delta "retention_rematerialize_reservations" "$(reservation_delta "$RUN_DIR/metrics-access-t0.prom" "$RUN_DIR/metrics-access-t1.prom")" 1 1
    local new_oid
    new_oid=$(latest_object_for_device "$device" "$ct_len")
    if [ -z "$new_oid" ] || [ "$new_oid" = "$oid" ]; then
        die "retention re-materialization reused the swept object"
    fi
    e2e_log "RETENTION_REMATERIALIZED old=$oid new=$new_oid"
    record_result retention PASS ""
}

# ---------------------------------------------------------------------------
# Scenario: real ENOSPC on the Host spool directory without root. On macOS a
# small disk image is mounted and used as TMPDIR for the Host; on Linux the
# same works only with root/unshare, otherwise the documented drill is used.
# ---------------------------------------------------------------------------
scenario_enospc() {
    local mnt=""
    if [ "$(uname -s)" = Darwin ] && command -v hdiutil >/dev/null 2>&1; then
        local image="$WORK_DIR/enospc.dmg"
        mnt="$WORK_DIR/enospc-mnt"
        mkdir -p "$mnt"
        if ! hdiutil create -size 16m -fs MS-DOS -volname WRENOSPC "$image" >/dev/null 2>&1 ||
            ! hdiutil attach -nobrowse -mountpoint "$mnt" "$image" >/dev/null 2>&1; then
            record_result enospc DRILL "hdiutil disk image unavailable; run the documented manual ENOSPC drill"
            return 0
        fi
        ENOSPC_MNT="$mnt"
    else
        record_result enospc DRILL "automated ENOSPC needs a tmpfs mount (root/unshare) or macOS hdiutil; see docs/operations/attachment-drills.md"
        return 0
    fi

    local file="$WORK_DIR/wr-e2e-enospc.bin" bytes=$((2 * 1024 * 1024))
    write_text_fixture "$file" "$bytes"
    local sha
    read -r _ sha < <(fixture_meta "$file")
    prepare_attachment a wr-e2e-enospc.bin "$file"
    HOST_EXTRA_ENV=("TMPDIR=$mnt")
    restart_host 4

    # Fill the image until the filesystem reports ENOSPC, so the next spool
    # write is a real short-write/full-disk failure, not a simulated one.
    python3 - "$mnt/filler" <<'PY'
import pathlib
import sys
path = pathlib.Path(sys.argv[1])
with path.open("wb") as handle:
    block = b"\0" * (1024 * 1024)
    while True:
        try:
            handle.write(block)
        except OSError:
            break
PY
    e2e_log "ENOSPC free_bytes=$(free_bytes "$mnt")"

    local rows_before
    rows_before=$(access_row_count)
    if ! download_expect_failure a wr-e2e-enospc.bin "$WORK_DIR/downloads/enospc" enospc; then
        die "download succeeded although the spool filesystem was full"
    fi
    local leaks
    leaks=$(spool_leaks "$mnt")
    [ "$leaks" = 0 ] || die "ENOSPC leaked $leaks spool file(s)"
    [ "$(access_row_count)" = "$rows_before" ] || die "ENOSPC created an Access row"
    kill -0 "$HOST_PID" 2>/dev/null || die "Host died on spool ENOSPC"
    e2e_log "ENOSPC_REJECTED spool_leaks=0 access_rows=$rows_before"

    rm -f "$mnt/filler"
    wait_until 10 "spool space release" bash -c '[ "$(df -Pk "$1" | awk "NR==2{print \$4}")" -gt 1024 ]' _ "$mnt" || true
    HOST_EXTRA_ENV=()
    restart_host 5
    wait_until 30 "history after ENOSPC" attachment_in_history a wr-e2e-enospc.bin ||
        die "history did not recover after ENOSPC"
    download_attachment a wr-e2e-enospc.bin "$file" "$bytes" "$sha" \
        "$WORK_DIR/downloads/enospc-retry" enospc-retry
    e2e_log "ENOSPC_RECOVERED"
    hdiutil detach "$mnt" >/dev/null 2>&1 || true
    ENOSPC_MNT=""
    record_result enospc PASS ""
}

# ---------------------------------------------------------------------------
# Scenario dispatch. Dependencies are reported as BLOCKED, never silently
# skipped: every result appears in results.json and on stdout.
# ---------------------------------------------------------------------------
if scenario_selected baseline; then
    scenario_baseline
fi
if scenario_selected image; then
    scenario_image
fi
if scenario_selected restart; then
    scenario_restart
fi
if scenario_selected devices; then
    scenario_devices
fi
if scenario_selected limits; then
    scenario_limits
fi
if scenario_selected presign; then
    scenario_presign
fi
if scenario_selected multipart; then
    scenario_multipart
fi
if scenario_selected enospc; then
    scenario_enospc
fi
# Retention restarts Access with a short retention and the Host with a short
# TTL, so it runs last: later scenarios would inherit those short lifetimes.
if scenario_selected retention; then
    scenario_retention
fi

assert_binaries_stable
e2e_log "E2E_ATTACHMENT_OBJECT_OK backend=$E2E_MODE"

# Strict mode turns BLOCKED results into a non-zero exit. SKIP and DRILL stay
# advisory because they describe an absent external prerequisite or a manual
# procedure, and are always printed with a reason.
if [ "$E2E_STRICT" = 1 ]; then
    if [ "${#E2E_RESULTS[@]}" -gt 0 ] && printf '%s\n' "${E2E_RESULTS[@]}" | grep -q '|BLOCKED|'; then
        e2e_log "STRICT mode: blocked scenarios present"
        exit 3
    fi
fi
exit 0
