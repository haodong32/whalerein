"""Native delivery capabilities through the ordinary production construction path."""

import pytest
from environment import wait
from native_queue_helpers import held_native_queue, native_user_messages

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_delivery_production_construction_queue_and_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Default production capabilities accept a queued prompt and a steering prompt."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    selected = next(item for item in device.sessions(scenario.host) if item["session_id"] == session)
    assert selected["source_capabilities"]["delivery_modes"] == ["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"]
    with held_native_queue(scenario, device, session, "synthetic queued mode") as (native, [queued]):
        steer = device.send_confirmed(session, "synthetic steering mode", delivery="steer")
        pending = scenario.request("queue.read", session_id=native)["items"]
        placement = {item["rpcId"]: item["placement"] for item in pending}
        assert placement == {queued["rpcId"]: "queued", steer["delivery_id"]: "steering"}
    ids = set(placement)
    wait(lambda: ids <= {item["source"].get("rpcId") for item in native_user_messages(scenario, native)}, timeout=30)
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert len(committed) == 3
    assert len({item["source"].get("rpcId") for item in committed}) == 3


def test_native_delivery_production_construction_idle_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Without test enablement, native steer on an idle agent may wake it."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert not scenario.request("session.state", session_id=native)["state"]["running"]
    receipt = device.send_confirmed(session, "synthetic production idle steer", delivery="steer")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert scenario.model.calls == 1
    assert [item["source"].get("rpcId") for item in native_user_messages(scenario, native)] == [
        receipt["delivery_id"],
    ]


@pytest.mark.parametrize("kind", [
    pytest.param("missing", marks=pytest.mark.description(
        "A missing native queue receipt remains unknown across restart."
    )),
    pytest.param("negative", marks=pytest.mark.description(
        "A negative native queue receipt remains unknown across restart."
    )),
    pytest.param("empty", marks=pytest.mark.description(
        "An empty native queue receipt remains unknown across restart."
    )),
])
def test_native_delivery_unconfirmed_receipt_stays_unknown_after_restart(scenario, paired_device, kind):
    """After native entry, an unconfirmed return cannot create a successful receipt or cause replay."""
    import sqlite3

    session = scenario.create()
    paired_device.sessions(scenario.host)
    baseline = scenario.request("gx-user-delivery-count", sessionId=session)["count"]
    scenario.model.plan()
    assert scenario.request("arm-native-unconfirmed-after-admission", config={"kind": kind})["armed"]
    text = "synthetic delivery"
    code, values = paired_device.invoke(
        "session", "send", session, "--detach", "--", text, success=False
    )
    code, result = paired_device.settle_detached_delivery(
        code, values[-1], session, text, None
    )
    assert code != 0 and result["error"]["code"] == "unknown"
    scenario.wait_idle(session)
    assert scenario.model.calls == 1
    assert scenario.request("gx-user-delivery-count", sessionId=session)["count"] == baseline + 1
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        row = db.execute("SELECT command_id, status FROM commands ORDER BY created_at DESC LIMIT 1").fetchone()
    assert row and row[1] == "unknown"
    scenario.native.close()
    scenario.start_native()
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        assert db.execute("SELECT status FROM commands WHERE command_id=?", (row[0],)).fetchone() == ("unknown",)
    status, replay = scenario.replay_command(paired_device)
    assert status in (200, 202) and replay["commandId"] == row[0]
    assert scenario.request("gx-user-delivery-count", sessionId=session)["count"] == baseline + 1
    assert scenario.model.calls == 1


@pytest.mark.wrapper_launcher
def test_native_delivery_nonstandard_launcher_open(scenario, paired_device):
    """Delivery entry points are advertised from the native prompt service, not a launcher allowlist."""
    session = scenario.create()
    selected = next(item for item in paired_device.sessions(scenario.host) if item["session_id"] == session)
    assert selected["source_capabilities"]["delivery_modes"] == ["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"]
    scenario.model.plan()
    assert paired_device.send_confirmed(session, "synthetic queued fixture")["delivery_id"]
    scenario.wait_idle(session)
    assert scenario.model.calls == 1


@pytest.mark.external_launcher
def test_native_delivery_external_official_symlink(scenario, paired_device):
    """The standard CLI is supported when invoked through an external npm-style symlink."""
    assert scenario.request("delivery-entrypoint-symlink")["symlink"]
    session = scenario.create()
    selected = next(item for item in paired_device.sessions(scenario.host) if item["session_id"] == session)
    assert selected["source_capabilities"]["delivery_modes"] == ["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"]
    scenario.model.plan()
    receipt = paired_device.send_confirmed(session, "synthetic external symlink")
    assert receipt["delivery_id"]
    scenario.wait_idle(session)
    assert scenario.model.calls == 1


