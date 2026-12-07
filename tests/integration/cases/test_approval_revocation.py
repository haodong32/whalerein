"""APPR-10: a revoked device cannot deliver an approval decision."""

import pytest

pytestmark = [pytest.mark.chain, pytest.mark.source_approval_probe]


def _resolve(device, approval):
    return device.invoke(
        "session", "approval", "approve", approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]),
        success=False,
    )


@pytest.mark.description(
    "A locally revoked device exits 4 not_paired for an approval decision and never reaches the Host."
)
def test_approval_after_local_revocation_is_not_paired(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    device.revoke()
    code, values = _resolve(device, approval)
    assert code == 4 and values[-1]["error"]["code"] == "not_paired"
    assert scenario.approval_facts() == []
    assert len(scenario.request("approval.list", session_id=native_id)["items"]) == 1


@pytest.mark.description(
    "When one device is revoked, the surviving device resolves the pending approval exactly once and the stale device stays local."
)
def test_revocation_and_approval_decision_order_keeps_one_winner(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, stale, session = rust_scenario, rust_paired_device, rust_session_id
    active = scenario.pair("active-device")
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(active, session)
    stale.revoke()
    assert active.resolve("approve", approval)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native_id)
    code, values = _resolve(stale, approval)
    assert code == 4 and values[-1]["error"]["code"] == "not_paired"
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]
    assert active.approvals(session) == []


@pytest.mark.description(
    "Repeating a resolved approval from the same stale guard reports approval_already_resolved instead of unknown."
)
def test_repeated_approval_decision_reports_already_resolved(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    device.resolve("reject", approval)
    scenario.wait_for_idle(native_id)
    code, values = _resolve(device, approval)
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert scenario.approval_facts() == [{"decision": "rejected", "effect": False}]
