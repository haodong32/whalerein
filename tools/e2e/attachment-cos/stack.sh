#!/usr/bin/env bash
# shellcheck disable=SC2034  # globals are shared across sourced files
# Stack lifecycle for the WhaleRein attachment object E2E harness.
#
# Sourced by run.sh after lib.sh. This file owns disposable stack setup,
# deterministic fixtures, CLI calls and the restart helpers used by scenarios.

# ---------------------------------------------------------------------------
# Run identity and disposable paths.
# ---------------------------------------------------------------------------
prepare_work_dir() {
    if [ -n "${WORK_DIR:-}" ]; then
        mkdir -p "$WORK_DIR"
    else
        WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/whalerein-attachment-e2e.XXXXXX")
    fi
    chmod 700 "$WORK_DIR"
    LOG_DIR="$WORK_DIR/logs"
    RUN_DIR="$WORK_DIR/run"
    mkdir -p "$LOG_DIR" "$RUN_DIR" "$WORK_DIR/data" "$WORK_DIR/objects" \
        "$WORK_DIR/workspace" "$WORK_DIR/bin" "$WORK_DIR/host-tmp" \
        "$WORK_DIR/dsh-home" "$WORK_DIR/downloads"
    chmod 700 "$LOG_DIR" "$RUN_DIR" "$WORK_DIR/host-tmp"
    if [ -e "$WORK_DIR/data/access.db" ]; then
        die "WORK_DIR already contains an Access database; use a fresh directory"
    fi
    RUN_ID=${RUN_ID:-$(python3 -c 'import secrets,time; print(time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())+"-"+secrets.token_hex(4))')}
    COS_PREFIX="whalerein-e2e/attachment-cos/$RUN_ID"
    HOST_ID=${HOST_ID:-"hub-attachment-e2e"}
    e2e_log "WORK_DIR=$WORK_DIR"
    e2e_log "RUN_ID=$RUN_ID"
    e2e_log "BACKEND=${E2E_MODE:-$E2E_BACKEND}"
    if [ "${E2E_STORAGE_BACKEND:-}" = s3 ]; then
        e2e_log "COS_PREFIX=$COS_PREFIX"
    fi
}

# ---------------------------------------------------------------------------
# Deterministic fixtures.
# ---------------------------------------------------------------------------
write_text_fixture() {
    local path="$1" size="$2"
    python3 - "$path" "$size" <<'PY'
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
limit = int(sys.argv[2])
data = bytearray()
index = 0
while len(data) < limit:
    data += (
        f"whalerein attachment e2e fixture line {index:010d} "
        "abcdefghijklmnopqrstuvwxyz 0123456789\n"
    ).encode()
    index += 1
path.write_bytes(bytes(data[:limit]))
PY
}

write_png_fixture() {
    local path="$1"
    python3 - "$path" <<'PY'
import pathlib
import struct
import sys
import zlib

width = height = 64
# Deterministic RGB gradient with an alpha channel: 64x64 RGBA.
rows = bytearray()
for y in range(height):
    rows.append(0)
    for x in range(width):
        rows += bytes(((x * 4) % 256, (y * 4) % 256, ((x ^ y) * 3) % 256, 255))

def chunk(kind, payload):
    return (
        struct.pack(">I", len(payload))
        + kind
        + payload
        + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
    )

png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(bytes(rows), 9))
png += chunk(b"IEND", b"")
pathlib.Path(sys.argv[1]).write_bytes(png)
PY
}

fixture_meta() {
    local path="$1"
    python3 - "$path" <<'PY'
import hashlib
import pathlib
import sys
payload = pathlib.Path(sys.argv[1]).read_bytes()
print(f"{len(payload)} {hashlib.sha256(payload).hexdigest()}")
PY
}

# ---------------------------------------------------------------------------
# Binaries and broker plugin. The plugin is compiled into the run directory so
# concurrent runs never share one mutable .so.
# ---------------------------------------------------------------------------
build_broker_plugin() {
    local output="$WORK_DIR/bin/whalerein.so"
    if [ -n "${MOSQUITTO_PLUGIN:-}" ]; then
        [ -f "$MOSQUITTO_PLUGIN" ] || die "MOSQUITTO_PLUGIN does not exist: $MOSQUITTO_PLUGIN"
        cp "$MOSQUITTO_PLUGIN" "$output"
    else
        local include="${MOSQUITTO_INCLUDE:-/usr/include}"
        if [ "$(uname -s)" = Darwin ] && command -v brew >/dev/null 2>&1; then
            include="$(brew --prefix)/include"
        fi
        local -a cflags=(-O2 -Wall -Wextra -Werror -fPIC -std=c11 -D_POSIX_C_SOURCE=200809L -D_DEFAULT_SOURCE)
        local -a ldflags=(-shared -pthread)
        [ "$(uname -s)" = Darwin ] && ldflags=(-shared -pthread -undefined dynamic_lookup)
        if ! cc "${cflags[@]}" -I"$include" "${ldflags[@]}" \
            -o "$output" "$REPO_ROOT/deploy/mosquitto/plugin/whalerein.c" \
            >"$LOG_DIR/build-plugin.log" 2>&1; then
            if [ -f "$REPO_ROOT/deploy/mosquitto/plugin/whalerein.so" ]; then
                e2e_note "could not compile the broker plugin; copying the checked-in .so into this run"
                cp "$REPO_ROOT/deploy/mosquitto/plugin/whalerein.so" "$output"
            else
                cat "$LOG_DIR/build-plugin.log" >&2
                die "could not build the Mosquitto plugin; install broker headers or set MOSQUITTO_PLUGIN"
            fi
        fi
    fi
    [ -f "$output" ] || die "broker plugin is missing: $output"
    chmod 700 "$output"
    BROKER_PLUGIN="$output"
    e2e_log "BROKER_PLUGIN=$BROKER_PLUGIN sha256=$(sha256_file "$BROKER_PLUGIN")"
}