@pytest.mark.source_queue_probe
def test_native_delivery_precheck_race_rejects_before_source_entry(rust_scenario, rust_paired_device, rust_session_id):
    """A local start observed by the precheck rejects before the remote native send is entered."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    counters = scenario.directory / "source" / "source-counters"
    scenario.model.plan(hold=True)
    try:
        local = scenario.request(
            "session.send", session_id=native, request_id="synthetic-local-turn", content="synthetic local turn",
        )
        assert local["outcome"] == "accepted" and scenario.model.started.wait(timeout=15)
        text = "synthetic remote attempt"
        code, values = device.invoke(
            "session", "send", session, "--detach", "--delivery", "start-if-idle", text, success=False,
        )
        code, result = device.settle_detached_delivery(code, values[-1], session, text, "start-if-idle")
        assert code == 8 and result["error"]["code"] == "conflict"
        assert counters.read_text().splitlines().count("prompt") == 1
        assert scenario.model.calls == 1
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)


@pytest.mark.privacy_debug_logging
@pytest.mark.privacy_access_info_logging
def test_native_delivery_debug_cli_and_host_omit_private_message(scenario, paired_device):
    """Debug CLI and native adapter logs exclude a synthetic delivery body."""
    import hashlib
    import json
    import re
    import sqlite3
    import subprocess
    import uuid
    from pathlib import Path
    from environment import ROOT

    session = scenario.create()
    paired_device.sessions(scenario.host)
    scenario.model.plan()
    marker = 'synthetic-private-' + uuid.uuid4().hex
    access_log = Path(scenario.access.output.name)
    access_offset = access_log.stat().st_size
    result = subprocess.run(
        paired_device.args("session", 'send', '--detach', session, marker),
        cwd=ROOT, env=paired_device.env(), capture_output=True, text=True, timeout=90, check=False,
    )
    assert result.returncode == 0
    assert marker not in result.stdout and marker not in result.stderr
    submission = json.loads(result.stdout.splitlines()[-1])["data"]
    receipt = paired_device.confirm_detached_delivery(
        submission, session, marker, None
    )
    assert receipt["delivery_id"] and receipt["command_id"]
    scenario.wait_idle(session)
    with sqlite3.connect(scenario.directory / 'plugin/state.sqlite') as db:
        row = db.execute('SELECT result_payload FROM commands WHERE command_id=?', (receipt['command_id'],)).fetchone()
    assert row and marker.encode() not in (row[0] or b'')
    wait(lambda: 'host result stored' in access_log.read_text(errors='replace')[access_offset:], timeout=10, process=scenario.access)
    access_output = access_log.read_text(errors='replace')[access_offset:]
    assert 'host request accepted' in access_output and 'host result stored' in access_output
    outputs = [Path(process.output.name).read_text(errors='replace') for process in scenario.processes]
    assert all(marker not in output for output in outputs)
    assert any('mqtt_publish_started' in output for output in outputs)
    device_id = paired_device.identity["device_id"]
    assert re.fullmatch(r"[A-Za-z0-9_-]+", device_id)
    assert re.fullmatch(r"[A-Za-z0-9_]+", scenario.schema)
    hashes = subprocess.run(
        ["psql", "-h", "127.0.0.1", "-p", "55432", "-U", "postgres",
         "-d", "whalerein_test", "-Atc",
         f"SELECT encode(auth_hash,'hex') FROM {scenario.schema}.device_credentials "
         f"WHERE device_id='{device_id}'"],
        check=True, capture_output=True, text=True, timeout=5,
    ).stdout.splitlines()
    assert hashes
    host_token = scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"]
    for output in [result.stdout, result.stderr, *outputs]:
        # Device tokens are 32 random bytes encoded as 43 unpadded base64url characters.
        # Compare with the Access digest without reading the platform credential.
        candidates = re.findall(r"(?=([A-Za-z0-9_-]{43}))", output)
        if host_token in output or any(hashlib.sha256(value.encode()).hexdigest() in hashes for value in candidates):
            pytest.fail("credential appeared in diagnostic output", pytrace=False)
    for file in paired_device.data_dir.glob("cache.sqlite3*"):
        if marker.encode() in file.read_bytes():
            pytest.fail('message content appeared in local command cache', pytrace=False)


def test_native_delivery_controller_lifecycle_reconnect(scenario, paired_device):
    """A real Cordis controller reload restarts the host and restores default queue."""
    session = scenario.create()
    assert scenario.request("cycle-controller")["armed"]
    marker = scenario.socket.with_suffix(".sock.controller-cycle")
    wait(lambda: marker.exists() and marker.read_text() in ("recreated", "failed"), timeout=30, process=scenario.native)
    assert marker.read_text() == "recreated"
    wait(lambda: scenario.request("cycle-status") == {"newController": True, "newHost": True}, timeout=45, process=scenario.native)
    wait(lambda: scenario.request("ready").get("connected"), timeout=45, process=scenario.native)
    wait(lambda: any(item["session_id"] == session and "ENQUEUE_AFTER_RUN" in item["source_capabilities"]["delivery_modes"] for item in paired_device.sessions(scenario.host)), timeout=45, process=scenario.native)
    scenario.model.plan(hold=True)
    assert paired_device.send_confirmed(session, "synthetic after controller lifecycle")["delivery_id"]
    assert scenario.model.started.wait(timeout=15)
    queued = paired_device.send_confirmed(session, "synthetic queue after controller lifecycle")
    wait(lambda: queued["delivery_id"] in scenario.request("inbox-metadata", sessionId=session)["ids"], process=scenario.native)
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)
