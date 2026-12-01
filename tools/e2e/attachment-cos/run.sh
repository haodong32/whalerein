#!/usr/bin/env bash
#
# Real DSH -> Rust Host -> Access S3 (Tencent COS) -> CLI attachment E2E.
#
# This script is destructive only within one fresh run-scoped COS prefix and
# one disposable temporary directory. It never prints credentials, the DSH
# launch token, pairing tokens or signed object URLs.
#
# Usage:
#   set -a; . /tmp/cos-credentials.env; set +a
#   tools/e2e/attachment-cos/run.sh
#
# Optional overrides: ACCESS_BIN, CLI_BIN, RELAY_BIN, MOSQUITTO_PLUGIN,
# ACCESS_PORT, INTERNAL_PORT, MQTT_PORT, DSH_PORT, WORK_DIR, RUN_ID,
# COS_BUCKET, COS_REGION, COS_ENDPOINT.
#
# Exit 0 means every assertion passed. Any mismatch, timeout or cleanup failure
# exits non-zero.

set -euo pipefail
umask 077

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
cd "$REPO_ROOT"

# ---------------------------------------------------------------------------
# Globals used by the EXIT trap. Keep every cleanup target in this section so a
# failure at any later point always stops the stack and removes test objects.
# ---------------------------------------------------------------------------
ACCESS_PID=""
MQTT_PID=""
DSH_PID=""
HOST_PID=""
COS_CLEANUP_BIN=""
COS_PREFIX=""
COS_OWNED=0
WORK_DIR=""
LOG_DIR=""

die() {
    echo "ERROR: $*" >&2
    exit 1
}

stop_pid() {
    pid="$1"
    [ -n "$pid" ] || return 0
    if kill -0 "$pid" 2>/dev/null; then
        kill -TERM "$pid" 2>/dev/null || true
        i=0
        while [ "$i" -lt 50 ] && kill -0 "$pid" 2>/dev/null; do
            sleep 0.1
            i=$((i + 1))
        done
        if kill -0 "$pid" 2>/dev/null; then
            kill -KILL "$pid" 2>/dev/null || true
        fi
    fi
    # Reap the child so a lingering zombie cannot make the final liveness check
    # below report a stopped process as running.
    wait "$pid" 2>/dev/null || true
}