build_logged() {
    local name="$1"
    shift
    if ! "$@" >"$LOG_DIR/build-$name.log" 2>&1; then
        cat "$LOG_DIR/build-$name.log" >&2
        die "build failed: $name"
    fi
}

build_binaries() {
    if [ "${WHALEREIN_E2E_NO_BUILD:-0}" = 1 ]; then
        [ -n "${ACCESS_BIN:-}" ] || die "WHALEREIN_E2E_NO_BUILD=1 requires ACCESS_BIN"
        [ -n "${CLI_BIN:-}" ] || die "WHALEREIN_E2E_NO_BUILD=1 requires CLI_BIN"
        [ -n "${RELAY_BIN:-}" ] || die "WHALEREIN_E2E_NO_BUILD=1 requires RELAY_BIN"
        [ -x "$ACCESS_BIN" ] || die "ACCESS_BIN is not executable: $ACCESS_BIN"
        [ -x "$CLI_BIN" ] || die "CLI_BIN is not executable: $CLI_BIN"
        [ -x "$RELAY_BIN" ] || die "RELAY_BIN is not executable: $RELAY_BIN"
    else
        build_logged access go build -o "$WORK_DIR/bin/access" ./access/cmd/server
        ACCESS_BIN="$WORK_DIR/bin/access"
        build_logged cli cargo build -p whalerein-cli
        CLI_BIN="$REPO_ROOT/target/debug/whalerein"
        build_logged relay_host cargo build -p whalerein-hub-dsh --example relay_host
        RELAY_BIN="$REPO_ROOT/target/debug/examples/relay_host"
    fi
    record_binary access "$ACCESS_BIN"
    record_binary cli "$CLI_BIN"
    record_binary relay "$RELAY_BIN"
    record_binary broker_plugin "$BROKER_PLUGIN"
    if [ "${E2E_STORAGE_BACKEND:-}" = s3 ]; then
        build_logged cos_cleanup go build -o "$WORK_DIR/bin/cos_cleanup" ./tools/e2e/attachment-cos/cos_cleanup.go
        COS_CLEANUP_BIN="$WORK_DIR/bin/cos_cleanup"
        record_binary cos_cleanup "$COS_CLEANUP_BIN"
    fi
    e2e_log "BINARIES access=$ACCESS_BIN cli=$CLI_BIN relay=$RELAY_BIN"
}

# ---------------------------------------------------------------------------
# Access configuration. Every scenario that needs a different lifecycle value
# re-renders this file and restarts Access.
# ---------------------------------------------------------------------------
CFG_BACKEND=""
CFG_RETENTION="24h"
CFG_CLEANUP="1s"
CFG_PRESIGN="10m"
CFG_MAX_OBJECT="33558528"
CFG_UPLOAD_TIMEOUT="2m"
CFG_FORCE_PATH_STYLE=0

