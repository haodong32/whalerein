"""Native DSH integration scenarios for delivery."""

from contextlib import closing
import sqlite3

import pytest

from environment import wait
from native_queue_helpers import (
    held_native_queue,
    native_user_messages,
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
    """A duplicate command under a new request identity is rejected, never re-executed, and recovers by command id."""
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
    assert status == 403, replay
    assert replay["requestId"] and replay["commandId"] == command
    recovered = device.call("operation", "recover", command)["receipt"]
    assert recovered["command_id"] == recovered["delivery_id"] == command
    assert committed_occurrences() == [occurrence]
    assert scenario.model.calls == 2