cleanup() {
    status=$?
    trap - EXIT

    stop_pid "$HOST_PID"
    stop_pid "$DSH_PID"
    stop_pid "$ACCESS_PID"
    stop_pid "$MQTT_PID"
    for entry in "Host:$HOST_PID" "DSH:$DSH_PID" "Access:$ACCESS_PID" "Mosquitto:$MQTT_PID"; do
        name=${entry%%:*}
        pid=${entry#*:}
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            echo "ERROR: $name process did not stop (pid $pid)" >&2
            status=1
        fi
    done
    HOST_PID=""
    DSH_PID=""
    ACCESS_PID=""
    MQTT_PID=""

    if [ "$COS_OWNED" = 1 ] && [ -n "$COS_CLEANUP_BIN" ] && [ -x "$COS_CLEANUP_BIN" ]; then
        if "$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -delete=true; then
            COS_OWNED=0
        else
            echo "ERROR: COS prefix cleanup failed: $COS_PREFIX" >&2
            status=1
        fi
    fi

    if [ "$status" -eq 0 ]; then
        echo "E2E_RESULT=PASS"
    else
        echo "E2E_RESULT=FAIL exit=$status"
        if [ -n "$LOG_DIR" ]; then
            echo "LOGS=$LOG_DIR"
        fi
    fi
    exit "$status"
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ---------------------------------------------------------------------------
# Environment and tool checks.
# ---------------------------------------------------------------------------
for tool in cargo go python3 curl mosquitto dsh make file sed grep awk mktemp; do
    command -v "$tool" >/dev/null 2>&1 || die "required tool not found: $tool"
done
command -v shasum >/dev/null 2>&1 || command -v sha256sum >/dev/null 2>&1 ||
    die "required tool not found: shasum or sha256sum"

[ -n "${COS_SECRET_ID:-}" ] || die "COS_SECRET_ID is not exported (source /tmp/cos-credentials.env first)"
[ -n "${COS_SECRET_KEY:-}" ] || die "COS_SECRET_KEY is not exported (source /tmp/cos-credentials.env first)"

COS_BUCKET=${COS_BUCKET:-whalerein-staging-1310819294}
COS_REGION=${COS_REGION:-ap-beijing}
COS_ENDPOINT=${COS_ENDPOINT:-https://cos.ap-beijing.myqcloud.com}
COS_SESSION_TOKEN=${COS_SESSION_TOKEN:-${COS_SECURITY_TOKEN:-}}

PLUGIN=${MOSQUITTO_PLUGIN:-"$REPO_ROOT/deploy/mosquitto/plugin/whalerein.so"}
if [ ! -f "$PLUGIN" ]; then
    echo "Building the Mosquitto plugin (missing $PLUGIN)"
    MOSQUITTO_INCLUDE=${MOSQUITTO_INCLUDE:-/usr/include}
    if [ "$(uname -s)" = "Darwin" ] && command -v brew >/dev/null 2>&1; then
        MOSQUITTO_INCLUDE=$(brew --prefix)/include
    fi
    make -C "$REPO_ROOT/deploy/mosquitto/plugin" \
        MOSQUITTO_INCLUDE="$MOSQUITTO_INCLUDE" >/dev/null ||
        die "could not build the Mosquitto plugin; install broker headers or set MOSQUITTO_PLUGIN"
fi
[ -f "$PLUGIN" ] || die "Mosquitto plugin not found: $PLUGIN"

DSH_VERSION=$(dsh --version 2>/dev/null || true)
echo "TOOLS mosquitto=$(command -v mosquitto) dsh=${DSH_VERSION:-unknown} go=$(go version | awk '{print $3}')"

# ---------------------------------------------------------------------------
# Disposable work tree and run identity.
# ---------------------------------------------------------------------------
if [ -n "${WORK_DIR:-}" ]; then
    mkdir -p "$WORK_DIR"
else
    WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/whalerein-attachment-cos.XXXXXX")
fi
chmod 700 "$WORK_DIR"
LOG_DIR="$WORK_DIR/logs"
RUN_DIR="$WORK_DIR/run"
mkdir -p "$LOG_DIR" "$RUN_DIR" "$WORK_DIR/data" "$WORK_DIR/objects" "$WORK_DIR/workspace" "$WORK_DIR/bin"
chmod 700 "$LOG_DIR" "$RUN_DIR"

RUN_ID=${RUN_ID:-$(python3 -c 'import secrets,time; print(time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())+"-"+secrets.token_hex(4))')}
COS_PREFIX="whalerein-e2e/attachment-cos/$RUN_ID"
echo "WORK_DIR=$WORK_DIR"
echo "RUN_ID=$RUN_ID"
echo "COS_PREFIX=$COS_PREFIX"

pick_port() {
    python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

ACCESS_PORT=${ACCESS_PORT:-$(pick_port)}
INTERNAL_PORT=${INTERNAL_PORT:-$(pick_port)}
MQTT_PORT=${MQTT_PORT:-$(pick_port)}
DSH_PORT=${DSH_PORT:-$(pick_port)}
if [ "$ACCESS_PORT" = "$INTERNAL_PORT" ] || [ "$ACCESS_PORT" = "$MQTT_PORT" ] ||
    [ "$ACCESS_PORT" = "$DSH_PORT" ] || [ "$INTERNAL_PORT" = "$MQTT_PORT" ] ||
    [ "$INTERNAL_PORT" = "$DSH_PORT" ] || [ "$MQTT_PORT" = "$DSH_PORT" ]; then
    die "selected ports are not distinct; set ACCESS_PORT/INTERNAL_PORT/MQTT_PORT/DSH_PORT"
fi
echo "PORTS access=$ACCESS_PORT internal=$INTERNAL_PORT mqtt=$MQTT_PORT dsh=$DSH_PORT"

# ---------------------------------------------------------------------------
# Build or validate the four binaries. Overrides let a CI job reuse built
# artifacts; the default builds from the checked-out tree.
# ---------------------------------------------------------------------------
build_logged() {
    name="$1"
    shift
    if ! "$@" >"$LOG_DIR/build-$name.log" 2>&1; then
        cat "$LOG_DIR/build-$name.log" >&2
        die "build failed: $name"
    fi
}

if [ -n "${ACCESS_BIN:-}" ]; then
    [ -x "$ACCESS_BIN" ] || die "ACCESS_BIN is not executable: $ACCESS_BIN"
else
    build_logged access go build -o "$WORK_DIR/bin/access" ./access/cmd/server
    ACCESS_BIN="$WORK_DIR/bin/access"
fi

if [ -n "${CLI_BIN:-}" ]; then
    [ -x "$CLI_BIN" ] || die "CLI_BIN is not executable: $CLI_BIN"
else
    build_logged cli cargo build -p whalerein-cli
    CLI_BIN="$REPO_ROOT/target/debug/whalerein"
fi

if [ -n "${RELAY_BIN:-}" ]; then
    [ -x "$RELAY_BIN" ] || die "RELAY_BIN is not executable: $RELAY_BIN"
else
    build_logged relay_host cargo build -p whalerein-hub-dsh --example relay_host
    RELAY_BIN="$REPO_ROOT/target/debug/examples/relay_host"
fi

build_logged cos_cleanup go build -o "$WORK_DIR/bin/cos_cleanup" ./tools/e2e/attachment-cos/cos_cleanup.go
COS_CLEANUP_BIN="$WORK_DIR/bin/cos_cleanup"

echo "BINARIES access=$ACCESS_BIN cli=$CLI_BIN relay=$RELAY_BIN cleanup=$COS_CLEANUP_BIN"

# Refuse to run against a reused prefix. A unique RUN_ID normally guarantees
# this; the check also catches an accidental RUN_ID override.
PREEXISTING=$("$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -delete=false) ||
    die "could not inspect the COS prefix"
echo "$PREEXISTING"
python3 - "$PREEXISTING" <<'PY'
import re, sys
match = re.search(r"\bOBJECTS=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS prefix state")
if int(match.group(1)) != 0:
    raise SystemExit("refusing to run: the COS prefix is not empty")
PY

# The prefix is now known-empty and therefore ours to delete on failure.
COS_OWNED=1

# ---------------------------------------------------------------------------
# Tokens and configs. Secrets live only in mode-600 files under WORK_DIR.
# ---------------------------------------------------------------------------
gen_token() {
    python3 -c 'import secrets; print(secrets.token_urlsafe(32))'
}

gen_hex() {
    python3 -c 'import secrets; print(secrets.token_hex(32))'
}

gen_b64() {
    python3 -c 'import base64,secrets; print(base64.b64encode(secrets.token_bytes(32)).decode())'
}

printf '%s\n' "$(gen_token)" >"$RUN_DIR/admin-token"
printf '%s\n' "$(gen_token)" >"$RUN_DIR/host-token"
printf '%s\n' "$(gen_token)" >"$RUN_DIR/internal-token"
printf '%s\n' "$(gen_token)" >"$RUN_DIR/mqtt-access-password"
printf '%s\n' "$(gen_b64)" >"$RUN_DIR/client-ref-key"
printf '%s\n' "$(gen_hex)" >"$RUN_DIR/host-key.hex"
chmod 600 "$RUN_DIR"/*

export WHALEREIN_ADMIN_TOKEN=$(cat "$RUN_DIR/admin-token")
export WHALEREIN_HOST_PROVISIONING_TOKEN=$(cat "$RUN_DIR/host-token")
export WHALEREIN_BROKER_PASSWORD=$(cat "$RUN_DIR/mqtt-access-password")
export WHALEREIN_INTERNAL_TOKEN=$(cat "$RUN_DIR/internal-token")
export WHALEREIN_CLIENT_REF_KEY=$(cat "$RUN_DIR/client-ref-key")
export WHALEREIN_S3_BUCKET="$COS_BUCKET"
export WHALEREIN_S3_REGION="$COS_REGION"
export WHALEREIN_S3_ACCESS_KEY_ID="$COS_SECRET_ID"
export WHALEREIN_S3_SECRET_ACCESS_KEY="$COS_SECRET_KEY"
if [ -n "$COS_SESSION_TOKEN" ]; then
    export WHALEREIN_S3_SESSION_TOKEN="$COS_SESSION_TOKEN"
fi

# Start from the repository example config and change only the local stack
# fields. S3 credentials stay as environment placeholders, so no secret is
# written to access.yaml.
python3 - "$REPO_ROOT/access/config.example.yaml" "$WORK_DIR/access.yaml" "$WORK_DIR" \
    "$ACCESS_PORT" "$INTERNAL_PORT" "$MQTT_PORT" "$COS_PREFIX" "$COS_ENDPOINT" <<'PY'
import pathlib
import sys

source, destination, work, access_port, internal_port, mqtt_port, prefix, endpoint = sys.argv[1:]
text = pathlib.Path(source).read_text()
work = pathlib.Path(work)
replacements = {
    'listen: "127.0.0.1:8080"': f'listen: "127.0.0.1:{access_port}"',
    'internal_listen: "127.0.0.1:8081"': f'internal_listen: "127.0.0.1:{internal_port}"',
    'public_url: "https://access.example.com"': f'public_url: "http://127.0.0.1:{access_port}"',
    'database_path: "${WHALEREIN_DATABASE_PATH:-/var/lib/whalerein/data/access.db}"':
        f'database_path: "{work}/data/access.db"',
    'url: "${WHALEREIN_BROKER_URL}"': f'url: "tcp://127.0.0.1:{mqtt_port}"',
    'public_url: "mqtts://access.example.com:443"': f'public_url: "mqtt://127.0.0.1:{mqtt_port}"',
    'backend: "access-http"': 'backend: "s3"',
    'enabled: false': 'enabled: true',
    'root_dir: "/var/lib/whalerein/payloads"': f'root_dir: "{work}/objects"',
    'endpoint: ""': f'endpoint: "{endpoint}"',
    'prefix: "whalerein-relay"': f'prefix: "{prefix}"',
}
for old, new in replacements.items():
    if old not in text:
        raise SystemExit(f"config example is missing expected line: {old}")
    text = text.replace(old, new, 1)
pathlib.Path(destination).write_text(text)
PY
chmod 600 "$WORK_DIR/access.yaml"

cat >"$WORK_DIR/client.toml" <<EOF
version = 1
service = "standalone"
data_dir = "$WORK_DIR/client"
EOF
chmod 600 "$WORK_DIR/client.toml"

cat >"$WORK_DIR/mosquitto.conf" <<EOF
allow_anonymous false
persistence false
max_packet_size 1048576
listener $MQTT_PORT 127.0.0.1
protocol mqtt
plugin $PLUGIN
plugin_opt_access_username access
plugin_opt_access_password_file $RUN_DIR/mqtt-access-password
plugin_opt_access_auth_url http://127.0.0.1:$INTERNAL_PORT/internal/broker/connect
plugin_opt_access_auth_token_file $RUN_DIR/internal-token
plugin_opt_auth_timeout_ms 500
plugin_opt_auth_workers 8
plugin_opt_policy_ttl_ms 15000
log_dest stdout
log_type error
log_type warning
log_type notice
connection_messages false
EOF
chmod 600 "$WORK_DIR/mosquitto.conf"

echo "CONFIG access=$WORK_DIR/access.yaml client=$WORK_DIR/client.toml"

# ---------------------------------------------------------------------------
# Deterministic non-image fixtures.
# ---------------------------------------------------------------------------
SMALL_BYTES=4096
LARGE_BYTES=$((9 * 1024 * 1024))
python3 - "$WORK_DIR/wr-e2e-small.txt" "$WORK_DIR/wr-e2e-large.txt" "$SMALL_BYTES" "$LARGE_BYTES" <<'PY'
import hashlib
import pathlib
import sys

small_path, large_path, small_size, large_size = sys.argv[1:]
small_size, large_size = int(small_size), int(large_size)

def fill(limit):
    data = bytearray()
    index = 0
    while len(data) < limit:
        data += (
            f"whalerein attachment e2e fixture line {index:010d} "
            "abcdefghijklmnopqrstuvwxyz 0123456789\n"
        ).encode()
        index += 1
    return bytes(data[:limit])

for path, size in ((small_path, small_size), (large_path, large_size)):
    payload = fill(size)
    pathlib.Path(path).write_bytes(payload)
    print(f"FIXTURE {pathlib.Path(path).name} bytes={size} sha256={hashlib.sha256(payload).hexdigest()}")
PY
SMALL_FILE="$WORK_DIR/wr-e2e-small.txt"
LARGE_FILE="$WORK_DIR/wr-e2e-large.txt"
SMALL_NAME="wr-e2e-small.txt"
LARGE_NAME="wr-e2e-large.txt"
SMALL_SHA=$(python3 - "$SMALL_FILE" <<'PY'
import hashlib, pathlib, sys
print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())
PY
)
LARGE_SHA=$(python3 - "$LARGE_FILE" <<'PY'
import hashlib, pathlib, sys
print(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest())
PY
)
SMALL_MIME=$(file -b --mime-type "$SMALL_FILE")
LARGE_MIME=$(file -b --mime-type "$LARGE_FILE")
echo "FIXTURE_MIME small=$SMALL_MIME large=$LARGE_MIME"
case "$SMALL_MIME" in image/*) die "small fixture was detected as an image";; esac
case "$LARGE_MIME" in image/*) die "large fixture was detected as an image";; esac
[ "$(wc -c <"$SMALL_FILE" | tr -d ' ')" = "$SMALL_BYTES" ] || die "small fixture size mismatch"
[ "$(wc -c <"$LARGE_FILE" | tr -d ' ')" = "$LARGE_BYTES" ] || die "large fixture size mismatch"

# ---------------------------------------------------------------------------
# Start Mosquitto and Access.
# ---------------------------------------------------------------------------
echo "== starting Mosquitto on $MQTT_PORT =="
nohup mosquitto -c "$WORK_DIR/mosquitto.conf" >"$LOG_DIR/mosquitto.log" 2>&1 &
MQTT_PID=$!

wait_tcp() {
    host="$1"
    port="$2"
    i=0
    while [ "$i" -lt 100 ]; do
        if python3 - "$host" "$port" <<'PY'
import socket
import sys
try:
    socket.create_connection((sys.argv[1], int(sys.argv[2])), 0.2).close()
except OSError:
    raise SystemExit(1)
PY
        then
            return 0
        fi
        kill -0 "$MQTT_PID" 2>/dev/null || return 1
        sleep 0.1
        i=$((i + 1))
    done
    return 1
}
wait_tcp 127.0.0.1 "$MQTT_PORT" || die "Mosquitto did not listen on $MQTT_PORT"

echo "== validating and starting Access on $ACCESS_PORT =="
"$ACCESS_BIN" -config "$WORK_DIR/access.yaml" -check-config \
    >"$LOG_DIR/access-check.log" 2>&1 ||
    { cat "$LOG_DIR/access-check.log" >&2; die "Access config check failed"; }
nohup "$ACCESS_BIN" -config "$WORK_DIR/access.yaml" >"$LOG_DIR/access.log" 2>&1 &
ACCESS_PID=$!

READY=0
i=0
while [ "$i" -lt 240 ]; do
    if curl -fsS --max-time 2 "http://127.0.0.1:$ACCESS_PORT/readyz" \
        >"$RUN_DIR/readyz.json" 2>/dev/null; then
        if python3 - "$RUN_DIR/readyz.json" <<'PY'
import json, sys
try:
    value = json.load(open(sys.argv[1]))
except Exception:
    raise SystemExit(1)
raise SystemExit(0 if value.get("status") == "ready" else 1)
PY
        then
            READY=1
            break
        fi
    fi
    kill -0 "$ACCESS_PID" 2>/dev/null || break
    sleep 0.25
    i=$((i + 1))
done
if [ "$READY" != 1 ]; then
    tail -20 "$LOG_DIR/access.log" >&2 || true
    die "Access did not become ready"
fi
echo "ACCESS_READY=1"

# ---------------------------------------------------------------------------
# Start isolated DSH Web with the bridge plugin.
# ---------------------------------------------------------------------------
echo "== installing and starting DSH on $DSH_PORT =="
export DSH_HOME="$WORK_DIR/dsh-home"
mkdir -p "$DSH_HOME"
dsh plugin --profile web add "$REPO_ROOT/host/adapters/dsh/plugin" \
    >"$LOG_DIR/dsh-install.log" 2>&1 ||
    { cat "$LOG_DIR/dsh-install.log" >&2; die "could not install the DSH bridge plugin"; }
nohup dsh --profile web --no-open --port "$DSH_PORT" >"$LOG_DIR/dsh.log" 2>&1 &
DSH_PID=$!

i=0
while [ "$i" -lt 240 ]; do
    if [ -f "$LOG_DIR/dsh.log" ] && grep -q '^dsh web: ' "$LOG_DIR/dsh.log"; then
        break
    fi
    kill -0 "$DSH_PID" 2>/dev/null || break
    sleep 0.25
    i=$((i + 1))
done
DSH_URL=$(sed -n 's/^dsh web: //p' "$LOG_DIR/dsh.log" | head -1)
[ -n "$DSH_URL" ] || die "DSH did not print its Web URL"
DSH_TOKEN=$(python3 - "$DSH_URL" <<'PY'
import sys
import urllib.parse
query = urllib.parse.parse_qs(urllib.parse.urlparse(sys.argv[1]).query)
token = query.get("token", [""])[0]
if not token:
    raise SystemExit("no token in DSH URL")
print(token)
PY
)
DSH_COOKIES="$RUN_DIR/dsh.cookies"
CONNECTED=0
i=0
while [ "$i" -lt 120 ]; do
    if curl -fsS --max-time 5 -o /dev/null -c "$DSH_COOKIES" \
        "http://127.0.0.1:$DSH_PORT/connect?token=$DSH_TOKEN&interactions=none" 2>/dev/null; then
        CONNECTED=1
        break
    fi
    kill -0 "$DSH_PID" 2>/dev/null || break
    sleep 0.25
    i=$((i + 1))
done
[ "$CONNECTED" = 1 ] || die "could not authenticate to DSH Web"
echo "DSH_READY=1"

# ---------------------------------------------------------------------------
# Start the Rust Host relay harness and pair the CLI.
# ---------------------------------------------------------------------------
echo "== starting the Host relay harness =="
HOST_ID="hub-cos-e2e"
WHALEREIN_HUB_STATE_DIR="$WORK_DIR/hoststate" \
    WHALEREIN_HUB_HOST_ID="$HOST_ID" \
    WHALEREIN_HUB_HOST_KEY_HEX="$(cat "$RUN_DIR/host-key.hex")" \
    WHALEREIN_HUB_MQTT="127.0.0.1:$MQTT_PORT" \
    WHALEREIN_HUB_MQTT_PASSWORD="$(cat "$RUN_DIR/host-token")" \
    WHALEREIN_HUB_PROVISIONING_TOKEN="$(cat "$RUN_DIR/admin-token")" \
    WHALEREIN_HUB_ACCESS="http://127.0.0.1:$ACCESS_PORT" \
    WHALEREIN_DSH_HOME="$DSH_HOME" \
    WHALEREIN_DSH_BUNDLE="$REPO_ROOT/host/adapters/dsh/plugin" \
    WHALEREIN_DSH_HUB_ID="$HOST_ID" \
    nohup "$RELAY_BIN" >"$LOG_DIR/host.log" 2>&1 &
HOST_PID=$!

i=0
while [ "$i" -lt 360 ]; do
    if [ -f "$LOG_DIR/host.log" ] && grep -q '^RELAY_READY=1' "$LOG_DIR/host.log"; then
        break
    fi
    kill -0 "$HOST_PID" 2>/dev/null || break
    sleep 0.25
    i=$((i + 1))
done
grep -q '^RELAY_READY=1' "$LOG_DIR/host.log" 2>/dev/null || die "Host relay harness did not become ready"
HOST_FINGERPRINT=$(sed -n 's/^FINGERPRINT=//p' "$LOG_DIR/host.log" | head -1)
ATTACHED_INSTANCE=$(sed -n 's/^ATTACHED_INSTANCE=//p' "$LOG_DIR/host.log" | head -1)
sed -n 's/^PAIRING_URI_0=//p' "$LOG_DIR/host.log" | head -1 >"$RUN_DIR/invitation.txt"
[ -s "$RUN_DIR/invitation.txt" ] || die "Host did not print a pairing invitation"
[ -n "$ATTACHED_INSTANCE" ] || die "Host did not report an attached DSH instance"
echo "HOST_READY=1 host=$HOST_ID instance=$ATTACHED_INSTANCE fingerprint=$HOST_FINGERPRINT"

run_cli() {
    spec="$1"
    shift
    "$CLI_BIN" --config "$WORK_DIR/client.toml" --secrets-dir "$WORK_DIR/client-secrets" \
        --json --yes "$@" >"$LOG_DIR/$spec.json" 2>"$LOG_DIR/$spec.err"
}

run_cli pair host connect --invite-stdin <"$RUN_DIR/invitation.txt" ||
    { cat "$LOG_DIR/pair.err" >&2; die "CLI pairing failed"; }
python3 - "$LOG_DIR/pair.json" "$HOST_FINGERPRINT" <<'PY'
import json, sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
if value.get("error"):
    raise SystemExit("CLI pairing returned an error")
if data.get("fingerprint") != sys.argv[2]:
    raise SystemExit("paired Host fingerprint does not match the harness fingerprint")
PY
echo "PAIRED=1"

run_cli create session create --host "$HOST_ID" --cwd "$WORK_DIR/workspace" ||
    { cat "$LOG_DIR/create.err" >&2; die "session create failed"; }
SID=$(python3 - "$LOG_DIR/create.json" <<'PY'
import json, sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
receipt = data.get("lifecycle_receipt") or {}
session = receipt.get("session_id")
if value.get("error") or not session:
    raise SystemExit("session create did not return a session id")
print(session)
PY
)
echo "SESSION=$SID"

NATIVE=""
i=0
while [ "$i" -lt 80 ]; do
    NATIVE=$(ls -td "$DSH_HOME"/sessions/*/session-* 2>/dev/null | head -1 | xargs -n 1 basename 2>/dev/null || true)
    [ -n "$NATIVE" ] && break
    sleep 0.25
    i=$((i + 1))
done
[ -n "$NATIVE" ] || die "could not find the native DSH session directory"
echo "NATIVE_SESSION=$NATIVE"

# ---------------------------------------------------------------------------
# Create real native DSH attachments with the raw uploadStream HTTP route.
# Without a mediaType query parameter DSH stores the bytes verbatim; the
# response is a receipt that session/prompt cites as a file part.
# ---------------------------------------------------------------------------
upload_file() {
    name="$1"
    file="$2"
    out="$3"
    curl -fsS --max-time 300 -b "$DSH_COOKIES" \
        -H 'content-type: application/octet-stream' \
        --data-binary "@$file" \
        "http://127.0.0.1:$DSH_PORT/api/session/uploadFileBinary?sessionId=$NATIVE&name=$name" \
        >"$out" || die "DSH upload failed: $name"
    python3 - "$out" "$name" "$file" <<'PY'
import hashlib, json, pathlib, sys
value = json.load(open(sys.argv[1]))
if not value.get("ok"):
    raise SystemExit(f"DSH upload rejected: {sys.argv[2]}")
body = value["value"]
payload = pathlib.Path(sys.argv[3]).read_bytes()
digest = hashlib.sha256(payload).hexdigest()
if body["file"]["name"] != sys.argv[2] or body["file"]["bytes"] != len(payload):
    raise SystemExit("DSH upload metadata mismatch")
if body["file"]["attachmentId"] != f"sha256:{digest}":
    raise SystemExit("DSH attachmentId is not the content digest")
PY
}

upload_file "$SMALL_NAME" "$SMALL_FILE" "$LOG_DIR/upload-small.json"
upload_file "$LARGE_NAME" "$LARGE_FILE" "$LOG_DIR/upload-large.json"
echo "DSH_ATTACHMENTS=2"

# One prompt cites both receipts. The model is asked not to read the files;
# only the committed user message and its attachment refs matter here.
python3 - "$LOG_DIR/upload-small.json" "$LOG_DIR/upload-large.json" "$NATIVE" \
    "$LOG_DIR/prompt.json" <<'PY'
import json
import secrets
import sys

small, large, native = sys.argv[1:4]
request_id = secrets.token_hex(16)
body = {
    "type": "client-request",
    "rpcId": request_id,
    "method": "session/prompt",
    "payload": {
        "args": {
            "request": {
                "requestId": request_id,
                "sessionId": native,
                "mode": "queue",
                "content": [
                    {
                        "type": "text",
                        "text": "Attachment e2e check. Reply OK only; do not read the attached files.",
                    },
                    {"type": "file", "receiptId": json.load(open(small))["value"]["receiptId"]},
                    {"type": "file", "receiptId": json.load(open(large))["value"]["receiptId"]},
                ],
            }
        }
    },
}
open(sys.argv[4], "w").write(json.dumps(body))
print(f"PROMPT_RPC={request_id}")
PY
curl -fsS --max-time 30 -b "$DSH_COOKIES" -H 'content-type: application/json' \
    --data-binary "@$LOG_DIR/prompt.json" \
    "http://127.0.0.1:$DSH_PORT/api/session/prompt" >"$LOG_DIR/prompt.out" ||
    die "DSH prompt failed"
python3 - "$LOG_DIR/prompt.out" <<'PY'
import json, sys
value = json.load(open(sys.argv[1]))
if not value.get("result", {}).get("ok"):
    raise SystemExit("DSH prompt was not accepted")
PY
echo "PROMPT_ACCEPTED=1"

history_ready() {
    python3 - "$LOG_DIR/history.json" "$SMALL_NAME" "$LARGE_NAME" "$SMALL_BYTES" "$LARGE_BYTES" <<'PY'
import json, sys
try:
    value = json.load(open(sys.argv[1]))
except Exception:
    raise SystemExit(1)
if value.get("error"):
    raise SystemExit(1)
attachments = {a.get("name"): a for a in (value.get("data") or {}).get("attachments", [])}
for name, size in ((sys.argv[2], int(sys.argv[4])), (sys.argv[3], int(sys.argv[5]))):
    item = attachments.get(name)
    if item is None or not item.get("available") or item.get("size") != size:
        raise SystemExit(1)
PY
}

READY=0
i=0
while [ "$i" -lt 120 ]; do
    if run_cli history session history "$SID" --host "$HOST_ID" --max-messages 20; then
        if history_ready; then
            READY=1
            break
        fi
    fi
    sleep 0.5
    i=$((i + 1))
done
[ "$READY" = 1 ] || die "history did not expose both attachments"
echo "HISTORY_READY=1"

python3 - "$LOG_DIR/history.json" "$SMALL_NAME" "$LARGE_NAME" "$RUN_DIR" <<'PY'
import json
import pathlib
import sys

history, small_name, large_name, run_dir = sys.argv[1:]
value = json.load(open(history))
attachments = {a["name"]: a for a in value["data"]["attachments"]}
for name in (small_name, large_name):
    item = attachments[name]
    pathlib.Path(run_dir, f"ref-{name}.txt").write_text(item["reference"])
    print(f"REF {name} size={item['size']} media_type={item['media_type']} available={item['available']}")
PY

# ---------------------------------------------------------------------------
# Download, verify bytes independently, and prove the Host object cache.
# ---------------------------------------------------------------------------
ACCESS_LOG="$LOG_DIR/access.log"
count_route() {
    method="$1"
    route="$2"
    python3 - "$ACCESS_LOG" "$method" "$route" <<'PY'
import json, sys
count = 0
try:
    lines = open(sys.argv[1], errors="replace")
except FileNotFoundError:
    lines = []
for line in lines:
    try:
        record = json.loads(line)
    except Exception:
        continue
    if record.get("method") == sys.argv[2] and record.get("route") == sys.argv[3]:
        count += 1
print(count)
PY
}

# The verify route is a separate pattern, so a plain route count must not fold
# verify POSTs into the reserve count. This counter additionally filters the
# response status, which is how the self-heal scenario proves a provider 404.
count_route_status() {
    method="$1"
    route="$2"
    status="$3"
    python3 - "$ACCESS_LOG" "$method" "$route" "$status" <<'PY'
import json, sys
count = 0
try:
    lines = open(sys.argv[1], errors="replace")
except FileNotFoundError:
    lines = []
for line in lines:
    try:
        record = json.loads(line)
    except Exception:
        continue
    if (record.get("method") == sys.argv[2] and record.get("route") == sys.argv[3]
            and str(record.get("status")) == sys.argv[4]):
        count += 1
print(count)
PY
}

wait_post_count() {
    expected="$1"
    i=0
    while [ "$i" -lt 80 ]; do
        if [ "$(count_route POST /v1/relay/objects)" -eq "$expected" ]; then
            return 0
        fi
        sleep 0.25
        i=$((i + 1))
    done
    return 1
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

download() {
    name="$1"
    source_file="$2"
    expected_size="$3"
    expected_sha="$4"
    destination="$5"
    log_name="$6"
    reference=$(cat "$RUN_DIR/ref-$name.txt")
    mkdir -p "$destination"
    run_cli "$log_name" session download "$reference" --host "$HOST_ID" --session "$SID" \
        --to "$destination" || { cat "$LOG_DIR/$log_name.err" >&2; die "download failed: $name"; }
    python3 - "$LOG_DIR/$log_name.json" "$name" "$expected_size" "$expected_sha" "$destination" <<'PY'
import json
import pathlib
import sys

value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
if value.get("error"):
    raise SystemExit(f"download returned an error for {sys.argv[2]}")
if data.get("name") != sys.argv[2] or data.get("bytes") != int(sys.argv[3]):
    raise SystemExit("download metadata mismatch")
if not data.get("verified") or data.get("sha256") != sys.argv[4]:
    raise SystemExit("download was not verified with the expected digest")
path = pathlib.Path(sys.argv[5], sys.argv[2])
if not path.is_file():
    raise SystemExit("download destination is missing")
PY
    actual_sha=$(sha256_file "$destination/$name")
    [ "$actual_sha" = "$expected_sha" ] || die "downloaded sha256 mismatch: $name"
    cmp -s "$source_file" "$destination/$name" || die "downloaded bytes differ: $name"
    echo "DOWNLOAD_OK name=$name bytes=$expected_size sha256=$actual_sha dir=$destination"
}

mkdir -p "$WORK_DIR/downloads/small-1" "$WORK_DIR/downloads/large-1" \
    "$WORK_DIR/downloads/small-2" "$WORK_DIR/downloads/large-2"

download "$SMALL_NAME" "$SMALL_FILE" "$SMALL_BYTES" "$SMALL_SHA" "$WORK_DIR/downloads/small-1" download-small-1
wait_post_count 1 || die "small download did not create exactly one relay object"
echo "CACHE_MISS small POSTS=1"

download "$LARGE_NAME" "$LARGE_FILE" "$LARGE_BYTES" "$LARGE_SHA" "$WORK_DIR/downloads/large-1" download-large-1
wait_post_count 2 || die "large download did not create exactly one more relay object"
echo "CACHE_MISS large POSTS=2"

BEFORE=$(count_route POST /v1/relay/objects)
download "$SMALL_NAME" "$SMALL_FILE" "$SMALL_BYTES" "$SMALL_SHA" "$WORK_DIR/downloads/small-2" download-small-2
sleep 1.5
AFTER=$(count_route POST /v1/relay/objects)
[ "$BEFORE" = "$AFTER" ] || die "second small download created another Access object (cache miss)"
echo "CACHE_HIT small POSTS=$AFTER"

BEFORE=$(count_route POST /v1/relay/objects)
download "$LARGE_NAME" "$LARGE_FILE" "$LARGE_BYTES" "$LARGE_SHA" "$WORK_DIR/downloads/large-2" download-large-2
sleep 1.5
AFTER=$(count_route POST /v1/relay/objects)
[ "$BEFORE" = "$AFTER" ] || die "second large download created another Access object (cache miss)"
echo "CACHE_HIT large POSTS=$AFTER"

POSTS=$(count_route POST /v1/relay/objects)
GETS=$(count_route GET "/v1/relay/objects/{object_id}")
VERIFY_POSTS=$(count_route POST "/v1/relay/objects/{object_id}/verify")
VERIFY_OK=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 204)
VERIFY_MISS=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 404)
[ "$POSTS" -eq 2 ] || die "expected 2 object reservations, observed $POSTS"
[ "$GETS" -ge 4 ] || die "expected at least 4 signed download plans, observed $GETS"
# Every cache hit verifies the provider object through its own route. A verify
# POST must never be counted as a reserve; the reserve count above stays 2.
[ "$VERIFY_POSTS" -eq 2 ] || die "expected one verify request per cache hit, observed $VERIFY_POSTS"
[ "$VERIFY_OK" -eq 2 ] || die "expected two successful provider verifies, observed $VERIFY_OK"
[ "$VERIFY_MISS" -eq 0 ] || die "unexpected provider verify miss before self-heal: $VERIFY_MISS"
echo "ACCESS_COUNTS posts=$POSTS verify_204=$VERIFY_OK verify_404=$VERIFY_MISS download_plans=$GETS"

# ---------------------------------------------------------------------------
# Inspect the Access rows for part counts and ciphertext totals.
# ---------------------------------------------------------------------------
python3 - "$WORK_DIR/data/access.db" "$WORK_DIR/run/ciphertext-bytes.txt" "$SMALL_BYTES" "$LARGE_BYTES" "$RUN_DIR" <<'PY'
import json
import pathlib
import sqlite3
import sys

database, byte_file, small_plain, large_plain, run_dir = sys.argv[1:]
small_plain, large_plain = int(small_plain), int(large_plain)
connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True)
rows = list(connection.execute(
    "SELECT object_id, state, length_bytes, digest, upload_key, part_manifest "
    "FROM temporary_ciphertext_objects ORDER BY created_at"
))
if len(rows) != 2:
    raise SystemExit(f"expected 2 COS objects, found {len(rows)}")
small = None
large = None
total = 0
for object_id, state, length_bytes, digest, upload_key, manifest in rows:
    manifest = json.loads(manifest)
    parts = manifest.get("parts") or []
    if state != "ready":
        raise SystemExit(f"object {object_id} is not ready")
    if not digest or len(digest) != 32:
        raise SystemExit(f"object {object_id} has no ciphertext digest")
    if sum(int(part["bytes"]) for part in parts) != length_bytes:
        raise SystemExit(f"object {object_id} part sizes do not sum to length")
    total += length_bytes
    if length_bytes < 8 * 1024 * 1024:
        small = (object_id, length_bytes, parts, upload_key)
    else:
        large = (object_id, length_bytes, parts, upload_key)
if small is None or large is None:
    raise SystemExit("could not identify the small and large objects")
if len(small[2]) != 1:
    raise SystemExit(f"small object used {len(small[2])} part(s), expected 1")
if len(large[2]) != 2:
    raise SystemExit(f"large object used {len(large[2])} part(s), expected 2")
if int(large[2][0]["bytes"]) != 8 * 1024 * 1024:
    raise SystemExit("large object's first part is not the 8 MiB boundary")
if total <= large_plain:
    raise SystemExit("ciphertext total is not larger than the large plaintext")
pathlib.Path(byte_file).write_text(str(total))
run = pathlib.Path(run_dir)
for name, value, filename in (
    ("small-object-id", small[0], "small-object-id.txt"),
    ("small-upload-key", small[3], "small-upload-key.txt"),
    ("small-ciphertext-bytes", small[1], "small-ciphertext-bytes.txt"),
    ("large-object-id", large[0], "large-object-id.txt"),
    ("large-upload-key", large[3], "large-upload-key.txt"),
    ("large-ciphertext-bytes", large[1], "large-ciphertext-bytes.txt"),
):
    if not value:
        raise SystemExit(f"{name} is empty")
    (run / filename).write_text(str(value))
print(f"OBJECT small id={small[0]} parts={len(small[2])} ciphertext_bytes={small[1]}")
print(f"OBJECT large id={large[0]} parts={len(large[2])} ciphertext_bytes={large[1]}")
print(f"CIPHERTEXT_TOTAL={total}")
PY

# Prove the provider really holds exactly the two reported ciphertext objects.
EXPECTED_CIPHERTEXT=$(cat "$RUN_DIR/ciphertext-bytes.txt")
S3_LIST=$("$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -delete=false) ||
    die "could not list COS objects"
echo "$S3_LIST"
python3 - "$S3_LIST" "$EXPECTED_CIPHERTEXT" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+) BYTES=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS object list")
if int(match.group(1)) != 2:
    raise SystemExit(f"expected 2 COS objects, found {match.group(1)}")
if int(match.group(2)) != int(sys.argv[2]):
    raise SystemExit("COS ciphertext bytes do not match the Access rows")
PY
echo "COS_OBJECTS=2"

# ---------------------------------------------------------------------------
# Self-heal: delete the small attachment's committed provider object key
# out-of-band, then download the same sealed reference again. Access verifies
# through HeadObject, answers 404, the Host invalidates its durable cache row
# and re-materializes the attachment with a new reservation/PUT/finish.
# ---------------------------------------------------------------------------
SMALL_OID=$(cat "$RUN_DIR/small-object-id.txt")
SMALL_KEY=$(cat "$RUN_DIR/small-upload-key.txt")
SMALL_CT=$(cat "$RUN_DIR/small-ciphertext-bytes.txt")
LARGE_CT=$(cat "$RUN_DIR/large-ciphertext-bytes.txt")

VERIFY_404_BEFORE=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 404)
VERIFY_204_BEFORE=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 204)
POSTS_BEFORE_HEAL=$(count_route POST /v1/relay/objects)
[ "$VERIFY_404_BEFORE" -eq 0 ] || die "unexpected verify miss before self-heal: $VERIFY_404_BEFORE"
[ "$VERIFY_204_BEFORE" -eq 2 ] || die "expected two successful cache-hit verifies, observed $VERIFY_204_BEFORE"
[ "$POSTS_BEFORE_HEAL" -eq 2 ] || die "expected 2 reservations before self-heal, observed $POSTS_BEFORE_HEAL"