render_access_config() {
    CFG_BACKEND="$1"
    CFG_RETENTION="${2:-$CFG_RETENTION}"
    CFG_CLEANUP="${3:-$CFG_CLEANUP}"
    CFG_PRESIGN="${4:-$CFG_PRESIGN}"
    CFG_MAX_OBJECT="${5:-$CFG_MAX_OBJECT}"
    CFG_UPLOAD_TIMEOUT="${6:-$CFG_UPLOAD_TIMEOUT}"
    CFG_FORCE_PATH_STYLE="${7:-0}"
    python3 - "$REPO_ROOT/access/config.example.yaml" "$WORK_DIR/access.yaml" "$WORK_DIR" \
        "$ACCESS_PORT" "$INTERNAL_PORT" "$MQTT_PORT" "$COS_PREFIX" "$COS_ENDPOINT" \
        "$CFG_BACKEND" "$CFG_RETENTION" "$CFG_CLEANUP" "$CFG_PRESIGN" "$CFG_MAX_OBJECT" \
        "$CFG_UPLOAD_TIMEOUT" "$CFG_FORCE_PATH_STYLE" <<'PY'
import pathlib
import sys

(source, destination, work, access_port, internal_port, mqtt_port, prefix,
 endpoint, backend, retention, cleanup, presign, max_object, upload_timeout,
 force_path_style) = sys.argv[1:]
text = pathlib.Path(source).read_text()
replacements = {
    'listen: "127.0.0.1:8080"': f'listen: "127.0.0.1:{access_port}"',
    'internal_listen: "127.0.0.1:8081"': f'internal_listen: "127.0.0.1:{internal_port}"',
    'public_url: "https://access.example.com"': f'public_url: "http://127.0.0.1:{access_port}"',
    'database_path: "${WHALEREIN_DATABASE_PATH:-/var/lib/whalerein/data/access.db}"':
        f'database_path: "{work}/data/access.db"',
    'url: "${WHALEREIN_BROKER_URL}"': f'url: "tcp://127.0.0.1:{mqtt_port}"',
    'public_url: "mqtts://access.example.com:443"': f'public_url: "mqtt://127.0.0.1:{mqtt_port}"',
    'backend: "access-http"': f'backend: "{backend}"',
    'enabled: false': 'enabled: true',
    'root_dir: "/var/lib/whalerein/payloads"': f'root_dir: "{work}/objects"',
    'endpoint: ""': f'endpoint: "{endpoint}"',
    'prefix: "whalerein-relay"': f'prefix: "{prefix}"',
    '  retention: 24h': f'  retention: {retention}',
    'cleanup_interval: 30s': f'cleanup_interval: {cleanup}',
    'presign_ttl: 10m': f'presign_ttl: {presign}',
    'upload_timeout: 2m': f'upload_timeout: {upload_timeout}',
    'max_object_bytes: 16777216': f'max_object_bytes: {max_object}',
    'max_host_bytes: 268435456': 'max_host_bytes: 2147483648',
    'max_node_bytes: 1073741824': 'max_node_bytes: 4294967296',
    'free_space_reserve_bytes: 1073741824': 'free_space_reserve_bytes: 1048576',
}
if force_path_style == "1":
    replacements['force_path_style: false'] = 'force_path_style: true'
for old, new in replacements.items():
    if old not in text:
        raise SystemExit(f"config example is missing expected line: {old}")
    text = text.replace(old, new, 1)
pathlib.Path(destination).write_text(text)
PY
    chmod 600 "$WORK_DIR/access.yaml"
}

write_client_config() {
    local device="$1"
    cat >"$WORK_DIR/client-$device.toml" <<EOF
version = 1
service = "standalone"
data_dir = "$WORK_DIR/client-$device"
EOF
    chmod 600 "$WORK_DIR/client-$device.toml"
    mkdir -p "$WORK_DIR/client-$device" "$WORK_DIR/secrets-$device"
    chmod 700 "$WORK_DIR/client-$device" "$WORK_DIR/secrets-$device"
}

write_mosquitto_config() {
    cat >"$WORK_DIR/mosquitto.conf" <<EOF
allow_anonymous false
persistence false
max_packet_size 1048576
listener $MQTT_PORT 127.0.0.1
protocol mqtt
plugin $BROKER_PLUGIN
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
}

# ---------------------------------------------------------------------------
# Tokens. Secrets live only in mode-600 files under the disposable run.
# ---------------------------------------------------------------------------
write_tokens() {
    python3 - "$RUN_DIR" <<'PY'
import base64
import pathlib
import secrets
import sys

run = pathlib.Path(sys.argv[1])
values = {
    "admin-token": secrets.token_urlsafe(32),
    "host-token": secrets.token_urlsafe(32),
    "internal-token": secrets.token_urlsafe(32),
    "mqtt-access-password": secrets.token_urlsafe(32),
    "client-ref-key": base64.b64encode(secrets.token_bytes(32)).decode(),
    "host-key.hex": secrets.token_hex(32),
}
for name, value in values.items():
    path = run / name
    path.write_text(value + "\n")
    path.chmod(0o600)
PY
}

read_token() {
    tr -d '\n' <"$RUN_DIR/$1"
}

# ---------------------------------------------------------------------------
# Process startup. Each service runs in its own process group.
# ---------------------------------------------------------------------------
ACCESS_PID=""
MQTT_PID=""
DSH_PID=""
HOST_PID=""
ACCESS_LOG=""
HOST_LOG=""
HOST_EXTRA_ENV=()

