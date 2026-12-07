"""Native creation remains bound to its selected Host across refresh errors."""

import json
import sqlite3
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
from urllib.request import urlopen

import pytest

from environment import ROOT, Device, wait
from native_creation_helpers import (
    native_creation_facts,
    native_session_ids,
    native_workspace,
    public_session_ids,
    second_native_host,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_creation_refresh_failure_preserves_selected_host(rust_scenario, rust_paired_device):
    """A failed secondary Host refresh neither repeats creation nor changes primary sessions."""
    scenario, device = rust_scenario, rust_paired_device
    with second_native_host(scenario, "creation-secondary", observe_source=True) as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        primary_before = public_session_ids(device, scenario)
        secondary_before = public_session_ids(device, other)
        receipt = device.call("session", "create", "--host", other.host)["lifecycle_receipt"]
        session = receipt["session_id"]
        assert receipt["disposition"] == "READY" and session
        other.fail_next_inventory_read()
        assert other.owner("refresh_inventory") == {"complete": False, "replaced_membership": False}
        assert public_session_ids(device, scenario) == primary_before
        assert other.source_create_calls() == 1
        assert other.owner("refresh_inventory")["complete"] is True
        assert public_session_ids(device, other) - secondary_before == {session}
        assert public_session_ids(device, scenario) == primary_before
        assert other.source_create_calls() == 1 and scenario.model.calls == other.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_creation_two_devices_same_workspace(rust_scenario, rust_paired_device):
    """Two authorized devices create independent native sessions in one workspace."""
    scenario, device = rust_scenario, rust_paired_device
    other = scenario.pair("creation-second-device")
    assert other.identity["device_id"] != device.identity["device_id"]
    placement = native_workspace(scenario)
    workspace = placement["workspaceId"]
    before = public_session_ids(device, scenario)
    receipts = [
        client.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]
        for client in (device, other)
    ]
    identities = {receipt["session_id"] for receipt in receipts}
    assert len(identities) == 2 and all(identities)
    assert all(receipt["disposition"] == "READY" for receipt in receipts)
    assert public_session_ids(device, scenario) - before == identities
    facts = native_creation_facts(scenario)
    assert len(facts) == 2 and {fact["sessionId"] for fact in facts} == native_session_ids(scenario)
    assert all(fact["attached"] for fact in facts)
    assert scenario.model.calls == 0


