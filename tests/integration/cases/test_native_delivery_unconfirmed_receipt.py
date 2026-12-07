"""Native delivery unconfirmed receipt recovery over the encrypted path."""

import pytest
from native_delivery_receipt_helpers import assert_unconfirmed_delivery_recovery

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_prompt_receipt
@pytest.mark.parametrize("kind", [
    pytest.param("missing", marks=pytest.mark.description(
        "A missing native delivery receipt remains unknown across restart."
    )),
    pytest.param("negative", marks=pytest.mark.description(
        "A negative native delivery receipt remains unknown across restart."
    )),
    pytest.param("empty", marks=pytest.mark.description(
        "An empty native delivery receipt remains unknown across restart."
    )),
])
def test_native_delivery_unconfirmed_receipt_stays_unknown_after_restart(
    rust_scenario, rust_paired_device, rust_session_id, kind
):
    """After native entry, an unconfirmed return stays unknown across restart and replay."""
    assert_unconfirmed_delivery_recovery(
        rust_scenario, rust_paired_device, rust_session_id, kind, delivery="start-if-idle",
    )