access_env() {
    # Only Access receives the S3 credentials (and only in s3 mode). They are
    # never exported into the harness environment.
    local -a envs=(
        "WHALEREIN_ADMIN_TOKEN=$(read_token admin-token)"
        "WHALEREIN_HOST_PROVISIONING_TOKEN=$(read_token host-token)"
        "WHALEREIN_BROKER_PASSWORD=$(read_token mqtt-access-password)"
        "WHALEREIN_INTERNAL_TOKEN=$(read_token internal-token)"
        "WHALEREIN_CLIENT_REF_KEY=$(read_token client-ref-key)"
        "WHALEREIN_DATABASE_PATH=$WORK_DIR/data/access.db"
    )
    if [ "${E2E_STORAGE_BACKEND:-}" = s3 ]; then
        envs+=(
            "WHALEREIN_S3_BUCKET=$COS_BUCKET"
            "WHALEREIN_S3_REGION=$COS_REGION"
            "WHALEREIN_S3_ACCESS_KEY_ID=${E2E_COS_SECRET_ID:-}"
            "WHALEREIN_S3_SECRET_ACCESS_KEY=${E2E_COS_SECRET_KEY:-}"
            "WHALEREIN_S3_SESSION_TOKEN=${E2E_COS_SESSION_TOKEN:-}"
        )
    fi
    printf '%s\n' "${envs[@]}"
}

start_access_once() {
    render_access_config "$CFG_BACKEND" "$CFG_RETENTION" "$CFG_CLEANUP" "$CFG_PRESIGN" \
        "$CFG_MAX_OBJECT" "$CFG_UPLOAD_TIMEOUT" "$CFG_FORCE_PATH_STYLE"
    local -a envs=()
    while IFS= read -r line; do envs+=("$line"); done < <(access_env)
    env "${envs[@]}" "$ACCESS_BIN" -config "$WORK_DIR/access.yaml" -check-config \
        >"$LOG_DIR/access-check.log" 2>&1 ||
        { cat "$LOG_DIR/access-check.log" >&2; die "Access config check failed"; }
    ACCESS_LOG="$LOG_DIR/access-$E2E_ACCESS_EPOCH.log"
    start_group "$ACCESS_LOG" env "${envs[@]}" "$ACCESS_BIN" -config "$WORK_DIR/access.yaml"
    ACCESS_PID=$STARTED_PID
}

wait_access_ready() {
    local timeout="$1"
    wait_until "$timeout" "Access /readyz" bash -c '
        curl -fsS --max-time 2 "http://127.0.0.1:$1/readyz" 2>/dev/null |
            python3 -c "import json,sys; raise SystemExit(0 if json.load(sys.stdin).get(\"status\")==\"ready\" else 1)" 2>/dev/null
    ' _ "$ACCESS_PORT"
}

start_access_checked() {
    local attempt
    for attempt in 1 2 3; do
        E2E_ACCESS_EPOCH=$((E2E_ACCESS_EPOCH + 1))
        start_access_once
        if wait_access_ready 60; then
            e2e_log "ACCESS_READY epoch=$E2E_ACCESS_EPOCH pid=$ACCESS_PID"
            return 0
        fi
        if grep -qiE 'address already in use|bind: ' "$ACCESS_LOG" 2>/dev/null; then
            e2e_note "Access lost the port race; reallocating public/internal ports (attempt $attempt)"
            stop_group "$ACCESS_PID" Access || true
            read -r ACCESS_PORT INTERNAL_PORT < <(allocate_ports 2 | paste -sd ' ' -)
            if [ "$ACCESS_PORT" = "$MQTT_PORT" ] || [ "$ACCESS_PORT" = "$DSH_PORT" ] ||
                [ "$INTERNAL_PORT" = "$MQTT_PORT" ] || [ "$INTERNAL_PORT" = "$DSH_PORT" ]; then
                continue
            fi
            assert_ports_free "$ACCESS_PORT" "$INTERNAL_PORT"
            continue
        fi
        tail -20 "$ACCESS_LOG" >&2 || true
        die "Access did not become ready"
    done
    die "Access could not bind a free port after three attempts"
}

start_mosquitto() {
    local attempt
    for attempt in 1 2 3; do
        write_mosquitto_config
        start_group "$LOG_DIR/mosquitto.log" mosquitto -c "$WORK_DIR/mosquitto.conf"
        MQTT_PID=$STARTED_PID
        if wait_tcp 127.0.0.1 "$MQTT_PORT" 20 "Mosquitto listener"; then
            e2e_log "MQTT_READY port=$MQTT_PORT pid=$MQTT_PID"
            return 0
        fi
        if grep -qiE 'address already in use|Address already in use' "$LOG_DIR/mosquitto.log" 2>/dev/null; then
            e2e_note "Mosquitto lost the port race; reallocating MQTT port (attempt $attempt)"
            stop_group "$MQTT_PID" Mosquitto || true
            MQTT_PORT=$(pick_port)
            if [ "$MQTT_PORT" = "$ACCESS_PORT" ] || [ "$MQTT_PORT" = "$INTERNAL_PORT" ] ||
                [ "$MQTT_PORT" = "$DSH_PORT" ]; then
                continue
            fi
            assert_ports_free "$MQTT_PORT"
            continue
        fi
        tail -20 "$LOG_DIR/mosquitto.log" >&2 || true
        die "Mosquitto did not listen"
    done
    die "Mosquitto could not bind a free port after three attempts"
}