echo "== self-heal: deleting the small attachment COS key out-of-band =="
"$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -key "$SMALL_KEY" -delete=true ||
    die "could not delete the small attachment COS key"
if "$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -key "$SMALL_KEY" -delete=false >/dev/null 2>&1; then
    die "the deleted COS key is still listed"
fi
S3_AFTER_DELETE=$("$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -delete=false) ||
    die "could not list COS objects after the out-of-band delete"
echo "$S3_AFTER_DELETE"
python3 - "$S3_AFTER_DELETE" "$LARGE_CT" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+) BYTES=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse COS object list after delete")
if int(match.group(1)) != 1:
    raise SystemExit(f"expected the large object to remain, found {match.group(1)} objects")
if int(match.group(2)) != int(sys.argv[2]):
    raise SystemExit("remaining COS bytes are not the large ciphertext object")
PY
echo "COS_OUT_OF_BAND_DELETE objects=1"

mkdir -p "$WORK_DIR/downloads/small-heal" "$WORK_DIR/downloads/small-heal-2"
download "$SMALL_NAME" "$SMALL_FILE" "$SMALL_BYTES" "$SMALL_SHA" \
    "$WORK_DIR/downloads/small-heal" download-small-heal
wait_post_count 3 || die "self-heal download did not create exactly one replacement relay object"
sleep 1.5
POSTS_AFTER_HEAL=$(count_route POST /v1/relay/objects)
VERIFY_404_AFTER=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 404)
VERIFY_204_AFTER=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 204)
[ "$POSTS_AFTER_HEAL" -eq 3 ] || die "expected 3 reservations after self-heal, observed $POSTS_AFTER_HEAL"
[ $((VERIFY_404_AFTER - VERIFY_404_BEFORE)) -eq 1 ] ||
    die "expected exactly one new verify 404, observed $((VERIFY_404_AFTER - VERIFY_404_BEFORE))"
