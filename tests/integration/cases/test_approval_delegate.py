"""APPR-20: a delegated approval stays with the local DSH approver."""

import pytest

from environment import wait

pytestmark = pytest.mark.chain


@pytest.mark.source_approval_probe(delegate=True)
@pytest.mark.description(
    "In delegate mode the Host advertises no approvals and a remote decision exits 8 without reaching the native approval."
)
def test_delegate_mode_withholds_approval_advertisement(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    row, = device.sessions(scenario.host)
    assert row["session_id"] == session
    assert row["source_capabilities"]["approvals"] is False

    scenario.model.plan("tool")
    device.send_confirmed(session, "synthetic delegated turn", delivery="start-if-idle")
    local_pending = scenario.directory / "source" / "local-approval"
    wait(local_pending.is_file, timeout=15, process=scenario.source_process)
    assert device.approvals(session) == []
    # The local approver holds the request and the Host never minted a card.
    code, values = device.invoke(
        "session", "approval", "approve", "f" * 32,
        "--digest", "00" * 32, "--version", "1", success=False,
    )
    assert code == 8 and values[-1]["error"]["code"] == "approval_unavailable"
    assert scenario.approval_facts() == []
    assert local_pending.is_file()
    assert scenario.request("session.state", session_id=native_id)["state"]["running"]

    device.interrupt(session)
    scenario.wait_for_idle(native_id)
    assert not local_pending.is_file()
    assert scenario.approval_facts() == [{"decision": "cancelled", "effect": False}]