probe_dsh_profile() {
    env DSH_HOME="$WORK_DIR/dsh-home" DSH_APP_SERVER_RUN_DIR="$DSH_APP_SERVER_RUN_DIR" \
        node "$REPO_ROOT/tests/integration/fixtures/dsh_app_server.mjs" "$@"
}

start_dsh() {
    DSH_APP_SERVER_RUN_DIR=$(mktemp -d "/tmp/wr-as.XXXXXX")
    DSH_BUNDLE="$REPO_ROOT/packages/dsh-app-server"
    if ! env DSH_HOME="$WORK_DIR/dsh-home" dsh plugin --profile web add "$DSH_BUNDLE" \
        >"$LOG_DIR/dsh-install.log" 2>&1; then
        cat "$LOG_DIR/dsh-install.log" >&2
        die "could not install DSH App Server"
    fi
    boot_dsh_web
}

boot_dsh_web() {
    local attempt
    local -a options=(--profile web)
    if [ -n "${DSH_NATIVE_PATCH:-}" ]; then
        options+=(--patch "$DSH_NATIVE_PATCH")
    fi
    for attempt in 1 2 3; do
        start_group "$LOG_DIR/dsh.log" env DSH_HOME="$WORK_DIR/dsh-home" \
            DSH_APP_SERVER_RUN_DIR="$DSH_APP_SERVER_RUN_DIR" DSH_E2E_MODEL_KEY=fixture \
            dsh "${options[@]}" --no-open --port "$DSH_PORT"
        DSH_PID=$STARTED_PID
        if wait_file_pattern "$LOG_DIR/dsh.log" '^dsh web: ' 120 "DSH Web URL"; then
            DSH_URL=$(sed -n 's/^dsh web: //p' "$LOG_DIR/dsh.log" | head -1)
            wait_until 30 "DSH App Server initialize and session.list" \
                probe_dsh_profile web 1 >"$RUN_DIR/dsh-web-identity.json" \
                2>"$LOG_DIR/dsh-app-server-probe.log" ||
                die "DSH App Server did not accept session queries"
            e2e_log "DSH_READY pid=$DSH_PID"
            return 0
        fi
        if grep -qiE 'EADDRINUSE|address already in use' "$LOG_DIR/dsh.log" 2>/dev/null; then
            e2e_note "DSH lost the port race; reallocating DSH port (attempt $attempt)"
            stop_group "$DSH_PID" DSH || true
            rm -f "$LOG_DIR/dsh.log"
            DSH_PORT=$(pick_port)
            if [ "$DSH_PORT" = "$ACCESS_PORT" ] || [ "$DSH_PORT" = "$INTERNAL_PORT" ] ||
                [ "$DSH_PORT" = "$MQTT_PORT" ]; then
                continue
            fi
            assert_ports_free "$DSH_PORT"
            continue
        fi
        tail -20 "$LOG_DIR/dsh.log" >&2 || true
        die "DSH did not start"
    done
    die "DSH could not bind a free port after three attempts"
}

# DSH Web supplies uploads for the fixture. The relay reads committed
# attachments over the App Server socket.
connect_dsh_uploads() {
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
    wait_until 30 "DSH Web authentication" curl -fsS --max-time 5 -o /dev/null \
        -c "$DSH_COOKIES" \
        "http://127.0.0.1:$DSH_PORT/connect?token=$DSH_TOKEN&interactions=none" ||
        die "could not authenticate to DSH Web"
    e2e_log "DSH_CONNECTED=1"
}

access_observed_host_ready() {
    local snapshot="$RUN_DIR/access-startup-presence.prom"
    metrics_fetch "http://127.0.0.1:$ACCESS_PORT/metrics" "$snapshot" &&
        [ "$(metric_sum "$snapshot" connected_hosts)" = 1 ]
}