[ "$VERIFY_204_AFTER" -eq "$VERIFY_204_BEFORE" ] ||
    die "the self-heal download used a verified cache hit instead of a miss"

NEW_OID=$(python3 - "$WORK_DIR/data/access.db" "$SMALL_OID" "$SMALL_CT" <<'PY'
import sqlite3
import sys

database, old_id, small_len = sys.argv[1], sys.argv[2], int(sys.argv[3])
connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True)
rows = list(connection.execute(
    "SELECT object_id, state, length_bytes, upload_key "
    "FROM temporary_ciphertext_objects WHERE length_bytes = ?", (small_len,)
))
if len(rows) != 2:
    raise SystemExit(f"expected the superseded and replacement small rows, found {len(rows)}")
old = [row for row in rows if row[0] == old_id]
new = [row for row in rows if row[0] != old_id]
if len(old) != 1 or len(new) != 1:
    raise SystemExit("could not separate the superseded small row from its replacement")
if new[0][1] != "ready" or not new[0][3]:
    raise SystemExit("the replacement small object is not ready or has no provider key")
print(new[0][0])
PY
) || die "could not identify the replacement object"
[ "$NEW_OID" != "$SMALL_OID" ] || die "self-heal reused the dead object id"
NEW_KEY=$(python3 - "$WORK_DIR/data/access.db" "$NEW_OID" <<'PY'
import sqlite3
import sys
connection = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
row = connection.execute(
    "SELECT upload_key FROM temporary_ciphertext_objects WHERE object_id = ?", (sys.argv[2],)
).fetchone()
if row is None or not row[0]:
    raise SystemExit("the replacement object has no provider key")
print(row[0])
PY
) || die "could not read the replacement provider key"
echo "SELF_HEAL verify_404=1 new_posts=$POSTS_AFTER_HEAL old_object_id=$SMALL_OID new_object_id=$NEW_OID sha256=$SMALL_SHA"

