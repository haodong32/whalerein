"""Delivery-mode contracts and interrupt idempotence."""

import pytest

from native_queue_helpers import native_user_messages
from native_command_recovery_helpers import source_operation_count

pytestmark = pytest.mark.chain


@pytest.mark.description(
    "start-if-idle on a running session reports conflict and queues nothing, while the same mode sends normally once the session is idle."
)
def test_start_if_idle_does_not_queue_while_running(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        first = device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        before = native_user_messages(scenario, native)
        refused = "must not queue"
        code, values = device.invoke(
            "session", "send", session, refused, "--delivery", "start-if-idle", "--detach", success=False,
        )
        code, outcome = device.settle_detached_delivery(code, values[-1], session, refused, "start-if-idle")
        assert code == 8 and outcome["error"]["code"] == "conflict"
        assert scenario.request("queue.read", session_id=native)["items"] == []
        assert native_user_messages(scenario, native) == before
        assert scenario.model.calls == 1
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)

    sent = device.send_confirmed(session, "starts only while idle", delivery="start-if-idle")
    recovered = device.call("operation", "recover", sent["delivery_id"])
    assert recovered["reply"]["state"] == "committed"
    assert recovered["receipt"]["message_id"] == sent["message_id"]
    scenario.wait_for_idle(native)
    assert [row["source"]["rpcId"] for row in native_user_messages(scenario, native)] == [
        first["delivery_id"], sent["delivery_id"],
    ]


@pytest.mark.description(
    "Interrupting an idle session succeeds, a repeated interrupt is accepted again, and wait still reports idle."
)
@pytest.mark.source_operation_counter
def test_repeated_interrupt_of_an_idle_session_remains_idle(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    original = scenario.request("session.state", session_id=native)["state"]
    assert not original["running"]
    first = device.call("session", "interrupt", session)
    second = device.call("session", "interrupt", session)
    assert first["status"] == second["status"] == "succeeded"
    assert first["command_id"] != second["command_id"]
    assert source_operation_count(scenario, "cancel") == 2
    result = device.call("session", "wait", session, "--timeout", "10")
    assert result["reason"] == "idle" and not result["state"]["running"]
    assert not scenario.request("session.state", session_id=native)["state"]["running"]
    assert native_user_messages(scenario, native) == [] and scenario.model.calls == 0
