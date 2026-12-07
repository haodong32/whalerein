"""Native DSH operator journeys (JRNY-02, JRNY-07, JRNY-12).

These cases need the actual pinned DSH runtime, its real Approval and Session
services, and the real settings page in Chromium. They add no product logic:
the deterministic local model and the fixture tool only make the native timing
observable.
"""

import time

import pytest

from environment import http, wait

from journey_helpers import (
    approval_args,
    assistant_texts,
    continue_process,
    host_online,
    stop_process,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


def _event(value):
    return value.get("data", {}).get("event") or {}


def _texts(event):
    return [block.get("text", "") for block in event.get("blocks", [])]


# --- JRNY-02 ----------------------------------------------------------------


@pytest.mark.description(
    "A client suspended longer than its transport keepalive rebuilds the native watch on resume and shows the reply committed during the suspension exactly once."
)
def test_journey_suspended_client_resumes_native_stream(rust_scenario, rust_paired_device, rust_session_id):
    """A background suspension retains each committed native message."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    watch = paired_device.start_watch("session", "watch", session, "--timeout", "90")
    try:
        target = {"host_id": scenario.host, "session_id": session}
        watch.wait(
            lambda value: _event(value).get("type") == "state"
            and _event(value).get("session") == target,
            timeout=20,
        )
        scenario.model.plan(hold=True)
        paired_device.send(session, "native suspend fixture", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)

        # The phone is backgrounded: the CLI process is frozen mid-stream.
        stop_process(watch.process)
        try:
            scenario.model.release.set()
            scenario.wait_for_idle(native)
            # Longer than the 10 second device keepalive, so the broker dropped
            # the half-open session while the client was suspended.
            time.sleep(17)
        finally:
            continue_process(watch.process)

        first = watch.wait(
            lambda value: _event(value).get("type") == "message"
            and _event(value).get("role") == "ASSISTANT"
            and _event(value).get("session") == target
            and any("native fixture response" in text for text in _texts(_event(value))),
            timeout=45,
        )
        first_message_id = _event(first)["message_id"]
        assert first_message_id
        time.sleep(0.3)
        reply = "native fixture response"
        assert assistant_texts(watch.values).count(reply) == 1

        # The resumed watch still receives new native turns.
        scenario.model.plan()
        paired_device.send(session, "native resume second fixture", delivery="start-if-idle")
        watch.wait(
            lambda value: _event(value).get("type") == "message"
            and _event(value).get("role") == "ASSISTANT"
            and _event(value).get("session") == target
            and bool(_event(value).get("message_id"))
            and _event(value)["message_id"] != first_message_id
            and any("native fixture response" in text for text in _texts(_event(value))),
            timeout=30,
        )
    finally:
        watch.close()


# --- JRNY-07 ----------------------------------------------------------------


@pytest.mark.description(
    "When one operator interrupts a native task while a second operator watches and holds the approval card, the second operator sees an idle session, a rejected approval and no source effect."
)
@pytest.mark.source_approval_probe
def test_journey_interrupt_while_another_operator_holds_the_approval(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """Cross-operator interruption cannot leave the second view running and pending."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    second = scenario.pair("interrupt-watch-operator")
    original = scenario.start_approval(paired_device, session)
    card, = second.approvals(session)
    assert card == original
    view = second.start_watch("session", "watch", session, "--timeout", "60")
    try:
        view.wait_for_baseline(session, host=scenario.host)
        paired_device.interrupt(session)
        scenario.wait_for_idle(native)
        wait(lambda: not second.approvals(session), timeout=20, process=scenario.plugin)
        observation = second.call("session", "wait", session, "--timeout", "3")
        assert observation["reason"] == "idle"
        assert observation["state"]["pending_input"] == []

        code, values = second.invoke("session", "approval", "approve", *approval_args(card), success=False)
        assert code != 0 and values[-1].get("data") is None
        assert scenario.approval_facts() == [{"decision": "cancelled", "effect": False}]

        # The watching operator's stream is still usable for the next turn.
        scenario.model.plan()
        paired_device.send(
            session, "cross operator recovery fixture", delivery="start-if-idle"
        )
        view.wait(
            lambda value: _event(value).get("type") == "message"
            and _event(value).get("role") == "ASSISTANT"
            and any("native fixture response" in text for text in _texts(_event(value))),
            timeout=30,
        )
    finally:
        view.close()


# --- JRNY-12 ----------------------------------------------------------------


@pytest.mark.description(
    "A lost device is identified from the Host settings device list and revoked there, while the surviving device keeps its grant and can send a native turn."
)
def test_journey_lost_device_revoked_from_settings(rust_scenario, rust_paired_device, rust_session_id):
    """The Hub settings owner state identifies and revokes only the lost device."""
    scenario, first, session = rust_scenario, rust_paired_device, rust_session_id
    lost = scenario.pair("lost-device")
    lost_id = lost.identity["device_id"]
    first_id = first.identity["device_id"]
    assert lost_id != first_id

    def known_devices():
        return {
            row["device_id"] for row in scenario.owner("snapshot")["paired_devices"] if not row["revoked"]
        }

    # The tray settings use this owner snapshot and the same revoke handler.
    assert known_devices() == {first_id, lost_id}
    with scenario.fixture_bearer(lost) as bearer:
        scenario.revoke_from_host(lost)
        assert known_devices() == {first_id}
        wait(lambda: scenario.sql(
            f"SELECT revoked_at IS NOT NULL FROM grants WHERE host_id='{scenario.host}' AND device_id='{lost_id}'"
        ) == "1", timeout=20, process=scenario.access)
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)
    assert host_online(first, scenario.host) is True
    receipt = first.send_confirmed(session, "survivor after revoke fixture", delivery="start-if-idle")
    assert receipt["status"] == "succeeded"
    native = scenario.only_native_session()
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
