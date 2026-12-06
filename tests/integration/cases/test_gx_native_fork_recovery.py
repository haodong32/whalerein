"""GX-04 native fork recovery across isolated result faults."""

import pytest
from native_mutation_recovery import check_fork_result_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("fault", [
    pytest.param("journal", marks=pytest.mark.description("A native fork with failed journal remains unknown without a second child.")),
    pytest.param("notification", marks=pytest.mark.description("A native fork with lost notification recovers its original child without a second fork.")),
])
def test_gx04_native_fork_recovers_without_replay(fault, rust_scenario, rust_paired_device, rust_session_id):
    """A native fork is not invoked again after its terminal Host result is lost."""
    check_fork_result_recovery(fault, rust_scenario, rust_paired_device, rust_session_id)