# The provider now holds the replacement ciphertext and never the dead key.
"$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -key "$NEW_KEY" -delete=false >/dev/null ||
    die "the replacement COS key is not present"
if "$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -key "$SMALL_KEY" -delete=false >/dev/null 2>&1; then
    die "the dead COS key reappeared after self-heal"
fi

# A further open with the same sealed reference must hit the replacement cache.
BEFORE=$(count_route POST /v1/relay/objects)
download "$SMALL_NAME" "$SMALL_FILE" "$SMALL_BYTES" "$SMALL_SHA" \
    "$WORK_DIR/downloads/small-heal-2" download-small-heal-2
sleep 1.5
AFTER=$(count_route POST /v1/relay/objects)
[ "$BEFORE" = "$AFTER" ] || die "the healed attachment was not cached (new reservation observed)"
VERIFY_204_HIT=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 204)
[ "$VERIFY_204_HIT" -eq $((VERIFY_204_BEFORE + 1)) ] ||
    die "the healed cache hit did not verify the replacement object"
echo "SELF_HEAL_CACHE_HIT posts=$AFTER verify_204=$VERIFY_204_HIT"

# ---------------------------------------------------------------------------
# Final accounting: three Access rows exist (the superseded small row and its
# replacement plus the unchanged large row), while COS holds exactly the two
# live ciphertext objects. The superseded row stays until Access retention and
# is no longer referenced by the Host cache.
# ---------------------------------------------------------------------------
python3 - "$WORK_DIR/data/access.db" "$SMALL_OID" "$SMALL_KEY" "$NEW_OID" "$NEW_KEY" \
    "$SMALL_CT" "$LARGE_CT" "$RUN_DIR/provider-ciphertext-bytes.txt" <<'PY'
