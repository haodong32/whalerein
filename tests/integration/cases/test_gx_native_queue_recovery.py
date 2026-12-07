"""GX-04 native queue control recovery across isolated result faults."""

import pytest
from native_input_recovery import check_queue_result_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_queue_probe
@pytest.mark.parametrize("action,fault", [
    pytest.param(action, fault, marks=pytest.mark.description(
        f"Native queue {action} under {fault} recovers without a second source mutation."
    ))
    for action in ("edit", "remove", "steer") for fault in ("journal", "notification")
])
def test_gx04_native_queue_actions_recover_without_replay(
    action, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """An accepted native queue mutation is never reissued after Host result recovery."""
    check_queue_result_recovery(action, fault, rust_scenario, rust_paired_device, rust_session_id)
