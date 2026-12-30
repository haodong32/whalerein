"""Native DSH integration scenarios for delivery."""

from contextlib import closing
import sqlite3

import pytest

from environment import wait
from native_queue_helpers import (
    delivery_id,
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
        # The queue owns the native occurrence identity. History carries the
        # delivery identity the prompt was submitted with, so an uncommitted
        # delivery must not appear there yet.
        expected = {rpc_id: by_rpc_id[rpc_id]["id"] for rpc_id in (queued["rpcId"], steer_id)}
        assert set(expected).isdisjoint({delivery_id(message) for message in native_user_messages(scenario, native)})
    wait(
        lambda: set(expected) <= {delivery_id(message) for message in native_user_messages(scenario, native)},
        timeout=30,
    )
    scenario.wait_for_idle(native)
    committed = [
        message for message in native_user_messages(scenario, native)
        if delivery_id(message) in expected
    ]
    assert len(committed) == 2 and len({message["message_id"] for message in committed}) == 2
    # The command may supply the native RPC identity. The DSH occurrence still
    # has its own identity, preserved from the queue until it commits.
    assert all(native_id != rpc_id for rpc_id, native_id in expected.items())
    assert {delivery_id(message): message["message_id"] for message in committed} == {
        rpc_id: rpc_id for rpc_id in expected
    }
    # Reply correlation moved into the plugin with RFC v1. An accepted delivery
    # resolves to its committed assistant message at the fixed source locator.
    reply = scenario.request(
        "fixture.message-reply", session_id=native, submitted_message_id=queued["rpcId"],
    )
    assert reply["state"] == "committed"
    assert reply["projection_id"] == "whalerein/dsh/v1"
    assert reply["source_locator"].startswith("dsh:seq:")
    committed_messages = scenario.wait_for_assistant(native)
    assert reply["message_id"] in {message["message_id"] for message in committed_messages}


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
    wait(
        lambda: item["rpcId"] in {delivery_id(message) for message in native_user_messages(scenario, native)},
        timeout=30,
    )
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert [delivery_id(message) for message in committed].count(item["rpcId"]) == 1
    assert [message["message_id"] for message in committed].count(item["rpcId"]) == 1


@pytest.mark.capture_delivery_replay
def test_native_delivery_receipt_identity_after_restart(rust_scenario, rust_paired_device, rust_session_id):
    """A duplicate command under a new request identity is rejected, never re-executed, and recovers by command id."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queue") as (native, [queued]):
        command = queued["rpcId"]
        occurrence = queued["id"]
        # Queue placement keeps the native occurrence identity distinct from the
        # delivery identity history records after commit.
        assert occurrence != command

    def committed_deliveries():
        return [
            delivery_id(message) for message in native_user_messages(scenario, native)
            if delivery_id(message) == command
        ]

    def journal_receipt():
        with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
            return db.execute(
                "SELECT state, result FROM journal WHERE kind = 'send' AND operation_id = ?",
                (command,),
            ).fetchone()

    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    assert committed_deliveries() == [command]
    receipt = journal_receipt()
    assert receipt[0] == "confirmed" and receipt[1]
    assert scenario.model.calls == 2
    scenario.restart_source()
    assert committed_deliveries() == [command]
    assert journal_receipt() == receipt
    status, replay = scenario.delivery_replay.replay(command)
    assert status == 403, replay
    assert replay["requestId"] and replay["commandId"] == command
    recovered = device.call("operation", "recover", command)["receipt"]
    assert recovered["command_id"] == recovered["delivery_id"] == command
    assert committed_deliveries() == [command]
    assert scenario.model.calls == 2