import json
import pathlib
import sqlite3
import sys

database, old_id, old_key, new_id, new_key, small_ct, large_ct, byte_file = sys.argv[1:]
small_ct, large_ct = int(small_ct), int(large_ct)
connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True)
rows = list(connection.execute(
    "SELECT object_id, state, length_bytes, digest, upload_key, part_manifest "
    "FROM temporary_ciphertext_objects ORDER BY created_at, rowid"
))
if len(rows) != 3:
    raise SystemExit(f"expected 3 Access rows after self-heal, found {len(rows)}")
if old_key == new_key:
    raise SystemExit("the superseded and replacement provider keys are identical")
by_id = {}
for object_id, state, length_bytes, digest, upload_key, manifest in rows:
    manifest = json.loads(manifest)
    parts = manifest.get("parts") or []
    if state != "ready":
        raise SystemExit(f"object {object_id} is not ready")
    if not digest or len(digest) != 32:
        raise SystemExit(f"object {object_id} has no ciphertext digest")
    if sum(int(part["bytes"]) for part in parts) != length_bytes:
        raise SystemExit(f"object {object_id} part sizes do not sum to length")
    by_id[object_id] = (length_bytes, parts, upload_key)
if old_id not in by_id or new_id not in by_id:
    raise SystemExit("a small object row is missing")
