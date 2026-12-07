"""Native delivery capabilities through the ordinary production construction path."""

import json
import sqlite3
import subprocess
from contextlib import closing
from pathlib import Path
from urllib.request import urlopen
from uuid import uuid4

import pytest
from native_delivery_receipt_helpers import assert_unconfirmed_delivery_recovery
from environment import ROOT, wait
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


@pytest.mark.capture_delivery_replay
@pytest.mark.source_prompt_receipt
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
def test_native_delivery_unconfirmed_receipt_stays_unknown_after_restart(
    rust_scenario, rust_paired_device, rust_session_id, kind
):
    """After native entry, an unconfirmed return stays unknown across restart and replay."""
    assert_unconfirmed_delivery_recovery(
        rust_scenario, rust_paired_device, rust_session_id, kind, delivery=None,
    )


def assert_launcher_delivery(scenario, device, session, launcher):
    command = Path(f"/proc/{scenario.source_process.child.pid}/cmdline").read_bytes().split(b"\0")
    assert str(launcher).encode() in command
    selected = next(item for item in device.sessions(scenario.host) if item["session_id"] == session)
    assert selected["source_capabilities"]["delivery_modes"] == ["START_IF_IDLE", "ENQUEUE_AFTER_RUN", "STEER"]
    native = scenario.only_native_session()
    scenario.model.plan()
    receipt = device.send_confirmed(session, "synthetic launcher delivery")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert [message["source"]["rpcId"] for message in native_user_messages(scenario, native)] == [receipt["delivery_id"]]
    assert scenario.model.calls == 1


@pytest.mark.wrapper_launcher
def test_native_delivery_nonstandard_launcher_open(rust_scenario, rust_paired_device, rust_session_id):
    """Native prompt capabilities are advertised when DSH starts through a custom wrapper."""
    scenario = rust_scenario
    wrapper = scenario.directory / "source" / "wrapped-dsh.mjs"
    assert wrapper.is_file()
    assert_launcher_delivery(scenario, rust_paired_device, rust_session_id, wrapper)


@pytest.mark.external_launcher
def test_native_delivery_external_official_symlink(rust_scenario, rust_paired_device, rust_session_id):
    """The official DSH CLI retains native delivery through an external npm-style symlink."""
    scenario = rust_scenario
    link = scenario.directory / "source" / "external-bin" / "dsh"
    assert link.is_symlink()
    assert_launcher_delivery(scenario, rust_paired_device, rust_session_id, link)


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


@pytest.mark.privacy_access_info_logging
@pytest.mark.capture_delivery_replay
@pytest.mark.host_metrics
def test_native_delivery_debug_cli_and_host_omit_private_message(rust_scenario, rust_paired_device, rust_session_id):
    """Verbose CLI, source, Access and durable Host receipts omit the submitted content and credentials."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan()
    marker = "synthetic-private-" + uuid4().hex
    access = Path(scenario.access.output.name)
    access_offset = access.stat().st_size
    result = subprocess.run(
        device.args("--verbose", "session", "send", "--detach", session, marker),
        cwd=ROOT, env=device.env(), capture_output=True, text=True, timeout=90, check=False,
    )
    assert result.returncode == 0
    sent = json.loads(result.stdout.splitlines()[-1])["data"]
    receipt = device.confirm_detached_delivery(sent, session, marker, None)
    assert receipt["delivery_id"] == receipt["command_id"]
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)

    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        state, durable = db.execute(
            "SELECT state, result FROM journal WHERE kind = 'send' AND operation_id = ?",
            (receipt["command_id"],),
        ).fetchone()
    assert state == "confirmed" and durable

    def access_since_send():
        with access.open("rb") as stream:
            stream.seek(access_offset)
            return stream.read()

    wait(lambda: b"host result stored" in access_since_send(), timeout=10, process=scenario.access)
    assert b"host request accepted" in access_since_send()
    with urlopen(f"http://{scenario.metrics_address}/metrics", timeout=5) as response:
        metrics = response.read()
    assert b'whalerein_hub_operations_total{kind="send",outcome="confirmed"} 1' in metrics

    # Use the real pairing response captured in memory, without a live Access
    # database read or an assertion failure that can print either credential.
    with scenario.delivery_replay.lock:
        token = scenario.delivery_replay.credentials[device.identity["device_id"]]
    secrets = [value.encode() for value in (marker, token, scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"])]
    logs = [Path(process.output.name).read_bytes() for process in [*scenario.processes, scenario.source_process]]
    for output in [result.stdout.encode(), result.stderr.encode(), durable.encode(), metrics, *logs]:
        if any(secret in output for secret in secrets):
            pytest.fail("Private delivery content or credentials appeared in diagnostics", pytrace=False)
    for path in device.data_dir.glob("cache.sqlite3*"):
        if marker.encode() in path.read_bytes():
            pytest.fail("Private message content appeared in the local command cache", pytrace=False)


def test_native_delivery_controller_lifecycle_reconnect(rust_scenario, rust_paired_device, rust_session_id):
    """A fresh native controller and Rust Host recover the same session and default queue."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    stopped_host = scenario.plugin.child
    stopped_source = scenario.source_process.child
    scenario.restart_source()
    assert stopped_host.poll() is not None and stopped_source.poll() is not None
    assert scenario.plugin.child.pid != stopped_host.pid
    assert scenario.source_process.child.pid != stopped_source.pid
    assert scenario.only_native_session() == native

    def queue_available():
        return any(
            item["session_id"] == session
            and "ENQUEUE_AFTER_RUN" in item["source_capabilities"]["delivery_modes"]
            for item in device.sessions(scenario.host)
        )

    wait(queue_available, timeout=45, process=scenario.plugin)
    with held_native_queue(scenario, device, session, "synthetic queue after controller lifecycle", native=native) as (_, [queued]):
        inbox = scenario.request("queue.read", session_id=native)["items"]
        assert [item["rpcId"] for item in inbox] == [queued["rpcId"]]
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert len(committed) == 2
    assert committed[-1]["source"]["rpcId"] == queued["rpcId"]