@pytest.mark.source_create_counter
def test_native_remote_reuse_then_started_fallback(rust_scenario, rust_paired_device):
    """Remote reuse keeps a blank identity and falls back after the original session starts."""
    scenario, device = rust_scenario, rust_paired_device
    session = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    native = scenario.only_native_session()
    args = ("session", "create", "--host", scenario.host, "--session-id", session)
    reused = device.call(*args)["lifecycle_receipt"]
    assert reused["disposition"] == "READY" and reused["session_id"] == session
    assert scenario.only_native_session() == native
    scenario.model.plan()
    device.send_confirmed(session, "synthetic fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    fallback = device.call(*args)["lifecycle_receipt"]
    assert fallback["disposition"] == "READY" and fallback["session_id"] != session
    assert {session, fallback["session_id"]} <= public_session_ids(device, scenario)
    assert len(native_session_ids(scenario)) == 2 and native in native_session_ids(scenario)
    assert scenario.source_create_calls() == 3 and scenario.model.calls == 1


@pytest.mark.source_creation_probe
def test_native_remote_uses_host_defaults_not_client_location(rust_scenario, rust_paired_device):
    """Remote omitted-location creation follows native Host cwd and default preset."""
    scenario, device = rust_scenario, rust_paired_device
    assert (scenario.directory / "source").resolve() != ROOT.resolve()
    placement = native_workspace(scenario)
    local = scenario.request("session.create")["session_id"]
    remote = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert remote["disposition"] == "READY"
    rows = {row["sessionId"]: row for row in scenario.native_sessions()}
    native_remote, = rows.keys() - {local}
    assert rows[local]["cwd"] == rows[native_remote]["cwd"]
    assert Path(rows[native_remote]["cwd"]).resolve() == (scenario.directory / "source").resolve()
    facts = {fact["sessionId"]: fact for fact in native_creation_facts(scenario)}
    assert facts[native_remote]["presetId"] == facts[local]["presetId"] == placement["presetId"]
    assert scenario.model.calls == 0


@pytest.mark.source_create_counter
def test_native_creation_rejects_revoked_selected_host(rust_scenario, rust_paired_device):
    """A revoked Host selection cannot create a native session or affect another Host."""
    scenario, device = rust_scenario, rust_paired_device
    with second_native_host(scenario, "creation-revoked-secondary", observe_source=True) as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        primary = native_session_ids(scenario)
        secondary = native_session_ids(other)
        other.revoke_from_host(device)
        wait(lambda: other.host not in {row["host_id"] for row in device.hosts()}, timeout=25)
        code, values = device.invoke("session", "create", "--host", other.host, success=False)
        assert code != 0
        assert all("lifecycle_receipt" not in value.get("data", {}) for value in values)
        assert native_session_ids(scenario) == primary and native_session_ids(other) == secondary
        assert scenario.source_create_calls() == other.source_create_calls() == 0
        assert scenario.model.calls == other.model.calls == 0


@pytest.mark.capture_delivery_replay
@pytest.mark.source_create_counter
def test_native_creation_concurrent_command_replay_no_duplicate(rust_scenario, rust_paired_device):
    """Concurrent encrypted retries share one native create; a changed digest is rejected."""
    scenario, device = rust_scenario, rust_paired_device
    before = native_session_ids(scenario)
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_name("source-counters.hold-create")
    replay = scenario.delivery_replay
    commands = []
    replay.before_next_command(commands.append)
    gate.touch(exist_ok=False)
    with ThreadPoolExecutor(max_workers=4) as executor:
        original = executor.submit(device.call, "session", "create", "--host", scenario.host)
        try:
            wait(lambda: "create-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=15)
            command, = commands
            same = [executor.submit(replay.replay, command) for _ in range(2)]
            altered = executor.submit(replay.replay, command, change_body=True)
            first, second = [result.result(timeout=10) for result in same]
            assert first[0] in (200, 202) and second[0] in (200, 202)
            assert first[1]["requestId"] == second[1]["requestId"]
            assert first[1]["commandId"] == second[1]["commandId"] == command
            assert altered.result(timeout=10) == (409, {"code": "payload_digest_mismatch"})
            assert native_session_ids(scenario) == before
        finally:
            gate.unlink(missing_ok=True)
        result = original.result(timeout=30)
    assert result["request_id"] == first[1]["requestId"] and result["command_id"] == command
    assert result["lifecycle_receipt"]["disposition"] == "READY"
    assert len(native_session_ids(scenario) - before) == 1
    assert scenario.source_create_calls() == 1 and scenario.model.calls == 0


@pytest.mark.privacy_access_info_logging
@pytest.mark.host_metrics
def test_native_creation_debug_logs_and_receipt_omit_private_location(rust_scenario, rust_paired_device):
    """Diagnostics and persisted creation receipts exclude a synthetic cwd marker."""
    scenario, device = rust_scenario, rust_paired_device
    private = "creation-synthetic-private-directory-d1438"
    cwd = scenario.directory / private
    logs = [Path(process.output.name) for process in (scenario.access, scenario.plugin, scenario.source_process)]
    offsets = {path: path.stat().st_size for path in logs}
    result = subprocess.run(
        device.args("session", "create", "--host", scenario.host, "--cwd", str(cwd)),
        cwd=ROOT, env=device.env(), capture_output=True, text=True, timeout=90, check=False,
    )
    assert result.returncode == 0
    data = json.loads(result.stdout)["data"]
    assert data["lifecycle_receipt"]["disposition"] == "READY" and cwd.is_dir()

    def since_create(path):
        with path.open("rb") as log:
            log.seek(offsets[path])
            return log.read()

    wait(lambda: b"host result stored" in since_create(logs[0]), timeout=10, process=scenario.access)
    assert b"host request accepted" in since_create(logs[0])
    with urlopen(f"http://{scenario.metrics_address}/metrics", timeout=5) as response:
        metrics = response.read()
    assert b'whalerein_hub_operations_total{kind="create_session",outcome="confirmed"} 1' in metrics
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        state, persisted = db.execute(
            "SELECT state, result FROM journal WHERE kind='create_session' AND operation_id=?",
            (data["command_id"],),
        ).fetchone()
    assert state == "confirmed"
    if (
        private in result.stdout or private in result.stderr or private in persisted
        or private.encode() in metrics or any(private.encode() in since_create(path) for path in logs)
    ):
        pytest.fail("Private creation location appeared in a receipt or diagnostics", pytrace=False)


@pytest.mark.source_create_counter
def test_native_creation_history_refresh_failure_recovers_without_recreate(rust_scenario, rust_paired_device):
    """A failed history read preserves the created identity and recovers without creation replay."""
    scenario, device = rust_scenario, rust_paired_device
    before = native_session_ids(scenario)
    receipt = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    session = receipt["session_id"]
    assert receipt["disposition"] == "READY"
    native = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(session, "synthetic fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    cached_before = device.cached_recent_history_digest(scenario.host, session)
    counters = scenario.directory / "source" / "source-counters"
    fault = counters.with_name("source-counters.fail-history")
    fault.touch(exist_ok=False)
    try:
        code, _ = device.invoke("session", "history", session, success=False)
        assert code != 0
        assert "history-read-failed" in counters.read_text(encoding="utf-8").splitlines()
        _, events = device.invoke("session", "watch", session, "--timeout", "2", success=False)
        # A bounded watch may time out cleanly. It must not emit a committed
        # baseline or replace the cache while the source history is unavailable.
        assert not any(value.get("data", {}).get("event", {}).get("type") == "message" for value in events)
        assert device.cached_recent_history_digest(scenario.host, session) == cached_before
    finally:
        fault.unlink(missing_ok=True)
    assert native_session_ids(scenario) - before == {native}
    watch = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "25")
    try:
        result = watch.wait_for_baseline(session, host=scenario.host)
        assert result["session"]["session_id"] == session
        wait(lambda: device.cached_recent_history_digest(scenario.host, session), timeout=15)
    finally:
        watch.close()
    assert native_session_ids(scenario) - before == {native}
    assert scenario.source_create_calls() == 1 and scenario.model.calls == 1


@pytest.mark.source_create_counter
def test_native_creation_unpaired_has_no_source_effect(rust_scenario):
    """An unpaired CLI cannot create or obtain a session identity from a native Host."""
    scenario = rust_scenario
    before = native_session_ids(scenario)
    stranger = Device(scenario.directory / "creation-unpaired")
    code, values = stranger.invoke("session", "create", "--host", scenario.host, success=False)
    assert code != 0
    assert all("lifecycle_receipt" not in value.get("data", {}) for value in values)
    assert native_session_ids(scenario) == before
    assert scenario.source_create_calls() == 0 and scenario.model.calls == 0
