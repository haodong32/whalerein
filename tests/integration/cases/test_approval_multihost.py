"""APPR-07: approval routing across several authorized Hosts.

The approval identity is Host-scoped: it lives in one Host's native source and
must never be guessed. Without a Host selector the decision fails closed, and an
explicit `--host` routes to exactly that Host.
"""

import pytest

from journey_helpers import SecondHost

pytestmark = pytest.mark.chain


def _resolve_args(approval):
    return (
        "--request",
        approval["approval_id"],
        "--digest",
        approval["digest"],
        "--version",
        str(approval["version"]),
    )


@pytest.mark.description(
    "With two authorized Hosts an approval decision uses the selected default Host or an explicit override and cannot cross Host scope."
)
def test_multihost_approval_uses_default_and_honours_explicit_host(scenario, paired_device):
    other = SecondHost(scenario, suffix="approval")
    scenario.processes.extend((other.authority, other.plugin))
    other.pair(paired_device)
    second_host = other.host
    device = paired_device
    session = scenario.dsh.create_session()
    device.sessions(scenario.host)
    device.call("session", "list", "--host", second_host)
    pending = scenario.dsh.request_approval(session)
    assert device.call("status")["default_host"] == second_host
    card = device.call("session", "approval", "list", "--session", session, "--host", scenario.host)["approvals"][0]
    before = scenario.dsh.process.control("gx_effect_counts")["resolveApproval"]

    code, values = device.invoke("session", "approval", "approve", *_resolve_args(card), success=False)
    assert code == 8
    assert values[-1]["error"]["code"] == "approval_unavailable"
    assert scenario.dsh.process.control("gx_effect_counts")["resolveApproval"] == before
    assert scenario.dsh.approval(pending["approval_id"])["state"] == "pending"

    # An authorized but wrong Host cannot resolve another Host's approval.
    code, values = device.invoke(
        "session", "approval", "approve", "--host", second_host, *_resolve_args(card), success=False
    )
    assert code == 8
    assert values[-1]["error"]["code"] == "approval_unavailable"
    assert scenario.dsh.approval(pending["approval_id"])["state"] == "pending"

    resolved = device.call("session", "approval", "approve", "--host", scenario.host, *_resolve_args(card))
    assert resolved["status"] in {"host_accepted", "succeeded"}
    assert scenario.dsh.process.control("gx_effect_counts")["resolveApproval"] == before + 1
    assert scenario.dsh.approval(pending["approval_id"])["state"] == "approved"
