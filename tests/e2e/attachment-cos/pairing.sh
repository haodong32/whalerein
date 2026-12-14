#!/usr/bin/env bash
# Sourced by run.sh. The private fixture directory is the only owner control.
PAIR_PID=""

owner_command() {
    rm -f "$RUN_DIR/owner-reply.json"
    printf '%s\n' "$1" >"$RUN_DIR/owner-command.tmp"
    mv "$RUN_DIR/owner-command.tmp" "$RUN_DIR/owner-command.json"
    wait_until 10 "local owner response" test -s "$RUN_DIR/owner-reply.json" ||
        die "local owner did not respond"
    if ! python3 -c 'import json,sys; sys.exit(not json.load(open(sys.argv[1]))["ok"])' "$RUN_DIR/owner-reply.json"; then
        die "local owner action failed"
    fi
}

owner_pending_claim() {
    owner_command '{"action":"snapshot"}'
    python3 - "$RUN_DIR/owner-reply.json" <<'PY'
import json, sys
rows = json.load(open(sys.argv[1]))["data"]["pairing_requests"]
if not rows:
    raise SystemExit(1)
assert len(rows) == 1
print(rows[0]["claim_id"])
PY
}

no_pending_owner_claim() {
    owner_command '{"action":"snapshot"}'
    python3 -c 'import json,sys; assert not json.load(open(sys.argv[1]))["data"]["pairing_requests"]' "$RUN_DIR/owner-reply.json"
}

host_pairing_sql() {
    python3 - "$WORK_DIR/hoststate/host/hub-state.sqlite" "$@" <<'PY'
import sqlite3, sys
db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
row = db.execute(sys.argv[2], sys.argv[3:]).fetchone()
if row:
    print("\t".join("" if value is None else str(value) for value in row))
PY
}

start_fixture_pair() {
    local device="$1" invitation="$2"
    # The child Bash expands its positional parameters after joining its process group.
    # shellcheck disable=SC2016
    start_group "$RUN_DIR/cli-$device.err" bash -c '
        output=$1
        invitation=$2
        shift 2
        exec "$@" >"$output" <"$invitation"
    ' _ "$RUN_DIR/cli-$device.out" "$RUN_DIR/invitation-$invitation.txt" \
        "$CLI_BIN" --config "$WORK_DIR/client-$device.toml" \
        --secrets-dir "$WORK_DIR/secrets-$device" --json --yes host connect --invite-stdin
    PAIR_PID=$STARTED_PID
    wait_until 5 "pairing process group started" group_alive "$PAIR_PID" || die "CLI pairing process exited early"
}

pair_exited() {
    ! group_alive "$PAIR_PID"
}

expect_pair_exit() {
    local device="$1" invitation="$2" expected="$3" code="${4:-}" actual=0
    wait_until 35 "CLI pairing outcome" pair_exited || die "CLI pairing did not finish"
    wait "$PAIR_PID" || actual=$?
    PAIR_PID=""
    if [ "$actual" != "$expected" ]; then
        die "pairing $invitation exit=$actual expected=$expected $(cli_error_code "$device")"
    fi
    if [ -n "$code" ]; then
        [ "$(cli_error_code "$device")" = "$code" ] || die "unexpected pairing rejection code"
    fi
}

cli_error_code() {
    python3 -c 'import json,sys; print((json.load(open(sys.argv[1])).get("error") or {}).get("code",""))' "$RUN_DIR/cli-$1.out"
}

local_claim_committed() {
    [ "$(host_pairing_sql 'SELECT state FROM standalone_claims_pq WHERE claim_id=?' "$1")" = 3 ]
}

old_revocation_delivered() {
    [ "$(host_pairing_sql 'SELECT count(*) FROM owner_revocations WHERE generation=?' "$1")" = 0 ]
}

active_fixture_credential_path() {
    python3 - "$WORK_DIR/data/access.db" "$WORK_DIR/secrets-$1" "$2" <<'PY'
import hashlib, pathlib, sqlite3, sys
db, directory, device = sys.argv[1:]
with sqlite3.connect(f"file:{db}?mode=ro", uri=True) as connection:
    hashes = {row[0] for row in connection.execute(
        "SELECT auth_hash FROM device_credentials WHERE device_id=?", (device,)
    )}
for path in pathlib.Path(directory).iterdir():
    if path.is_file() and hashlib.sha256(path.read_bytes().strip()).digest() in hashes:
        print(path)
        break
else:
    raise SystemExit("fixture Device credential not found")
PY
}

