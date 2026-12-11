"""Cross-feature workflows; a passing case proves only its named variant."""

import json
import pytest
from environment import wait
from native_question_helpers import guarded_answer_args, question_tool_result
from native_queue_helpers import held_native_queue, native_user_messages, retained_native_queue

pytestmark = pytest.mark.__getattr__("native-dsh")


def select_model(device, host, session):
    catalog = device.call("session", "models", "--host", host)
    group = next(group for group in catalog["groups"] if group["models"])
    model = group["models"][0]
    result = device.call("session", "model", "set", session, "--provider", group["id"], "--model", model["id"])
    assert result["status"] == "succeeded"
    assert result["model_selection"]["default_persistence"] == "unconfirmed"
    return {"provider": group["id"], "model": model["id"]}


def answer(device, directory, session, batch):
    path = directory / "gx-answer.json"
    path.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}), encoding="utf-8")
    return device.call(*guarded_answer_args(session, batch, path))


@pytest.mark.source_question_probe
def test_gx01_native_default_create_model_queue_open_answer(rust_scenario, rust_paired_device):
    """A native session flows through model selection, queued send, input wait and explicit open answer."""
    scenario, device = rust_scenario, rust_paired_device
    created = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    session = created["session_id"]
    assert created["disposition"] == "READY"
    assert any(row["session_id"] == session for row in device.sessions(scenario.host))
    select_model(device, scenario.host, session)
    native = scenario.only_native_session()
    scenario.model.plan("question-held", hold=True)
    try:
        sent = device.send_confirmed(session, "synthetic gx turn", delivery="enqueue-after-run")
        assert sent["status"] == "succeeded" and sent["delivery_id"]
        wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=15)
        observation = device.call("session", "wait", session, "--timeout", "3")
        assert observation["reason"] == "input_required" and "question" in observation["state"]["pending_input"]
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_OPEN"
        receipt = answer(device, scenario.directory, session, batch)
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"


def test_gx02_native_fork_model_and_independent_history(rust_scenario, rust_paired_device, rust_session_id):
    """A native fork keeps parent and child identity and history independent after a model selection."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    selected = select_model(device, scenario.host, parent)

    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    def cached(session):
        return device.cached_recent_history_digest(scenario.host, session)

    watch_parent = device.start_watch("session", "watch", parent, "--host", scenario.host, "--timeout", "40")
    try:
        watch_parent.wait_for_baseline(parent, host=scenario.host)
        wait(lambda: cached(parent), timeout=20)
        parent_before = cached(parent)
    finally:
        watch_parent.close()
    calls = scenario.model.calls

    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    child = receipt["session_id"]
    assert receipt["parent_session_id"] == parent and child != parent
    native_sessions = {row["sessionId"]: row for row in scenario.native_sessions()}
    native_child, = set(native_sessions) - {native_parent}
    cwd = native_sessions[native_parent]["cwd"]
    assert cwd and native_sessions[native_child]["cwd"] == cwd
    settings = scenario.request("model.read", session_id=native_child)["next"]
    assert {key: settings[key] for key in selected} == selected
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]
    assert scenario.model.calls == calls

    watcher = device.start_watch("session", "watch", child, "--host", scenario.host, "--timeout", "40")
    try:
        watcher.wait_for_baseline(child, host=scenario.host)
        wait(lambda: cached(child), timeout=15)
        child_before = cached(child)
        assert cached(parent) == parent_before
        scenario.model.plan()
        device.send_confirmed(child, "synthetic child", delivery="enqueue-after-run")
        scenario.wait_for_assistant(native_child, count=2)

        def committed(value):
            event = value.get("data", {}).get("event", {})
            return event.get("type") == "message" and event.get("role") == "ASSISTANT"

        watcher.wait(committed, timeout=20)
        scenario.wait_for_idle(native_child)
        wait(lambda: (digest := cached(child)) and digest != child_before, timeout=15)
        assert cached(parent) == parent_before
    finally:
        watcher.close()


def run_gx03_queue_workflow(scenario, device, session, native):
    with held_native_queue(scenario, device, session, *("synthetic pending",) * 4, native=native) as (_, queued):
        ids = [item["id"] for item in queued]
        initial = device.call("session", "queue", "list", session)
        assert [item["item_id"] for item in initial["items"]] == ids and len(set(ids)) == 4
        edit = device.call("session", "queue", "edit", session, "--item", ids[0], "replacement fixture")
        assert edit["command"]["status"] == "succeeded"
        edited = scenario.request("queue.read", session_id=native)["items"]
        assert [item["id"] for item in edited] == ids
        assert edited[0]["content"] == [{"type": "text", "text": "replacement fixture"}]
        removed = device.call("session", "queue", "remove", session, "--item", ids[1])
        assert removed["command"]["status"] == "succeeded"
        remaining = device.call("session", "queue", "list", session)["items"]
        assert [item["item_id"] for item in remaining] == [ids[0], ids[2], ids[3]]
        promoted = device.call("session", "queue", "steer", session, "--item", ids[2])
        assert promoted["command"]["status"] == "succeeded"
        changed = scenario.request("queue.read", session_id=native)["items"]
        assert next(item for item in changed if item["id"] == ids[2])["placement"] == "steering"
        interruption = device.interrupt(session)
        assert interruption["status"] in {"host_accepted", "succeeded"}
        if interruption["status"] == "host_accepted":
            wait(
                lambda: device.call("operation", "recover", interruption["request_id"])["status"] == "succeeded",
                timeout=15,
            )
        retained = set.union(*retained_native_queue(scenario, native))
        assert {ids[0], ids[2], ids[3]} <= retained and ids[1] not in retained
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"
    scenario.model.plan()
    steer = device.send_confirmed(session, "synthetic idle steer", delivery="steer")
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"
    assert steer["delivery_id"] in {message["source"]["rpcId"] for message in native_user_messages(scenario, native)}

