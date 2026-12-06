"""APPR-02/05/06/13/14: approval lifecycle across devices, TTL and the wire."""

import json
import time

import pytest

from environment import wait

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


@pytest.mark.source_approval_probe(ttl_ms=12_000)
@pytest.mark.description(
    "Stale digest, stale version, a repeated decision and TTL expiry are typed refusals, and only the exact live guard grants a native effect."
)
def test_stale_approval_guards_surface_approval_codes(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    _error(_resolve(device, card, digest="00" * 32), "payload_digest_mismatch")
    _error(_resolve(device, card, version=card["version"] + 7), "approval_version_mismatch")
    assert scenario.approval_facts() == []
    assert device.approvals(session) == [card]
    device.resolve("approve", card)
    scenario.wait_for_idle(native_id)
    _error(_resolve(device, card), "approval_already_resolved")
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]

    expiring = scenario.start_approval(device, session)
    wait(lambda: len(scenario.approval_facts()) == 2, timeout=20)
    assert device.approvals(session) == []
    _error(_resolve(device, expiring), "approval_expired")
    assert scenario.approval_facts() == [
        {"decision": "allowed-once", "effect": True},
        {"decision": "unavailable", "effect": False},
    ]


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


@pytest.mark.source_approval_probe(ttl_ms=14_000)
@pytest.mark.description(
    "Two concurrent approvals have independent guards and stable list order while only the earlier deadline expires."
)
def test_concurrent_approvals_keep_independent_ttls_and_stable_order(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, first_session = rust_scenario, rust_paired_device, rust_session_id
    second_session = device.call("session", "create", "--host", scenario.host)[
        "lifecycle_receipt"
    ]["session_id"]

    def cards():
        return device.call("session", "approval", "list", "--host", scenario.host)["approvals"]

    first = scenario.start_approval(device, first_session)
    # Stagger native requests so both are readable before the first expires
    # and the second still has time for an explicit decision afterward.
    wait(lambda: time.time_ns() // 1_000_000 >= first["expires_at_unix_ms"] - 7_000, timeout=12)
    second = scenario.start_approval(device, second_session)
    assert first["approval_id"] != second["approval_id"] and first["digest"] != second["digest"]
    assert first["expires_at_unix_ms"] < second["expires_at_unix_ms"]
    assert device.approvals(first_session) == [first]
    assert device.approvals(second_session) == [second]
    for _ in range(3):
        assert cards() == [first, second]
    wait(lambda: cards() == [second], timeout=15)
    _error(_resolve(device, first), "approval_expired")
    device.resolve("approve", second)
    wait(lambda: len(scenario.approval_facts()) == 2, timeout=10)
    assert scenario.approval_facts() == [
        {"decision": "unavailable", "effect": False},
        {"decision": "allowed-once", "effect": True},
    ]


@pytest.mark.source_approval_probe(long_reason=True)
@pytest.mark.description(
    "A long native approval reason is bounded on the wire and no tool arguments or parameter fields are exposed."
)
def test_approval_reason_is_bounded_and_arguments_never_enter_the_wire(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    card = scenario.start_approval(device, session, model="tool-sensitive")
    assert 0 < len(card["reason"]) <= 512
    assert set(card) == {
        "approval_id", "session_id", "tool_name", "call_id", "reason", "digest", "version",
        "expires_at_unix_ms", "state", "decision", "instance_id", "review_action",
        "review_target", "review_impact", "review_availability",
    }
    assert "fork-synthetic-tool-parameter-b4821" not in json.dumps(card)
    assert len(card["tool_name"]) <= 128
    device.resolve("reject", card)
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "rejected", "effect": False}]