if by_id[old_id][0] != small_ct or by_id[new_id][0] != small_ct:
    raise SystemExit("small ciphertext lengths changed")
if by_id[old_id][2] != old_key or by_id[new_id][2] != new_key:
    raise SystemExit("provider keys do not match the expected object rows")
if len(by_id[old_id][1]) != 1 or len(by_id[new_id][1]) != 1:
    raise SystemExit("a small object did not use one part")
large = [key for key, value in by_id.items() if value[0] >= 8 * 1024 * 1024]
if len(large) != 1:
    raise SystemExit(f"expected one large object row, found {len(large)}")
large_id = large[0]
large_parts = by_id[large_id][1]
if len(large_parts) != 2 or int(large_parts[0]["bytes"]) != 8 * 1024 * 1024:
    raise SystemExit("large object parts are not the expected 8 MiB split")
if by_id[large_id][0] != large_ct:
    raise SystemExit("large ciphertext length changed")
provider_total = by_id[new_id][0] + by_id[large_id][0]
pathlib.Path(byte_file).write_text(str(provider_total))
print(f"OBJECT superseded id={old_id} ciphertext_bytes={by_id[old_id][0]}")
print(f"OBJECT replacement id={new_id} ciphertext_bytes={by_id[new_id][0]}")
print(f"OBJECT large id={large_id} ciphertext_bytes={by_id[large_id][0]}")
print(f"ACCESS_ROWS=3 LIVE_CIPHERTEXT_TOTAL={provider_total}")
PY

