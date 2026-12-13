"""Cross-component operator journeys (JRNY-01 .. JRNY-21).

Each case follows one user-visible journey through the real Linux product
stack. Unit behavior is covered elsewhere; these cases only assert outcomes
that appear when Access, the broker, the Host plugin, the CLI and PostgreSQL
are combined. A failing case that exposes a product defect is kept as written
and reported with its owner domain instead of being weakened.
"""

import json

import pytest

from environment import wait
from native_question_helpers import guarded_answer_args, native_answer_count, question_tool_result, start_tool_question
from native_queue_helpers import native_user_messages

from journey_helpers import (
    invoke_approval,
    restart_access,
    start_broker,
    stop_broker,
    wait_online,
)

pytestmark = pytest.mark.chain


def _event(value):
    return value.get("data", {}).get("event") or {}




# --- JRNY-01 ----------------------------------------------------------------


# --- JRNY-03 ----------------------------------------------------------------


# --- JRNY-04 ----------------------------------------------------------------


@pytest.mark.description(
    "When the network path to Access and the broker changes, the Host leaves presence, a live watcher rebuilds its channel and later live output arrives exactly once."
)
def test_journey_network_path_change_rebuilds_the_channel(rust_scenario, rust_paired_device, rust_session_id):
    """A broker/Access path change establishes a new watch and delivers subsequent native work once."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "before path change", delivery="start-if-idle")
    original, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    watch = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "90")
    try:
        watch.wait_for_baseline(session, host=scenario.host)
        previous, = scenario.owner("active_watch_heads")
        stop_broker(scenario)
        wait_online(device, scenario.host, online=False, timeout=30)
        # Restart Access before bringing the broker back (matching conftest.py)
        # so the Host and watcher never reconnect to the outgoing Access
        # instance only to be torn down mid-handshake.
        scenario.access.close()
        scenario.start_access_process()
        start_broker(scenario)
        scenario.wait_access_ready()
        wait_online(device, scenario.host, timeout=45)
        wait(lambda: any(row[0] != previous[0] for row in scenario.owner("active_watch_heads")), timeout=45)
        watch.wait_for_baseline(session, host=scenario.host, timeout=45)

        assert scenario.request("session.send", session_id=native, request_id="source-after-path-change",
                                content="native fixture output")["outcome"] == "accepted"
        first = scenario.wait_for_assistant(native, count=2)[1]["data"]["message"]["id"]
        watch.wait(lambda value: _event(value).get("message_id") == first, timeout=25)
        scenario.wait_for_idle(native)
        sent = device.send_confirmed(session, "after path change", delivery="start-if-idle")
        second = scenario.wait_for_assistant(native, count=3)[2]["data"]["message"]["id"]
        watch.wait(lambda value: _event(value).get("message_id") == second, timeout=25)
        assert any(_event(value).get("message_id") == sent["delivery_id"] for value in watch.values)
        received = [_event(value).get("message_id") for value in watch.values if _event(value).get("role") == "ASSISTANT"]
        assert received.count(first) == received.count(second) == 1
        assert original["data"]["message"]["id"] not in received
    finally:
        watch.close()


# --- JRNY-05 ----------------------------------------------------------------


# --- JRNY-06 ----------------------------------------------------------------


# --- JRNY-08 ----------------------------------------------------------------


# --- JRNY-09 ----------------------------------------------------------------


# --- JRNY-10 ----------------------------------------------------------------


# --- JRNY-11 ----------------------------------------------------------------


# --- JRNY-13 ----------------------------------------------------------------


# --- JRNY-14 ----------------------------------------------------------------


@pytest.mark.description(
    "After an overnight disconnect with both Access and the plugin restarted, a previously committed message appears once, the pending approval resolves once and a new send works."
)
@pytest.mark.source_approval_probe
def test_journey_overnight_disconnect_and_both_restarts(rust_scenario, rust_paired_device, rust_session_id):
    """Access and Host restart preserve native history and a single pending approval."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first = device.send_confirmed(session, "before the overnight gap", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    card = scenario.start_approval(device, session)
    before = native_user_messages(scenario, native)

    scenario.plugin.close()
    scenario.access.close()
    code, values = device.invoke("session", "send", session, "--detach", "during the gap", success=False)
    assert code in {5, 7}
    assert values[-1]["data"]["target"] == {"host_id": scenario.host, "session_id": session}
    assert "reply" not in values[-1]["data"]
    assert native_user_messages(scenario, native) == before
    assert scenario.approval_facts() == []

    scenario.start_access()
    scenario.start_plugin()
    wait_online(device, scenario.host, timeout=45)
    assert device.approvals(session) == [card]
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native)
    settled = [{"decision": "allowed-once", "effect": True}]
    assert scenario.approval_facts() == settled
    code, values = invoke_approval(device, "approve", card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert scenario.approval_facts() == settled

    scenario.model.plan()
    last = device.send_confirmed(session, "after the gap", delivery="start-if-idle")
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert committed[:-1] == before
    identities = [row["source"]["rpcId"] for row in committed]
    assert identities.count(first["delivery_id"]) == identities.count(last["delivery_id"]) == 1


# --- JRNY-15 ----------------------------------------------------------------


# --- JRNY-16 ----------------------------------------------------------------


# --- JRNY-17 ----------------------------------------------------------------


# --- JRNY-18 ----------------------------------------------------------------


# --- JRNY-20 ----------------------------------------------------------------


# --- JRNY-21 ----------------------------------------------------------------


@pytest.mark.description(
    "Two operators answer the same open question: the first receipt settles it, the second receives a definitive conflict and the source consumes one answer."
)
@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_journey_two_operators_answer_one_question(rust_scenario, rust_paired_device, rust_session_id):
    """Only one of two identical answers is consumed."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    second = scenario.pair("second-question-operator")
    try:
        first_card = start_tool_question(scenario, paired_device, session, native, "open")
        second_card, = second.call("session", "question", "list", session)["batches"]
        assert first_card == second_card
        before = native_answer_count(scenario, "open")
        answer = second.directory / f"journey-answer-{second.namespace}.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        settled = paired_device.call(*guarded_answer_args(session, first_card, answer))
        assert settled["question_receipt"]["phase"] == "QUESTION_SETTLED"
        code, values = second.invoke(*guarded_answer_args(session, second_card, answer), success=False)
        assert code == 8 and values[-1]["error"]["code"] == "conflict"
        assert native_answer_count(scenario, "open") == before + 1
        assert paired_device.call("session", "question", "list", session)["batches"] == []
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
    finally:
        scenario.model.release.set()
