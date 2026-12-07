"""GX-05 partial rollout checks under the real isolated DSH adapter."""

import json
import sqlite3
import subprocess
from contextlib import closing

import pytest
from environment import ROOT, wait
from native_question_helpers import (
    guarded_answer_args, held_native_answer, native_answer_count, native_root_facts,
    question_tool_result, start_tool_question,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_question_probe
def test_gx05_native_default_open_capabilities_preserve_existing_operations(rust_scenario, rust_paired_device, rust_session_id):
    """Default production advertisement preserves send and the local provider alongside optional controls."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert any(row["session_id"] == session for row in device.sessions(scenario.host))
    created = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert created["disposition"] == "READY" and created["session_id"] != session
    assert device.call("session", "models", "--host", scenario.host)["groups"]
    assert device.call("session", "queue", "list", session)["available"]
    assert device.call("session", "question", "list", session)["batches"] == []
    assert device.call("session", "wait", session, "--timeout", "2")["reason"] == "idle"
    code, values = device.invoke("session", "fork", session, success=False)
    assert code != 0 and values[-1]["data"]["lifecycle_receipt"]["reason_code"] == "SOURCE_NO_COMPLETE_TURN"
    device.send_confirmed(session, "synthetic baseline", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert native_root_facts(scenario, native)["answered"]
    assert scenario.model.calls == 1


def _withdraw_capability(scenario, capability):
    """Record the withdrawn advertisement at the Host's normal admission boundary."""
    with closing(sqlite3.connect(scenario.hub_database)) as connection, connection:
        authority, agent, encoded = connection.execute(
            "SELECT authority_id, agent_id, capabilities FROM agents WHERE checked=1"
        ).fetchone()
        operations = json.loads(encoded)
        assert capability in operations
        operations.remove(capability)
        row = connection.execute(
            "UPDATE agents SET capabilities=? WHERE authority_id=? AND agent_id=?",
            (json.dumps(operations), authority, agent),
        )
        assert row.rowcount == 1


def test_gx05_native_disable_keeps_existing_wait_scoped(rust_scenario, rust_paired_device, rust_session_id):
    """Withdrawing wait blocks new observations while an existing scoped wait finishes."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic wait rollout turn", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    process = subprocess.Popen(
        device.args("session", "wait", session, "--timeout", "15"), cwd=ROOT,
        env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        wait(lambda: len(scenario.owner("active_waits")) == 1, timeout=10)
        _withdraw_capability(scenario, "Wait")
        # A CLI wait is composed of short transport slices. Finish the
        # admitted slice before another command can occupy its channel.
        scenario.model.release.set()
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 0 and json.loads(output)["data"]["reason"] == "idle"
        assert scenario.owner("active_waits") == []
        code, values = device.invoke("session", "wait", session, "--timeout", "2", success=False)
        assert code != 0 and values[-1]["error"]["code"] == "unsupported_capability"
        scenario.wait_for_assistant(native)
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.source_create_counter
def test_gx05_native_disable_preserves_accepted_create(rust_scenario, rust_paired_device):
    """Withdrawing creation rejects new requests while the accepted operation retains its identity."""
    scenario, device = rust_scenario, rust_paired_device
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_suffix(".hold-create")
    gate.touch(exist_ok=False)
    args = device.args("session", "create", "--host", scenario.host)
    process = subprocess.Popen(args, cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(lambda: "create-held" in counters.read_text().splitlines(), timeout=15)
        _withdraw_capability(scenario, "CreateSession")
        gate.unlink()
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 0
        receipt = json.loads(output)["data"]["lifecycle_receipt"]
        assert receipt["disposition"] == "READY"
        after = {row["session_id"] for row in device.sessions(scenario.host)}
        assert after - before == {receipt["session_id"]}
        code, values = device.invoke("session", "create", "--host", scenario.host, success=False)
        assert code != 0 and values[-1]["error"]["code"] == "unsupported_capability"
        assert scenario.source_create_calls() == 1
        assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    finally:
        gate.unlink(missing_ok=True)
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.parametrize("operation", [
    pytest.param("send", marks=pytest.mark.description("Withdrawing queue delivery preserves an already accepted native send.")),
    pytest.param("steer", marks=pytest.mark.description("Withdrawing steer delivery preserves an already accepted native steer.")),
    pytest.param("model", marks=pytest.mark.description("Withdrawing model selection preserves an already accepted native selection.")),
    pytest.param("fork", marks=pytest.mark.description("Withdrawing fork preserves an already accepted native fork.")),
    pytest.param("queue_edit", marks=pytest.mark.description("Withdrawing queue edit preserves an already accepted native edit.")),
    pytest.param("queue_remove", marks=pytest.mark.description("Withdrawing queue removal preserves an already accepted native removal.")),
    pytest.param("queue_promote", marks=pytest.mark.description("Withdrawing queue promotion preserves an already accepted native promotion.")),
])
@pytest.mark.source_operation_counter
def test_gx05_native_disable_one_inflight_mutation(operation, rust_scenario, rust_paired_device, rust_session_id):
    """Withdraw an advertised capability only after its DSH call has entered."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    text = "synthetic rollout operation"
    delivery = {"send": "enqueue-after-run", "steer": "steer"}.get(operation)
    capabilities = {
        "send": "Send", "steer": "Send", "fork": "Fork", "model": "SetModel",
        "queue_edit": "QueueEdit", "queue_remove": "QueueRemove", "queue_promote": "QueuePromote",
    }
    args = None
    alternative = None
    gate = None
    process = None
    counters = scenario.directory / "source" / "source-counters"

    def calls():
        return counters.read_text().splitlines().count(counter)

    try:
        if delivery:
            # The pinned App Server advertises one session.send capability for both modes.
            scenario.model.plan(hold=True)
            device.send_confirmed(session, "synthetic active turn", delivery="start-if-idle")
            assert scenario.model.started.wait(timeout=15)
            args = ("session", "send", session, "--detach", "--delivery", delivery, text)
            counter, entered, gate_name = "prompt", "prompt-held", "hold-prompt"
        elif operation == "fork":
            device.send_confirmed(session, "synthetic completed parent", delivery="start-if-idle")
            scenario.wait_for_assistant(native)
            scenario.wait_for_idle(native)
            args = ("session", "fork", session)
            counter, entered, gate_name = "fork", "fork-held", "hold-fork"
        elif operation == "model":
            catalog = device.call("session", "models", "--host", scenario.host)
            group = next(row for row in catalog["groups"] if len(row["models"]) >= 2)
            select = ("session", "model", "set", session, "--provider", group["id"], "--model")
            args = (*select, group["models"][0]["id"])
            alternative = (*select, group["models"][1]["id"])
            counter, entered, gate_name = "select-model", "select-model-held", "hold-select-model"
        else:
            scenario.model.plan(hold=True)
            device.send_confirmed(session, "synthetic running queue", delivery="start-if-idle")
            assert scenario.model.started.wait(timeout=15)
            for text_to_queue in ("synthetic first queued", "synthetic second queued"):
                device.send_confirmed(session, text_to_queue, delivery="enqueue-after-run")
            first, other = device.call("session", "queue", "list", session)["items"]
            verb = {"queue_edit": "edit", "queue_remove": "remove", "queue_promote": "steer"}[operation]
            extra = ("synthetic replacement",) if verb == "edit" else ()
            prefix = ("session", "queue", verb, session, "--item")
            args = (*prefix, first["item_id"], *extra)
            alternative = (*prefix, other["item_id"], *extra)
            counter, entered, gate_name = "update-queue", "queue-update-held", "hold-queue-update"

        before = calls()
        gate = counters.with_suffix("." + gate_name)
        gate.touch(exist_ok=False)
        process = subprocess.Popen(
            device.args(*args), cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        wait(lambda: entered in counters.read_text().splitlines(), timeout=15)
        _withdraw_capability(scenario, capabilities[operation])
        gate.unlink()
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 0
        data = json.loads(output)["data"]
        if delivery:
            data = device.confirm_detached_delivery(data, session, text, delivery)
        if operation.startswith("queue_"):
            data = data["command"]
        assert data["status"] == "succeeded"
        assert calls() == before + 1

        code, values = device.invoke(*(alternative or args), success=False)
        outcome = values[-1]
        if delivery and code == 0:
            code, outcome = device.settle_detached_delivery(code, outcome, session, text, delivery)
        assert code != 0 and outcome["error"]["code"] == "unsupported_capability"
        assert calls() == before + 1
        assert device.call("session", "models", "--host", scenario.host)["groups"]
    finally:
        if gate is not None:
            gate.unlink(missing_ok=True)
        scenario.model.release.set()
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_gx05_native_disable_open_answer_during_claim(rust_scenario, rust_paired_device, rust_session_id):
    """An acquired open answer completes once after its capability is withdrawn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_answer(scenario, device, session, "gx-open-answer") as (process, _, hold, _, _, native):
        _withdraw_capability(scenario, "AnswerQuestion")
        (scenario.directory / "source" / "question-probe.release-claim").touch()
        hold.unlink()
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 0
        assert json.loads(output)["data"]["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
    scenario.wait_for_idle(native)

    try:
        other = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "answer.json"
        code, values = device.invoke(*guarded_answer_args(session, other, answer), success=False)
        assert code != 0 and values[-1]["error"]["code"] == "unsupported_capability"
        assert native_answer_count(scenario, "open") == 1
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_gx05_native_disable_continued_answer_during_admission(rust_scenario, rust_paired_device, rust_session_id):
    """An accepted continued answer remains queued once after its capability is withdrawn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    other = scenario.pair("gx-other-device")
    gate = scenario.directory / "source" / "question-probe.hold-continued"
    process = None
    try:
        batch = start_tool_question(scenario, device, session, native, "continued")
        answer = scenario.directory / "gx-continued-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        args = guarded_answer_args(session, batch, answer)
        gate.touch(exist_ok=False)
        process = subprocess.Popen(
            device.args(*args, "--command-id", "gx-continued-answer"), cwd=ROOT, env=device.env(),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        wait(gate.with_suffix(".continued-held").is_file, timeout=15)
        _withdraw_capability(scenario, "AnswerQuestion")
        code, values = other.invoke(*args, success=False)
        assert code != 0 and values[-1]["error"]["code"] == "unsupported_capability"
        assert native_answer_count(scenario, "continued") == 1
        gate.unlink()
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 0
        assert json.loads(output)["data"]["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        queued, = scenario.request("question.list", session_id=native, normalize_admission=True)["items"]
        assert queued["state"] == "reply_queued"
        assert native_answer_count(scenario, "continued") == 1
    finally:
        gate.unlink(missing_ok=True)
        scenario.model.release.set()
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
