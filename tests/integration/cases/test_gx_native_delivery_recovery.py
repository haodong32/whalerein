"""GX-04 native delivery mode recovery across isolated result faults."""


import pytest
from native_mutation_recovery import check_delivery_result_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.parametrize("delivery,fault", [
    pytest.param(delivery, fault, marks=pytest.mark.description(
        f"Native {delivery} delivery under {fault} preserves its outcome without another mutation."
    ))
    for delivery in ("enqueue-after-run", "start-if-idle", "steer")
    for fault in ("journal", "notification")
])
def test_gx04_native_delivery_modes_recover_without_replay(
    delivery, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native delivery survives a controlled result fault without a second user event."""
    check_delivery_result_recovery(delivery, fault, rust_scenario, rust_paired_device, rust_session_id)
