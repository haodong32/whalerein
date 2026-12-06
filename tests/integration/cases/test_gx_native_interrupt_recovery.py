"""GX-04 native interrupt recovery across isolated result faults."""

import pytest
from native_mutation_recovery import check_interrupt_result_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("fault", [
    pytest.param("journal", marks=pytest.mark.description("A native interrupt with failed journal remains unknown without another cancel.")),
    pytest.param("notification", marks=pytest.mark.description("A native interrupt with lost notification recovers its original result without another cancel.")),
])
def test_gx04_native_interrupt_recovers_without_replay(fault, rust_scenario, rust_paired_device, rust_session_id):
    """An accepted native interrupt is not repeated when its terminal Host result is lost."""
    check_interrupt_result_recovery(fault, rust_scenario, rust_paired_device, rust_session_id)
