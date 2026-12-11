"""Native delivery capabilities through the ordinary production construction path."""

from pathlib import Path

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