fixture_access_status() {
    python3 - "$ACCESS_PORT" "$HOST_ID" "$1" <<'PY'
import pathlib, sys, urllib.error, urllib.request
port, host, credential_file = sys.argv[1:]
credential = pathlib.Path(credential_file).read_text().strip()
request = urllib.request.Request(f"http://127.0.0.1:{port}/v1/hosts/{host}/authority",
    data=b"{}", headers={"Authorization": f"Bearer {credential}", "Content-Type": "application/json"})
try:
    with urllib.request.urlopen(request, timeout=5) as response:
        print(response.status)
except urllib.error.HTTPError as error:
    print(error.code)
PY
}

record_pairing_check() {
    printf '%s\n' "$1" >>"$RUN_DIR/pairing-checks.log"
    e2e_log "$1"
}

hello_without_finish() {
    local status=0
    run_cli_as c host connect --invite-stdin --fingerprint "$(printf '%064d' 0)" \
        <"$RUN_DIR/invitation-0.txt" || status=$?
    case "$(cli_error_code c)" in
        unavailable) return 1 ;;
        host_fingerprint_mismatch)
            [ "$status" -eq 8 ] || die "unexpected fingerprint mismatch exit code $status"
            return 0
            ;;
        *) die "HELLO-only pairing did not abort at fingerprint verification" ;;
    esac
}

