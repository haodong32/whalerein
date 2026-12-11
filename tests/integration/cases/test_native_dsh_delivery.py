"""Native DSH integration scenarios for delivery."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import sqlite3

import pytest

from environment import wait
from native_queue_helpers import (
    held_native_queue,
    native_user_messages,
    queue_journal_state,
    queue_update_count,
    retained_native_queue,
)


pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_delivery_queue_and_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Queued and steering deliveries preserve distinct identities and native placement."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued delivery") as (native, [queued]):
        receipt = device.send_confirmed(session, "synthetic steering delivery", delivery="steer")
        steer_id = receipt["delivery_id"]
        assert steer_id != queued["rpcId"]
        pending = scenario.request("queue.read", session_id=native)["items"]
        by_rpc_id = {item["rpcId"]: item for item in pending}
        assert by_rpc_id[queued["rpcId"]] == queued
        assert by_rpc_id[steer_id]["placement"] == "steering"
        assert by_rpc_id[steer_id]["id"] != queued["id"]
        expected = {rpc_id: by_rpc_id[rpc_id]["id"] for rpc_id in (queued["rpcId"], steer_id)}
        assert set(expected).isdisjoint({message["source"].get("rpcId") for message in native_user_messages(scenario, native)})
    wait(lambda: set(expected) <= {message["source"].get("rpcId") for message in native_user_messages(scenario, native)}, timeout=30)
    scenario.wait_for_idle(native)
    committed = [message for message in native_user_messages(scenario, native) if message["source"].get("rpcId") in expected]
    assert len(committed) == 2 and len({message["id"] for message in committed}) == 2
    # The command may supply the native RPC identity. The DSH occurrence
    # still has its own identity, preserved from the queue into history.
    assert all(native_id != rpc_id for rpc_id, native_id in expected.items())
    assert {message["source"]["rpcId"]: message["id"] for message in committed} == expected


def test_native_idle_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Native steering wakes an idle agent and returns an acceptance identity."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert not scenario.request("session.state", session_id=native)["state"]["running"]
    receipt = device.send_confirmed(session, "synthetic idle steer", delivery="steer")
    assert receipt["delivery_id"]
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert [message["source"].get("rpcId") for message in native_user_messages(scenario, native)] == [
        receipt["delivery_id"],
    ]


def test_native_start_if_idle_busy(rust_scenario, rust_paired_device, rust_session_id):
    """A sampled running state rejects explicit start-if-idle before native submission."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        before = [message["id"] for message in native_user_messages(scenario, native)]
        text = "synthetic busy delivery"
        code, values = device.invoke(
            "session", "send", session, "--detach", "--delivery", "start-if-idle", "--", text,
            success=False,
        )
        code, result = device.settle_detached_delivery(code, values[-1], session, text, "start-if-idle")
        assert code == 8 and result["error"]["code"] == "conflict"
        assert scenario.model.calls == 1
        assert scenario.request("queue.read", session_id=native)["items"] == []
        assert [message["id"] for message in native_user_messages(scenario, native)] == before
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)


def test_native_interrupt_keeps_queued_delivery(rust_scenario, rust_paired_device, rust_session_id):
    """An accepted queue item survives cancellation and is committed by a later turn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic retained delivery") as (native, [item]):
        assert device.interrupt(session)["status"] == "succeeded"
        scenario.wait_for_idle(native)
        assert item["id"] in retained_native_queue(scenario, native)[0]

    # Native cancellation parks pending work. The next delivery wakes the
    # queue, so observe the original item rather than using event counts.
    device.send_confirmed(session, "synthetic wake after interruption", delivery="start-if-idle")
    wait(lambda: item["id"] in retained_native_queue(scenario, native)[1], timeout=30)
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert [message["id"] for message in committed].count(item["id"]) == 1
    assert [message["source"].get("rpcId") for message in committed].count(item["rpcId"]) == 1


@pytest.mark.capture_delivery_replay
def test_native_delivery_receipt_identity_after_restart(rust_scenario, rust_paired_device, rust_session_id):
    """A consumed native request identity and its confirmed Host receipt remain stable after restart."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queue") as (native, [queued]):
        command = queued["rpcId"]
        occurrence = queued["id"]

    def committed_occurrences():
        return [item["id"] for item in native_user_messages(scenario, native) if item["source"]["rpcId"] == command]

    def journal_receipt():
        with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
            return db.execute(
                "SELECT state, result FROM journal WHERE kind = 'send' AND operation_id = ?",
                (command,),
            ).fetchone()

    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    assert committed_occurrences() == [occurrence]
    receipt = journal_receipt()
    assert receipt[0] == "confirmed" and receipt[1]
    assert scenario.model.calls == 2
    scenario.restart_source()
    assert committed_occurrences() == [occurrence]
    assert journal_receipt() == receipt
    status, replay = scenario.delivery_replay.replay(command)
    assert status in (200, 202) and replay["commandId"] == command
    recovered = device.call("operation", "recover", command)["receipt"]
    assert recovered["command_id"] == recovered["delivery_id"] == command
    assert committed_occurrences() == [occurrence]
    assert scenario.model.calls == 2


def _native_queue_revocation_barrier(scenario, device, session, *, before_mutation):
    counters = scenario.directory / "source" / "source-counters"
    stage = "queue-preflight" if before_mutation else "queue-result"
    gate = counters.with_name(f"source-counters.hold-{stage}")
    replay = scenario.delivery_replay
    with held_native_queue(scenario, device, session, "synthetic pending") as (native, [queued]):
        item = queued["id"]
        original_updates = queue_update_count(scenario)

        def native_ids():
            return [entry["id"] for entry in scenario.request("queue.read", session_id=native)["items"]]

        submitted = []
        replay.before_next_command(submitted.append)
        gate.touch(exist_ok=False)
        with ThreadPoolExecutor(max_workers=1) as executor:
            removal = executor.submit(device.invoke, "session", "queue", "remove", session, "--item", item, success=False)
            try:
                wait(lambda: f"{stage}-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=12)
                command, = submitted
                assert queue_journal_state(scenario, command) == [("admitted",)]
                assert (item in native_ids()) == before_mutation
                assert queue_update_count(scenario) == original_updates + int(not before_mutation)
                scenario.revoke_from_host(device)
                wait(lambda: queue_journal_state(scenario, command) == [("unknown",)], timeout=10)
            finally:
                gate.unlink(missing_ok=True)
            code, outcome = removal.result(timeout=45)
        assert code == 7 and outcome[-1]["error"]["code"] == "unknown"
        assert (item in native_ids()) == before_mutation
        assert queue_update_count(scenario) == original_updates + int(not before_mutation)
        assert queue_journal_state(scenario, command) == [("unknown",)]
        pending, = device.call("operation", "list")["pending_commands"]
        assert pending["command_id"] == command and pending["request_id"]

