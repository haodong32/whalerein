"""APPR-08/09/11: keep approval decisions scoped across process restarts."""

import pytest

from environment import wait
from journey_helpers import wait_online

pytestmark = [pytest.mark.chain, pytest.mark.source_approval_probe]




@pytest.mark.description(
    "Restarting Access while an approval is pending keeps the approval visible and resolvable exactly once."
)
def test_access_restart_keeps_pending_approval_resolvable(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    scenario.access.close()
    scenario.start_access()
    wait_online(device, scenario.host)

    def recovered():
        try:
            return device.approvals(session) == [card]
        except AssertionError:
            return False

    wait(recovered, timeout=30)
    assert card["state"] == "APPROVAL_STATE_PENDING"
    assert scenario.approval_facts() == []
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]

