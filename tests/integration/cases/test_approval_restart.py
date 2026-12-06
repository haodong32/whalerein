"""APPR-08/09/11: keep approval decisions scoped across process restarts."""

import pytest

from environment import wait
from journey_helpers import wait_online

pytestmark = [pytest.mark.chain, pytest.mark.source_approval_probe]


def _resolve(device, approval, decision="approve"):
    return device.invoke(
        "session", "approval", decision, approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]),
        success=False,
    )


@pytest.mark.description(
    "A decision submitted while the Host is offline never reports approved, and the explicit retry after restart settles exactly once."
)
def test_offline_host_decision_is_not_approved_and_retry_is_explicit(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    scenario.plugin.close()
    wait_online(device, scenario.host, online=False, timeout=40)
    code, values = _resolve(device, card)
    assert code == 5 and values[-1]["error"]["code"] == "host_offline"
    assert len(scenario.request("approval.list", session_id=native_id)["items"]) == 1
    assert scenario.approval_facts() == []

    scenario.start_plugin()
    wait_online(device, scenario.host)
    assert device.approvals(session) == [card]
    assert scenario.approval_facts() == []
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]
    assert device.approvals(session) == []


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


@pytest.mark.description(
    "When the native approval is lost with the previous process, a late decision exits 8 approval_unavailable and never resolves twice."
)
def test_lost_pending_approval_surfaces_unavailable_not_unknown(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    assert scenario.approval_facts() == []
    scenario.restart_source()
    wait_online(device, scenario.host)
    assert scenario.only_native_session() == native_id
    assert scenario.request("approval.list", session_id=native_id)["items"] == []
    assert device.approvals(session) == []
    code, values = _resolve(device, card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_unavailable"
    assert scenario.approval_facts() == []