start_host() {
    local log="$1"
    HOST_LOG="$log"
    local -a envs=(
        "WHALEREIN_HUB_STATE_DIR=$WORK_DIR/hoststate"
        "WHALEREIN_HUB_HOST_ID=$HOST_ID"
        "WHALEREIN_HUB_HOST_KEY_HEX=$(read_token host-key.hex)"
        "WHALEREIN_HUB_MQTT=127.0.0.1:$MQTT_PORT"
        "WHALEREIN_HUB_MQTT_PASSWORD=$(read_token host-token)"
        "WHALEREIN_HUB_INVITATION_DIR=$RUN_DIR"
        "WHALEREIN_HUB_ACCESS=http://127.0.0.1:$ACCESS_PORT"
        "WHALEREIN_DSH_HOME=$WORK_DIR/dsh-home"
        "WHALEREIN_DSH_BUNDLE=$DSH_BUNDLE"
        "DSH_APP_SERVER_RUN_DIR=$DSH_APP_SERVER_RUN_DIR"
        "TMPDIR=$WORK_DIR/host-tmp"
        "WHALEREIN_HUB_METRICS_ADDR=${WHALEREIN_HUB_METRICS_ADDR:-127.0.0.1:$HOST_METRICS_PORT}"
    )
    if [ "${#HOST_EXTRA_ENV[@]}" -gt 0 ]; then
        envs+=("${HOST_EXTRA_ENV[@]}")
    fi
    if [ "$E2E_SCENARIOS" = pairing ]; then
        envs+=("WHALEREIN_HUB_FIXTURE_OWNER_DIR=$RUN_DIR")
        start_group "$log" env "${envs[@]}" "$RELAY_BIN" --invitations=5
    else
        start_group "$log" env "${envs[@]}" "$RELAY_BIN" --invitations=5 --approve-fixture-claims
    fi
    HOST_PID=$STARTED_PID
    wait_file_pattern "$log" '^RELAY_READY=1' 120 "Host relay readiness" ||
        { tail -30 "$log" >&2; die "Host relay harness did not become ready"; }
    HOST_FINGERPRINT=$(sed -n 's/^FINGERPRINT=//p' "$log" | head -1)
    ATTACHED_INSTANCE=$(sed -n 's/^ATTACHED_INSTANCE=//p' "$log" | head -1)
    [ -n "$ATTACHED_INSTANCE" ] || die "Host did not attach a DSH instance"
    wait_until 60 "broker-confirmed Host presence in Access" access_observed_host_ready ||
        die "Access did not observe a ready Host in the broker"
    for index in 0 1 2 3 4; do
        [ -s "$RUN_DIR/invitation-$index.txt" ] || die "Host invitation file is missing"
    done
    e2e_log "HOST_READY pid=$HOST_PID instance=$ATTACHED_INSTANCE fingerprint=$HOST_FINGERPRINT"
}

restart_host() {
    e2e_log "== restarting Host =="
    stop_group "$HOST_PID" Host || die "old Host process group did not stop"
    HOST_PID=""
    local epoch="$1"
    start_host "$LOG_DIR/host-$epoch.log"
}

restart_access() {
    local epoch="$1"
    e2e_log "== restarting Access (epoch $epoch) =="
    stop_group "$ACCESS_PID" Access || die "old Access process group did not stop"
    ACCESS_PID=""
    E2E_ACCESS_EPOCH=$((E2E_ACCESS_EPOCH + 1))
    start_access_once
    wait_access_ready 60 || die "Access did not become ready after restart"
    e2e_log "ACCESS_RESTARTED epoch=$E2E_ACCESS_EPOCH"
}

stop_stack() {
    local status=0
    stop_group "$HOST_PID" Host || status=1
    stop_group "$DSH_PID" DSH || status=1
    stop_group "$ACCESS_PID" Access || status=1
    stop_group "$MQTT_PID" Mosquitto || status=1
    HOST_PID=""
    DSH_PID=""
    ACCESS_PID=""
    MQTT_PID=""
    return "$status"
}

# ---------------------------------------------------------------------------
# CLI helpers. Every device has its own config, data dir and secrets dir.
# ---------------------------------------------------------------------------
run_cli_as() {
    local device="$1"
    shift
    "$CLI_BIN" --config "$WORK_DIR/client-$device.toml" \
        --secrets-dir "$WORK_DIR/secrets-$device" \
        --json --yes "$@" >"$RUN_DIR/cli-$device.out" 2>"$RUN_DIR/cli-$device.err"
}

cli_data() {
    python3 - "$RUN_DIR/cli-$1.out" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
if value.get("error"):
    raise SystemExit(value["error"].get("message", "CLI returned an error"))
data = value.get("data") or {}
print(json.dumps(data, sort_keys=True))
PY
}

pair_device() {
    local device="$1" index="$2"
    [ -s "$RUN_DIR/invitation-$index.txt" ] || die "missing invitation $index"
    run_cli_as "$device" host connect --invite-stdin <"$RUN_DIR/invitation-$index.txt" ||
        { cat "$RUN_DIR/cli-$device.err" >&2; die "CLI pairing failed for $device"; }
    python3 - "$RUN_DIR/cli-$device.out" "$HOST_FINGERPRINT" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
if value.get("error"):
    raise SystemExit("pairing returned an error")
if data.get("fingerprint") != sys.argv[2]:
    raise SystemExit("paired Host fingerprint does not match the harness fingerprint")
PY
    e2e_log "PAIRED device=$device"
}

device_id() {
    local device="$1"
    python3 - "$WORK_DIR/secrets-$device" <<'PY'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1])
