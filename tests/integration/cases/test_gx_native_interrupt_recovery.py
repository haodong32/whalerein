"""GX-04 native interrupt recovery across isolated result faults."""

import pytest
from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count
from native_queue_helpers import held_native_queue, retained_native_queue

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("fault", [
    pytest.param("journal", marks=pytest.mark.description("A native interrupt with failed journal remains unknown without another cancel.")),
    pytest.param("notification", marks=pytest.mark.description("A native interrupt with lost notification recovers its original result without another cancel.")),
])
def test_gx04_native_interrupt_recovers_without_replay(fault, rust_scenario, rust_paired_device, rust_session_id):
    """An accepted native interrupt is not repeated when its terminal Host result is lost."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued after interrupt") as (native, [queued]):
        cancels = source_operation_count(scenario, "cancel")
        with fault_command_result(scenario, fault, "interrupt"):
            code, envelopes = device.invoke("session", "interrupt", session, success=False)
        if code == 0:
            original = envelopes[-1]["data"]
            assert original["status"] in {"host_accepted", "succeeded"}
            request = original["request_id"]
        else:
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["pending_commands"]
            request = pending["request_id"]

        terminal = None

        def recover_terminal():
            nonlocal terminal
            status, values = device.invoke("operation", "recover", request, success=False)
            if status == 0 and values[-1]["data"]["status"] == "host_accepted":
                return False
            terminal = (status, values)
            return True

        if code == 0 and original["status"] == "succeeded":
            terminal = (code, envelopes)
        else:
            wait(recover_terminal, timeout=20)
        assert source_operation_count(scenario, "cancel") == cancels + 1
        assert queued["id"] in set.union(*retained_native_queue(scenario, native))
        code, envelopes = terminal
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["status"] == "succeeded"
            command = envelopes[-1]["data"]["command_id"]
            forget_command_receipt(device, request)

        scenario.restart_source()
        assert source_operation_count(scenario, "cancel") == cancels + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0
            assert envelopes[-1]["data"]["status"] == "succeeded" and envelopes[-1]["data"]["command_id"] == command
        assert source_operation_count(scenario, "cancel") == cancels + 1
