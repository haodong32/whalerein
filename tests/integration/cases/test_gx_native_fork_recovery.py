"""GX-04 native fork recovery across isolated result faults."""

import pytest
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("fault", [
    pytest.param("journal", marks=pytest.mark.description("A native fork with failed journal remains unknown without a second child.")),
    pytest.param("notification", marks=pytest.mark.description("A native fork with lost notification recovers its original child without a second fork.")),
])
def test_gx04_native_fork_recovers_without_replay(fault, rust_scenario, rust_paired_device, rust_session_id):
    """A native fork is not invoked again after its terminal Host result is lost."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    forks = source_operation_count(scenario, "fork")
    with fault_command_result(scenario, fault, "fork"):
        code, envelopes = device.invoke("session", "fork", parent, success=False)
    assert source_operation_count(scenario, "fork") == forks + 1
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before < after
    child, = after - before
    native_after = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_after and len(native_after) == 2
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        pending, = device.call("operation", "list")["pending_commands"]
        request = pending["request_id"]
    else:
        assert code == 0
        submitted = envelopes[-1]["data"]
        receipt = submitted["lifecycle_receipt"]
        assert receipt["parent_session_id"] == parent and receipt["session_id"] == child
        request = submitted["request_id"]
        forget_command_receipt(device, request)

    scenario.restart_source()
    code, envelopes = device.invoke("operation", "recover", request, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        assert code == 0 and envelopes[-1]["data"]["lifecycle_receipt"] == receipt
    assert source_operation_count(scenario, "fork") == forks + 1
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert {row["sessionId"] for row in scenario.native_sessions()} == native_after
    assert scenario.model.calls == 1