EXPECTED_PROVIDER_CIPHERTEXT=$(cat "$RUN_DIR/provider-ciphertext-bytes.txt")
S3_FINAL=$("$COS_CLEANUP_BIN" -prefix "$COS_PREFIX" -delete=false) ||
    die "could not list COS objects after self-heal"
echo "$S3_FINAL"
python3 - "$S3_FINAL" "$EXPECTED_PROVIDER_CIPHERTEXT" <<'PY'
import re
import sys
match = re.search(r"OBJECTS=(\d+) BYTES=(\d+)", sys.argv[1])
if match is None:
    raise SystemExit("could not parse the final COS object list")
if int(match.group(1)) != 2:
    raise SystemExit(f"expected 2 live COS objects, found {match.group(1)}")
if int(match.group(2)) != int(sys.argv[2]):
    raise SystemExit("COS ciphertext bytes do not match the live Access rows")
PY
echo "COS_OBJECTS_AFTER_HEAL=2"

POSTS=$(count_route POST /v1/relay/objects)
GETS=$(count_route GET "/v1/relay/objects/{object_id}")
VERIFY_404=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 404)
VERIFY_204=$(count_route_status POST "/v1/relay/objects/{object_id}/verify" 204)
[ "$POSTS" -eq 3 ] || die "expected 3 object reservations after self-heal, observed $POSTS"
[ "$GETS" -ge 6 ] || die "expected at least 6 signed download plans, observed $GETS"
[ "$VERIFY_404" -eq 1 ] || die "expected exactly one verify 404, observed $VERIFY_404"
[ "$VERIFY_204" -eq 3 ] || die "expected three successful verifies, observed $VERIFY_204"
echo "ACCESS_COUNTS_FINAL posts=$POSTS verify_204=$VERIFY_204 verify_404=$VERIFY_404 download_plans=$GETS"

echo "E2E_ATTACHMENT_COS_OK small_sha256=$SMALL_SHA large_sha256=$LARGE_SHA self_heal=1"
# EXIT trap stops the stack, proves every process stopped and deletes the
# run-scoped COS prefix.