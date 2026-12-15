# shellcheck shell=bash
# The exclusive Agent routing journey adds one DSH profile and one Codex
# App Server fixture to the same native Access, WebSocket and Rust Hub stack.

AGENT_IDENTITY_DSH_PID=""
AGENT_IDENTITY_DUPLICATE_PID=""
AGENT_IDENTITY_MODEL_PID=""

prepare_dsh_model_fixture() {
    local driver="$REPO_ROOT/tests/integration/fixtures/dsh_app_server_driver.mjs"
    start_group "$LOG_DIR/dsh-model-fixture.log" node "$driver" "$RUN_DIR/dsh-model-port"
    AGENT_IDENTITY_MODEL_PID=$STARTED_PID
    wait_until 10 "DSH model fixture" grep -qsE '^[0-9]+$' "$RUN_DIR/dsh-model-port" ||
        die "local DSH model fixture did not start"
    local model_port
    model_port=$(cat "$RUN_DIR/dsh-model-port")
    DSH_NATIVE_PATCH="$WORK_DIR/dsh-app-server-test.yml"
    cat >"$DSH_NATIVE_PATCH" <<YAML
- id: hmr
  disabled: true
- id: session-title-llm
  disabled: true
- id: session-telemetry-otel
  disabled: true
- id: otel
  disabled: true
- id: llm-deepseek-account
  disabled: true
- id: llm-pi-ai
  disabled: true
- id: llm-deepseek
  config:
    baseURL: http://127.0.0.1:$model_port
    apiKeyEnv: DSH_E2E_MODEL_KEY
    thinking: disabled
    reasoningEffort: off
    maxTokens: 1024
- insert:
    - id: dsh-app-server-fixture
      name: $(node -p 'require("node:url").pathToFileURL(process.argv[1]).href' "$driver")
YAML
}

