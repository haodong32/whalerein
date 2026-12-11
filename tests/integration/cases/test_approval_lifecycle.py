"""APPR-02/05/06/13/14: approval lifecycle across devices, TTL and the wire."""


import pytest


pytestmark = pytest.mark.chain


def _resolve(device, approval, decision="approve", digest=None, version=None):
    return device.invoke(
        "session", "approval", decision, approval["approval_id"],
        "--digest", digest if digest is not None else approval["digest"],
        "--version", str(version if version is not None else approval["version"]),
        success=False,
    )


def _error(result, expected):
    code, values = result
    assert code == 8 and values[-1]["error"]["code"] == expected


@pytest.mark.source_approval_probe
@pytest.mark.description(
    "Two devices that decide the same pending approval produce exactly one native resolution and the loser exits 8 approval_already_resolved."
)
def test_two_devices_decide_one_approval_once(rust_scenario, rust_paired_device, rust_session_id):
    scenario, first, session = rust_scenario, rust_paired_device, rust_session_id
    second = scenario.pair("second-device")
    native_id = scenario.only_native_session()
    first_card = scenario.start_approval(first, session)
    second_card, = second.approvals(session)
    assert first_card == second_card

    assert second.resolve("approve", second_card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native_id)
    _error(_resolve(first, first_card), "approval_already_resolved")
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]
    assert first.approvals(session) == second.approvals(session) == []


@pytest.mark.source_approval_probe(ttl_ms=8_000)
@pytest.mark.description(
    "After an approval TTL expiry the session is idle and a later turn can request and approve a new approval."
)
def test_ttl_expiry_returns_idle_and_next_approval_works(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    expired = scenario.start_approval(device, session)
    scenario.wait_for_idle(native_id)
    assert device.approvals(session) == []
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]

    next_card = scenario.start_approval(device, session)
    assert next_card["approval_id"] != expired["approval_id"]
    device.resolve("approve", next_card)
    scenario.wait_for_idle(native_id)
    _error(_resolve(device, expired), "approval_expired")
    assert scenario.approval_facts() == [
        {"decision": "unavailable", "effect": False},
        {"decision": "allowed-once", "effect": True},
    ]