scenario_pairing() {
    local status=0 claim device g1 g2 credential http_status
    wait_until 20 "Host receives an invitation HELLO" hello_without_finish ||
        die "HELLO did not reach the Host"
    [ "$(access_sql 'SELECT count(*) FROM pairing_operations WHERE hello_response IS NOT NULL')" -ge 1 ] ||
        die "Access did not record the HELLO proof"
    no_pending_owner_claim || die "HELLO created an owner prompt"
    record_pairing_check "PAIRING_HELLO_ONLY exit=8 pending=0"

    start_fixture_pair b 1
    wait_until 20 "owner sees proved but unapproved claim" owner_pending_claim >/dev/null ||
        die "FINISH did not become pending"
    claim=$(owner_pending_claim)
    [ "$(access_sql 'SELECT count(*) FROM grants')" = 0 ] || die "unapproved FINISH created a grant"
    owner_command "{\"action\":\"decide\",\"claim_id\":\"$claim\",\"approve\":false}"
    expect_pair_exit b 1 4 approval_rejected
    [ "$(access_sql 'SELECT count(*) FROM grants')" = 0 ] || die "rejected FINISH created a grant"
    record_pairing_check "PAIRING_REJECTED exit=4 grants=0"

    start_fixture_pair a 2
    wait_until 20 "recoverable proved claim" owner_pending_claim >/dev/null || die "missing recoverable claim"
    claim=$(owner_pending_claim)
    owner_command "{\"action\":\"disconnect_and_approve\",\"claim_id\":\"$claim\"}"
    [ "$(host_pairing_sql 'SELECT state FROM standalone_claims_pq WHERE claim_id=?' "$claim")" = 2 ] ||
        die "approval did not survive while the relay was disconnected"
    [ "$(access_sql 'SELECT count(*) FROM grants')" = 0 ] || die "Access committed while the relay was disconnected"
    owner_command '{"action":"resume_relay"}'
    expect_pair_exit a 2 0
    local_claim_committed "$claim" || die "the original claim did not commit"
    device=$(device_id a)
    g1=$(host_pairing_sql 'SELECT grant_id FROM standalone_claims_pq WHERE claim_id=?' "$claim")
    [ -n "$g1" ] && [ "$(access_sql 'SELECT grant_generation FROM grants WHERE revoked_at IS NULL')" = 1 ] ||
        die "generation one did not activate"
    record_pairing_check "PAIRING_RECOVERED exit=0 same_claim=1 generation=1"

    owner_command '{"action":"hold_revocations"}'
    owner_command "{\"action\":\"revoke\",\"device_id\":\"$device\"}"
    [ "$(host_pairing_sql 'SELECT count(*) FROM owner_revocations WHERE generation=1')" = 1 ] ||
        die "generation one notification was not held"
    [ "$(access_sql 'SELECT grant_generation FROM grants WHERE revoked_at IS NULL')" = 1 ] ||
        die "Access received generation one revocation early"
    status=0
    run_cli_as a agent list --host "$HOST_ID" || status=$?
    [ "$status" -ne 0 ] || die "Host admitted the locally revoked device"
    record_pairing_check "PAIRING_LOCAL_FENCE exit=$status generation=1"

    start_fixture_pair a 3
    wait_until 20 "replacement proved claim" owner_pending_claim >/dev/null || die "missing replacement claim"
    claim=$(owner_pending_claim)
    owner_command "{\"action\":\"decide\",\"claim_id\":\"$claim\",\"approve\":true}"
    expect_pair_exit a 3 0
    [ "$(device_id a)" = "$device" ] || die "re-pair changed the Device identity"
    g2=$(host_pairing_sql 'SELECT grant_id FROM standalone_claims_pq WHERE claim_id=?' "$claim")
    [ -n "$g2" ] && [ "$g1" != "$g2" ] || die "re-pair did not allocate a new grant"
    [ "$(access_sql 'SELECT grant_generation FROM grants WHERE revoked_at IS NULL')" = 2 ] ||
        die "generation two did not activate"

    owner_command '{"action":"release_revocations"}'
    wait_until 15 "delivery of older revoked generation" old_revocation_delivered 1 ||
        die "generation one revocation did not reach Access"
    [ "$(access_sql 'SELECT grant_generation FROM grants WHERE revoked_at IS NULL')" = 2 ] ||
        die "delayed generation one revocation disabled generation two"
    run_cli_as a agent list --host "$HOST_ID" || die "generation two could not connect after the delayed revocation"
    record_pairing_check "PAIRING_OLD_REVOCATION_IGNORED exit=0 generation=2"
    credential=$(active_fixture_credential_path a "$device")
    [ "$(fixture_access_status "$credential")" = 400 ] ||
        die "Access did not authenticate the active generation before payload validation"

    status=0
    run_cli_as a host connect --invite-stdin <"$RUN_DIR/invitation-4.txt" || status=$?
    [ "$status" -eq 8 ] && [ "$(cli_error_code a)" = pairing_fenced ] ||
        die "an invitation for an active grant did not return the terminal Host fence"
    no_pending_owner_claim || die "an active grant triggered another owner approval"
    [ "$(access_sql 'SELECT grant_generation FROM grants WHERE revoked_at IS NULL')" = 2 ] ||
        die "an invitation changed the active Access generation"
    run_cli_as a agent list --host "$HOST_ID" || die "failed duplicate pairing removed active CLI authorization"
    record_pairing_check "PAIRING_ACTIVE_GRANT_PRESERVED exit=$status generation=2"


    owner_command '{"action":"hold_revocations"}'
    owner_command "{\"action\":\"revoke\",\"device_id\":\"$device\"}"
    [ "$(host_pairing_sql 'SELECT count(*) FROM grants WHERE revoked_at IS NULL')" = 0 ] ||
        die "Host grant survived owner revocation"
    [ "$(fixture_access_status "$credential")" = 400 ] ||
        die "Access must still authorize generation two while its notification is held"
    status=0
    run_cli_as a agent list --host "$HOST_ID" || status=$?
    [ "$status" -eq 4 ] || die "Host did not deny the revoked generation while Access still authorized it"
    record_pairing_check "PAIRING_CURRENT_HOST_FENCE exit=4 generation=2"
    owner_command '{"action":"release_revocations"}'
    wait_until 15 "delivery of current revocation" old_revocation_delivered 2 ||
        die "generation two revocation did not reach Access"
    [ "$(access_sql 'SELECT count(*) FROM grants WHERE revoked_at IS NULL')" = 0 ] ||
        die "Access grant survived owner revocation"
    status=0
    run_cli_as a agent list --host "$HOST_ID" || status=$?
    [ "$status" -ne 0 ] || die "revoked generation two could reconnect"
    http_status=$(fixture_access_status "$credential")
    case "$http_status" in
        401 | 403) ;;
        *) die "Access did not deny the revoked generation before payload validation" ;;
    esac
    record_pairing_check "PAIRING_CURRENT_REVOCATION_DENIED exit=$status access_http=$http_status generation=2"
    record_result pairing PASS ""
}