for path in sorted(root.iterdir()):
    if not path.is_file():
        continue
    try:
        value = json.loads(path.read_text())
    except Exception:
        continue
    if isinstance(value, dict) and value.get("device_id"):
        print(value["device_id"])
        raise SystemExit(0)
raise SystemExit(f"device identity not found in {root}")
PY
}

# ---------------------------------------------------------------------------
# DSH fixture upload and attachment history.
# ---------------------------------------------------------------------------
upload_attachment() {
    local name="$1" file="$2" media_type="${3:-}"
    local url="http://127.0.0.1:$DSH_PORT/api/session/uploadFileBinary?sessionId=$NATIVE&name=$name"
    if [ -n "$media_type" ]; then
        url="$url&mediaType=$(python3 -c 'import sys,urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$media_type")"
    fi
    curl -fsS --max-time 300 -b "$DSH_COOKIES" \
        -H 'content-type: application/octet-stream' \
        --data-binary "@$file" "$url" >"$RUN_DIR/upload-$name.json" ||
        die "DSH upload failed: $name"
    python3 - "$RUN_DIR/upload-$name.json" "$name" "$file" <<'PY'
import hashlib
import json
import pathlib
import sys

value = json.load(open(sys.argv[1]))
if not value.get("ok"):
    raise SystemExit(f"DSH upload rejected: {sys.argv[2]}: {value.get('error')}")
body = value["value"]
payload = pathlib.Path(sys.argv[3]).read_bytes()
digest = hashlib.sha256(payload).hexdigest()
attachment = body.get("file") or body.get("image") or {}
if attachment.get("name") != sys.argv[2] or attachment.get("bytes") != len(payload):
    raise SystemExit("DSH upload metadata mismatch")
if attachment.get("attachmentId") != f"sha256:{digest}":
    raise SystemExit("DSH attachmentId is not the content digest")
pathlib.Path(sys.argv[1] + ".receipt").write_text(body["receiptId"])
PY
    local uploaded_bytes
    uploaded_bytes=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).stat().st_size)' "$file")
    e2e_log "UPLOADED name=$name bytes=$uploaded_bytes media_type=${media_type:-<empty>}"
}

prompt_receipts() {
    local request_id
    request_id=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
    python3 - "$RUN_DIR" "$NATIVE" "$request_id" "$@" <<'PY'
import json
import pathlib
import sys

run_dir = pathlib.Path(sys.argv[1])
native, request_id = sys.argv[2], sys.argv[3]
content = [{
    "type": "text",
    "text": "Attachment e2e fixture. Reply OK only; do not read the attached files.",
}]
for name in sys.argv[4:]:
    receipt = (run_dir / f"upload-{name}.json.receipt").read_text()
    content.append({"type": "file", "receiptId": receipt})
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
                "content": content,
            }
        }
    },
}
(run_dir / "prompt.json").write_text(json.dumps(body))
PY
    curl -fsS --max-time 30 -b "$DSH_COOKIES" -H 'content-type: application/json' \
        --data-binary "@$RUN_DIR/prompt.json" \
        "http://127.0.0.1:$DSH_PORT/api/session/prompt" >"$RUN_DIR/prompt.out" ||
        die "DSH prompt failed"
    python3 - "$RUN_DIR/prompt.out" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
if not value.get("result", {}).get("ok"):
    raise SystemExit("DSH prompt was not accepted")
PY
    e2e_log "PROMPT_ACCEPTED rpc=$request_id"
}

history_refresh() {
    local device="$1" max_messages="${2:-80}"
    run_cli_as "$device" session history "$SID" --host "$HOST_ID" \
        --max-messages "$max_messages" || return 1
    cp "$RUN_DIR/cli-$device.out" "$RUN_DIR/history-$device.json"
    python3 - "$RUN_DIR/history-$device.json" "$RUN_DIR" "$device" <<'PY'
import json
import pathlib
import sys

history, run_dir, device = sys.argv[1:]
value = json.load(open(history))
if value.get("error"):
    raise SystemExit(value["error"].get("message", "history error"))
run = pathlib.Path(run_dir)
for attachment in (value.get("data") or {}).get("attachments", []):
    name = attachment.get("name")
    if not name or not attachment.get("available"):
        continue
    (run / f"ref-{device}-{name}").write_text(attachment["reference"])
    (run / f"meta-{device}-{name}.json").write_text(json.dumps(attachment, sort_keys=True))
PY
}

history_has_all_names() {
    local device="$1"
    shift
    local name
    for name in "$@"; do
        [ -s "$RUN_DIR/ref-$device-$name" ] || return 1
    done
}

wait_history_names() {
    local device="$1" timeout="$2"
    shift 2
    wait_until "$timeout" "history exposes $* on $device" \
        history_has_all_names "$device" "$@"
}

attachment_meta() {
    local device="$1" name="$2" field="$3"
    python3 - "$RUN_DIR/meta-$device-$name.json" "$field" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
print(value.get(sys.argv[2], ""))
PY
}