verify_dsh_socket_identities() {
    local duplicate_port initial dual restarted
    initial="$RUN_DIR/dsh-web-initial.json"
    dual="$RUN_DIR/dsh-web-dual.json"
    restarted="$RUN_DIR/dsh-web-identity.json"
    cp "$restarted" "$initial"

    duplicate_port=$(pick_port)
    assert_ports_free "$duplicate_port"
    start_group "$LOG_DIR/dsh-duplicate.log" env DSH_HOME="$WORK_DIR/dsh-home" \
        DSH_APP_SERVER_RUN_DIR="$DSH_APP_SERVER_RUN_DIR" \
        dsh --profile web --no-open --port "$duplicate_port"
    AGENT_IDENTITY_DUPLICATE_PID=$STARTED_PID
    wait_until 30 "two live App Servers for one DSH profile" probe_dsh_profile web 2 \
        >"$dual" 2>"$LOG_DIR/dsh-duplicate-probe.log" ||
        die "duplicate launch did not expose two App Servers"

    kill -KILL -- "-$AGENT_IDENTITY_DUPLICATE_PID" 2>/dev/null ||
        die "could not crash the owned duplicate DSH profile"
    stop_group "$AGENT_IDENTITY_DUPLICATE_PID" "duplicate DSH profile" ||
        die "duplicate DSH profile did not stop"
    AGENT_IDENTITY_DUPLICATE_PID=""
    local -a sockets=("$DSH_APP_SERVER_RUN_DIR"/*.sock)
    [ "${#sockets[@]}" -eq 2 ] || die "crashed process did not leave its socket"
    wait_until 10 "one live App Server alongside the dead socket" probe_dsh_profile web 1 \
        >"$RUN_DIR/dsh-web-after-crash.json" 2>"$LOG_DIR/dsh-after-crash-probe.log" ||
        die "stale App Server socket prevented discovery"
    stop_group "$DSH_PID" "initial DSH profile" || die "initial DSH profile did not stop"
    DSH_PID=""
    mv "$LOG_DIR/dsh.log" "$LOG_DIR/dsh-initial.log"
    boot_dsh_web

    python3 - "$initial" "$dual" "$restarted" <<'PYTHON' ||
import json
import sys
from pathlib import Path

(initial,), dual, (restarted,) = [json.loads(Path(path).read_text()) for path in sys.argv[1:]]
assert {row["profile_id"] for row in [initial, *dual, restarted]} == {initial["profile_id"]}
assert len({row["incarnation_id"] for row in dual}) == 2
assert initial["incarnation_id"] in {row["incarnation_id"] for row in dual}
assert restarted["incarnation_id"] not in {row["incarnation_id"] for row in dual}
PYTHON
        die "DSH profile identity changed or a process reused an incarnation"
    record_result dsh-socket-identity PASS "duplicate launch, stale socket and restart preserve the profile id"
}

prepare_agent_identity() {
    verify_dsh_socket_identities
    probe_dsh_profile web exercise "$WORK_DIR/workspace" ||
        die "DSH App Server fixture failed"
    record_result dsh-app-server PASS "native session, watch, queue, approval race and chunked attachment"

    local studio_port
    studio_port=$(pick_port)
    assert_ports_free "$studio_port"
    env DSH_HOME="$WORK_DIR/dsh-home" dsh --profile studio --from-default-profile web --dump-config \
        >"$LOG_DIR/dsh-studio-install.log" 2>&1 ||
        die "could not prepare the second DSH profile"
    env DSH_HOME="$WORK_DIR/dsh-home" dsh plugin --profile studio add "$DSH_BUNDLE" \
        >>"$LOG_DIR/dsh-studio-install.log" 2>&1 ||
        die "could not install DSH App Server for the second profile"
    start_group "$LOG_DIR/dsh-studio.log" env DSH_HOME="$WORK_DIR/dsh-home" \
        DSH_APP_SERVER_RUN_DIR="$DSH_APP_SERVER_RUN_DIR" dsh --profile studio --no-open --port "$studio_port"
    # shellcheck disable=SC2034 # cleanup uses this shared process ID.
    AGENT_IDENTITY_DSH_PID=$STARTED_PID
    wait_file_pattern "$LOG_DIR/dsh-studio.log" '^dsh web: ' 120 "second DSH Web URL" ||
        die "second DSH profile did not start"
    wait_until 30 "second DSH App Server" probe_dsh_profile studio 1 \
        >"$RUN_DIR/dsh-studio-identity.json" 2>"$LOG_DIR/dsh-studio-probe.log" ||
        die "second DSH App Server did not accept session queries"

    local codex_path="$WORK_DIR/bin/codex-agent-fixture"
    install -m 700 "$SCRIPT_DIR/codex-agent-fixture.py" "$codex_path"
    HOST_EXTRA_ENV+=("WHALEREIN_E2E_CODEX_FIXTURE=$codex_path")
}

agent_identity_directory_ready() {
    run_cli_as a host list &&
        python3 - "$RUN_DIR/cli-a.out" <<'PY'
import json
import sys

with open(sys.argv[1]) as source:
    rows = json.load(source)["data"]["hosts"]
if len(rows) != 1 or rows[0]["agent_count"] != 3 or rows[0]["summary_stale"]:
    raise SystemExit(1)
PY
}

verify_agent_identity() {
    local agent_id agent_name created_id
    local evidence="$RUN_DIR/agent-identity"
    mkdir -p "$evidence"
    wait_until 30 "three Agents in the signed Host directory" agent_identity_directory_ready ||
        die "CLI Host directory did not show one Host with a fresh Agent count of 3"
    cp "$RUN_DIR/cli-a.out" "$evidence/host-list.json"

    run_cli_as a agent list --host "$HOST_ID" || die "Agent catalog request failed"
    cp "$RUN_DIR/cli-a.out" "$evidence/agent-list.json"
    python3 - "$evidence/agent-list.json" >"$evidence/targets" <<'PY' ||
import json
import sys

with open(sys.argv[1]) as source:
    agents = json.load(source)["data"]["agents"]
expected = {"DSH · web": "dsh", "DSH · studio": "dsh", "Codex · Studio Mac": "codex"}
observed = {agent["name"]: agent["product"] for agent in agents}
if len(agents) != 3 or observed != expected:
    raise SystemExit(f"unexpected Agent names and products: {observed}")
ids = {agent["agent_id"] for agent in agents}
if len(ids) != 3 or "" in ids:
    raise SystemExit("the catalog did not return three distinct logical Agent IDs")
for agent in agents:
    if agent["status"] != "ready" or agent["conflict"]:
        raise SystemExit(f"{agent['name']} is not selectable")
    print(agent["agent_id"] + "\t" + agent["name"])
PY
        die "Agent catalog did not show the three deterministic names"

    local agent_number=0
    while IFS=$'\t' read -r agent_id agent_name; do
        agent_number=$((agent_number + 1))
        run_cli_as a session create --host "$HOST_ID" --agent "$agent_id" --cwd "$WORK_DIR/workspace" ||
            die "session create failed for $agent_name"
        cp "$RUN_DIR/cli-a.out" "$evidence/create-$agent_number.json"
        created_id=$(python3 - "$evidence/create-$agent_number.json" <<'PY'
import json
import sys

with open(sys.argv[1]) as source:
    receipt = json.load(source)["data"]["lifecycle_receipt"]
if not receipt["session_id"] or receipt["disposition"] not in ("READY", "READY_WITH_WARNING"):
    raise SystemExit("expected one confirmed session")
print(receipt["session_id"])
PY
        ) || die "session creation was not confirmed for $agent_name"
        run_cli_as a session list --host "$HOST_ID" --agent "$agent_id" ||
            die "Agent-specific session list failed for $agent_name"
        cp "$RUN_DIR/cli-a.out" "$evidence/sessions-$agent_number.json"
        python3 - "$evidence/sessions-$agent_number.json" "$created_id" "$agent_id" <<'PY' ||
import json
import sys

with open(sys.argv[1]) as source:
    sessions = json.load(source)["data"]["sessions"]
session_id, agent_id = sys.argv[2:]
created = [session for session in sessions if session["session_id"] == session_id]
if len(created) != 1 or any(session["instance_id"] != agent_id for session in sessions):
    raise SystemExit("created session was not attributed to the selected Agent")
PY
            die "session attribution failed for $agent_name"
        e2e_log "AGENT_ROUTE=PASS name=$agent_name"
    done <"$evidence/targets"

    # DSH profiles can discover the same native session directory. Its Hub
    # public session identity must still belong to just one logical Agent.
    python3 - "$evidence" <<'PY' ||
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
created = {
    index: json.loads((root / f"create-{index}.json").read_text())["data"]["lifecycle_receipt"]["session_id"]
    for index in range(1, 4)
}
if len(set(created.values())) != 3:
    raise SystemExit("session creation reused a public identity across Agents")
for index, session_id in created.items():
    listed = json.loads((root / f"sessions-{index}.json").read_text())["data"]["sessions"]
    public_ids = {session["session_id"] for session in listed}
    if public_ids.intersection(created.values()) != {session_id}:
        raise SystemExit("Agent-scoped CLI listing included another Agent's public session identity")
PY
        die "Agent-scoped public session identities were not isolated"

    python3 - "$WORK_DIR/hoststate/codex/created.jsonl" "$WORK_DIR/workspace" <<'PY' ||
import json
import sys
from pathlib import Path

with open(sys.argv[1]) as source:
    calls = [json.loads(line) for line in source]
if len(calls) != 1 or Path(calls[0]["cwd"]).resolve() != Path(sys.argv[2]).resolve():
    raise SystemExit("the Codex App Server did not receive exactly its own creation request")
PY
        die "Codex native dispatch was not verified"
    record_result agent-identity PASS "one Host, three named Agents, and exact native session attribution"
}
