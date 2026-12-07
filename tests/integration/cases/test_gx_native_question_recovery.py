"""GX-04 native question response recovery across isolated result faults."""

import pytest
from native_input_recovery import check_question_result_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.parametrize("phase,fault", [
    pytest.param(phase, fault, marks=pytest.mark.description(
        f"A native {phase} answer under {fault} recovers without another source answer."
    ))
    for phase in ("open", "continued") for fault in ("journal", "notification")
])
def test_gx04_native_question_answers_recover_without_replay(
    phase, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native answer remains single-shot when Host terminal persistence or notification fails."""
    check_question_result_recovery(phase, fault, rust_scenario, rust_paired_device, rust_session_id)