# ---------------------------------------------------------------------------
# Download and assertions.
# ---------------------------------------------------------------------------
download_attachment() {
    local device="$1" name="$2" file="$3" bytes="$4" sha="$5" destination="$6" log="$7"
    local reference
    reference=$(cat "$RUN_DIR/ref-$device-$name")
    mkdir -p "$destination"
    if ! run_cli_as "$device" session download "$SID" "$reference" --host "$HOST_ID" \
        --to "$destination"; then
        cat "$RUN_DIR/cli-$device.err" >&2
        die "download failed for $name on $device"
    fi
    cp "$RUN_DIR/cli-$device.out" "$RUN_DIR/download-$log.json"
    python3 - "$RUN_DIR/download-$log.json" "$name" "$bytes" "$sha" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
if value.get("error"):
    raise SystemExit(f"download error: {value['error']}")
if data.get("name") != sys.argv[2] or data.get("bytes") != int(sys.argv[3]):
    raise SystemExit("download metadata mismatch")
if not data.get("verified") or data.get("sha256") != sys.argv[4]:
    raise SystemExit("download was not verified with the expected digest")
PY
    [ "$(sha256_file "$destination/$name")" = "$sha" ] || die "downloaded sha256 mismatch: $name"
    cmp -s "$file" "$destination/$name" || die "downloaded bytes differ: $name"
    e2e_log "DOWNLOAD_OK device=$device name=$name bytes=$bytes sha256=$sha"
}

download_attachment_maybe() {
    local device="$1" name="$2" file="$3" bytes="$4" sha="$5" destination="$6" log="$7"
    local reference
    reference=$(cat "$RUN_DIR/ref-$device-$name")
    mkdir -p "$destination"
    if ! run_cli_as "$device" session download "$SID" "$reference" --host "$HOST_ID" \
        --to "$destination"; then
        cp "$RUN_DIR/cli-$device.err" "$RUN_DIR/failure-$log.err" 2>/dev/null || true
        cp "$RUN_DIR/cli-$device.out" "$RUN_DIR/failure-$log.json" 2>/dev/null || true
        return 1
    fi
    cp "$RUN_DIR/cli-$device.out" "$RUN_DIR/download-$log.json"
    python3 - "$RUN_DIR/download-$log.json" "$name" "$bytes" "$sha" <<'PY'
import json
import sys
value = json.load(open(sys.argv[1]))
data = value.get("data") or {}
if value.get("error"):
    raise SystemExit(f"download error: {value['error']}")
if data.get("name") != sys.argv[2] or data.get("bytes") != int(sys.argv[3]):
    raise SystemExit("download metadata mismatch")
if not data.get("verified") or data.get("sha256") != sys.argv[4]:
    raise SystemExit("download was not verified with the expected digest")
PY
    [ "$(sha256_file "$destination/$name")" = "$sha" ] || return 1
    cmp -s "$file" "$destination/$name" || return 1
    e2e_log "DOWNLOAD_OK device=$device name=$name bytes=$bytes sha256=$sha"
}

download_expect_failure() {
    local device="$1" name="$2" destination="$3" log="$4"
    local reference
    reference=$(cat "$RUN_DIR/ref-$device-$name")
    mkdir -p "$destination"
    if run_cli_as "$device" session download "$SID" "$reference" --host "$HOST_ID" \
        --to "$destination"; then
        return 1
    fi
    cp "$RUN_DIR/cli-$device.err" "$RUN_DIR/failure-$log.err" 2>/dev/null || true
    cp "$RUN_DIR/cli-$device.out" "$RUN_DIR/failure-$log.json" 2>/dev/null || true
    e2e_log "DOWNLOAD_REJECTED device=$device name=$name"
    return 0
}

# ---------------------------------------------------------------------------
# Access row helpers.
# ---------------------------------------------------------------------------
access_row_count() {
    local where="${1:-1=1}"
    access_sql "SELECT count(*) FROM temporary_ciphertext_objects WHERE $where"
}

access_rows_for_part() {
    local part_id="$1" state="${2:-ready}"
    access_sql "SELECT count(*) FROM temporary_ciphertext_objects WHERE part_id='$part_id' AND state='$state'"
}

access_object_id_for_part() {
    local part_id="$1" device_id="${2:-}"
    if [ -n "$device_id" ]; then
        access_sql "SELECT object_id FROM temporary_ciphertext_objects WHERE part_id='$part_id' AND device_id='$device_id' AND state='ready' ORDER BY created_at DESC LIMIT 1"
    else
        access_sql "SELECT object_id FROM temporary_ciphertext_objects WHERE part_id='$part_id' AND state='ready' ORDER BY created_at DESC LIMIT 1"
    fi
}

part_id_for_reference() {
    python3 -c 'import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())' "$1"
}
