"""Native DSH integration scenarios for questions."""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier
import json
import signal
import subprocess
import time

import pytest

from environment import ROOT, wait
from native_question_helpers import (
    continued_question, guarded_answer_args, held_native_answer, native_answer_count, native_root_facts,
    question_tool_result, start_tool_question,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_question_probe
def test_native_question_root_probe(rust_scenario, rust_paired_device, rust_session_id):
    """The live native root delegates once to its local provider and rejects a stale caller."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "synthetic native root", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    facts = native_root_facts(scenario, native)
    assert facts == {"observed": 1, "answered": True, "absentContinued": False, "stale": "CALLER_NOT_LIVE"}
    inventory = scenario.request("question.list", session_id=native)
    assert inventory["availability"] == "available" and inventory["items"] == []
    assert device.call("session", "question", "list", session)["batches"] == []
    assert not (scenario.directory / "source" / "question-probe.claim-events").exists()


def _lineage_fixture(scenario, device, session, mode):
    parent = scenario.only_native_session()
    device.send_confirmed(session, "synthetic native lineage parent", delivery="start-if-idle")
    scenario.wait_for_assistant(parent)
    scenario.wait_for_idle(parent)
    source = scenario.directory / "source"
    pending = source / "lineage-probe.tmp"
    pending.write_text(json.dumps({"parent": parent, "mode": mode}))
    pending.replace(source / "question-probe.lineage")
    assert scenario.request("session.state", session_id=parent)["state"]["active"]
    facts = source / "question-probe.lineage-facts"
    wait(facts.is_file, timeout=5)
    return json.loads(facts.read_text())


@pytest.mark.source_question_probe
def test_native_question_owned_child_probe(rust_scenario, rust_paired_device, rust_session_id):
    """A live Agent owned by another Agent cannot open an App Server question claim."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    facts = _lineage_fixture(scenario, device, session, "owned")
    child = facts.pop("sessionId")
    assert child
    assert facts == {"owned": True, "isRoot": False, "code": "DELEGATED_CALLER"}
    inventory = scenario.request("question.list", session_id=child)
    assert inventory["items"] == []
    assert scenario.request("question.list")["items"] == []
    assert device.call("session", "question", "list", session)["batches"] == []
    assert not (scenario.directory / "source" / "question-probe.claim-events").exists()


@pytest.mark.source_question_probe
def test_native_question_resumed_root_probe(rust_scenario, rust_paired_device, rust_session_id):
    """An independently resumed native root can answer a question despite its child lineage."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    facts = _lineage_fixture(scenario, device, session, "resumed")
    child = facts.pop("sessionId")
    assert child and facts == {"isRoot": True, "hasParent": True}
    source = scenario.directory / "source"
    (source / "question-probe.ask").write_text(json.dumps({"prompts": simple_open_prompt(), "expected": simple_answer()}))
    scenario.request("session.state", session_id=child)
    batch, = scenario.request("question.list", session_id=child)["items"]
    assert batch["answerable"] and batch["state"] == "open"
    result = scenario.request("question.answer", question_id=batch["question_id"], guard=batch["guard"],
                              answer={"answers": simple_answer()})
    assert result["outcome"] == "confirmed"
    result_facts = source / "question-probe.facts"
    wait(result_facts.is_file, timeout=5)
    assert json.loads(result_facts.read_text())["answersMatch"]
    assert scenario.request("question.list", session_id=child)["items"] == []


def _manage_root(scenario, trigger, native, action, *, synthetic=False):
    control = scenario.directory / "source" / "question-probe.managed"
    facts = control.with_suffix(".managed-facts")
    facts.unlink(missing_ok=True)
    control.write_text(json.dumps({"trigger": trigger, "sessionId": native, "action": action, "synthetic": synthetic}))
    scenario.request("session.state", session_id=trigger)
    return json.loads(facts.read_text())


@pytest.mark.source_question_probe
def test_native_question_replaced_root_guard_probe(rust_scenario, rust_session_id):
    """Real native root replacement invalidates open and projected App Server guards."""
    scenario = rust_scenario
    trigger = scenario.only_native_session()
    native = "fixture-replaced-root"
    assert _manage_root(scenario, trigger, native, "create", synthetic=True) == {"created": True}
    probe = scenario.directory / "source" / "question-probe.ask"
    probe.write_text(json.dumps({"prompts": simple_open_prompt()}))
    scenario.request("session.state", session_id=native)

    def batches():
        return {item["state"]: item for item in scenario.request("question.list", session_id=native)["items"]}

    before = batches()
    assert set(before) == {"open", "continued"}
    assert batches() == before
    assert _manage_root(scenario, trigger, native, "replace") == {"replaced": True}
    after = batches()
    assert set(after) == {"continued"}
    assert after["continued"]["answerable"]
    assert after["continued"]["question_id"] == before["continued"]["question_id"]
    assert after["continued"]["guard"] != before["continued"]["guard"]

    def answer(batch):
        return scenario.request("question.answer", question_id=batch["question_id"], guard=batch["guard"],
                                answer={"answers": simple_answer()})

    with pytest.raises(subprocess.CalledProcessError) as stale:
        answer(before["continued"])
    assert "probe failed: -32005 " in stale.value.stderr
    assert answer(before["open"]) == {"outcome": "already_resolved"}
    assert native_answer_count(scenario, "open") == native_answer_count(scenario, "continued") == 0


@pytest.mark.source_question_probe
def test_native_question_remote_open(rust_scenario, rust_paired_device, rust_session_id):
    """A live native open question settles once through an encrypted command."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        facts = scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["answerable"] and batch["phase"] == "QUESTION_OPEN"
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": simple_answer()}))
        result = device.call(*guarded_answer_args(session, batch, answer), "--command-id", "native-open-fixture")
        assert result["question_receipt"] == {"batch_id": batch["batch_id"], "phase": "QUESTION_SETTLED"}
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
        assert device.call("session", "question", "list", session)["batches"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_reconnect_keeps_live_handle(rust_scenario, rust_paired_device, rust_session_id):
    """A restarted Host sees the same native request through a fresh authenticated channel."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        facts = scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        [old] = device.call("session", "question", "list", session)["batches"]
        scenario.plugin.close()
        scenario.start_plugin()
        [current] = device.call("session", "question", "list", session)["batches"]
        assert current == old and current["answerable"]
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": simple_answer()}))
        receipt = device.call(*guarded_answer_args(session, current, answer))["question_receipt"]
        assert receipt["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_restart_does_not_recreate_handle(rust_scenario, rust_paired_device, rust_session_id):
    """Restarting the native source retires the open handle and prevents an old answer."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        [batch] = device.call("session", "question", "list", session)["batches"]
        scenario.restart_source()
        assert device.call("session", "question", "list", session)["batches"] == []
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": simple_answer()}))
        code, result = device.invoke(*guarded_answer_args(session, batch, answer), success=False)
        assert code == 8 and result[-1]["error"]["code"] == "conflict"
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_adapter_reload_does_not_recreate_handle(rust_scenario, rust_paired_device, rust_session_id):
    """A retired App Server request cannot settle a fresh native question after reload."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": simple_answer()}))
    try:
        facts = scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        old, = device.call("session", "question", "list", session)["batches"]
        assert old["answerable"]
        assert scenario.request("question.list", session_id=native)["items"]

        scenario.restart_source()
        assert scenario.only_native_session() == native
        assert scenario.request("question.list", session_id=native)["items"] == []
        assert device.call("session", "question", "list", session)["batches"] == []
        stale = guarded_answer_args(session, old, answer)
        code, result = device.invoke(*stale, success=False)
        assert code == 8 and result[-1]["error"]["code"] == "conflict"
        facts.unlink(missing_ok=True)

        scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        current, = device.call("session", "question", "list", session)["batches"]
        assert current["answerable"] and current["batch_id"] != old["batch_id"]
        code, result = device.invoke(*stale, success=False)
        assert code == 8 and result[-1]["error"]["code"] == "conflict"
        assert device.call("session", "question", "list", session)["batches"] == [current]
        assert not facts.exists()
        settled = device.call(*guarded_answer_args(session, current, answer))["question_receipt"]
        assert settled["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_remote_cancel_releases_claim(rust_scenario, rust_paired_device, rust_session_id):
    """CLI cancellation releases the native claim while the original question remains open."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command_id = "native-open-cancel-fixture"
    with held_native_answer(scenario, device, session, command_id) as (process, held, hold, args, batch, native):
        process.send_signal(signal.SIGINT)
        output, _ = process.communicate(timeout=30)
        result = json.loads(output.strip())
        assert process.returncode == 7 and result["error"]["code"] == "unknown"
        assert command_id in result["error"]["message"]
        wait(lambda: not held.exists(), timeout=5)
        pending, = scenario.request("question.list", session_id=native)["items"]
        assert pending["state"] == "open"
        hold.unlink()
        current, = device.call("session", "question", "list", session)["batches"]
        assert current == batch
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_cancel_scopes_cancellation_to_the_owner(rust_scenario, rust_paired_device, rust_session_id):
    """Only the submitting device can cancel a held answer, even on a fresh channel."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    second = scenario.pair(namespace="cancel-second-device")
    assert second.identity["device_id"] != device.identity["device_id"]
    assert second.call("host", "list")["hosts"]
    command_id = "native-cancel-command-fixture"
    cancel = ("session", "question", "cancel", session, "--command", command_id)
    with held_native_answer(scenario, device, session, command_id) as (process, held, hold, args, batch, native):
        assert second.call(*cancel)["cancellation_requested"] is False
        assert held.is_file()
        assert device.call(*cancel)["cancellation_requested"] is True
        wait(lambda: not held.exists(), timeout=15)
        output, _ = process.communicate(timeout=30)
        assert process.returncode != 0 and "QUESTION_SETTLED" not in output
        pending, = scenario.request("question.list", session_id=native)["items"]
        assert pending["state"] == "open"
        assert device.call(*cancel)["cancellation_requested"] is False
        hold.unlink()
        current, = device.call("session", "question", "list", session)["batches"]
        assert current == batch
        assert device.call(*args, "--command-id", "native-cancel-after")["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_abrupt_client_exit_releases_by_request_expiry(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """When the CLI cannot cancel explicitly, the request deadline releases its claim."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_answer(scenario, device, session, "native-killed-fixture") as (process, held, _hold, _args, batch, native):
        process.kill()
        process.communicate(timeout=5)
        scenario.model.release.set()
        time.sleep(0.25)
        assert held.is_file(), "a lost client must leave the accepted claim with its original deadline"
        wait(lambda: not held.exists(), timeout=35)
        pending, = scenario.request("question.list", session_id=native)["items"]
        assert pending["state"] == "open"
        current, = device.call("session", "question", "list", session)["batches"]
        assert current == batch and current["answerable"]


@pytest.mark.source_question_probe
@pytest.mark.parametrize("kind", [
    pytest.param("plan-review", marks=pytest.mark.description("A native plan review preserves its detail and exact selected option label.")),
    pytest.param("approval", marks=pytest.mark.description("A blocking native approval without a wait retains decision context and exact selected label.")),
])
def test_native_question_context_probe(rust_scenario, rust_paired_device, rust_session_id, kind):
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic question context", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({"kind": kind}))
        scenario.request("session.state", session_id=native)

        def questions():
            return scenario.request("question.list", session_id=native)["items"]

        wait(questions, timeout=10)
        batch, = device.call("session", "question", "list", rust_session_id)["batches"]
        question, = batch["questions"]
        assert question["intent"]["kind"] == kind and batch["phase"] == "QUESTION_OPEN"
        assert question["detail"] == "Fixture detail" and question["header"] == "Fixture header"
        assert question["options"][1]["description"] == "Deny fixture"
        if kind == "approval":
            assert question["intent"]["display"]["question"]["en"] == "Fixture display"
        answer = scenario.directory / "context-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": question["id"], "selected": ["Deny"]}]}))
        receipt = device.call(*guarded_answer_args(rust_session_id, batch, answer))["question_receipt"]
        assert receipt["phase"] == "QUESTION_SETTLED"
        facts = source / "question-probe.facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"selected": "Deny", "localCalls": 1, "localAborted": 1, "nativeClaims": 0}
        assert questions() == []
    finally:
        scenario.model.release.set()


@pytest.mark.source_wait_probe
def test_native_question_stale_handle_cannot_capture_later_request(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """A stale native handle cannot answer a new request reusing the call ID."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    pending = source / "wait-probe.reused-question"
    result = source / "wait-probe.question-answer"
    scenario.model.plan(hold=True)

    def questions():
        return scenario.request("question.list", session_id=native)["items"]

    def ask():
        pending.touch(exist_ok=False)
        scenario.request("session.state", session_id=native)
        wait(questions, timeout=10)
        question, = questions()
        return question

    def answer(question, label):
        return scenario.request(
            "question.answer", question_id=question["question_id"], guard=question["guard"],
            answer={"answers": [{"id": question["questions"][0]["id"], "selected": [label]}]},
        )["outcome"]

    try:
        device.send_confirmed(session, "synthetic question scope turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        first = ask()
        assert answer(first, "Yes") == "confirmed"
        wait(result.is_file, timeout=5)
        assert json.loads(result.read_text()) == "Yes"
        result.unlink()

        second = ask()
        assert second["call_id"] == first["call_id"]
        assert second["question_id"] != first["question_id"]
        assert second["guard"] != first["guard"]
        assert answer(first, "Yes") == "already_resolved"
        assert not result.is_file() and questions() == [second]
        assert answer(second, "No") == "confirmed"
        wait(result.is_file, timeout=5)
        assert json.loads(result.read_text()) == "No"
        assert questions() == []
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_deadline_after_claim(rust_scenario, rust_paired_device, rust_session_id):
    """The Host request deadline releases an acquired native claim without settling remotely."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    source = scenario.directory / "source"
    native = scenario.only_native_session()
    timeout_ms = 3_000
    scenario.owner("limit_answer_deadline", timeout_ms=timeout_ms)
    local = source / "question-probe.local-timed"
    local.write_text(json.dumps({"sessionId": native, "callId": "native-fixture-call"}))
    with held_native_answer(scenario, device, session, "native-claim-deadline", question_timeout=90) as (process, held, _, _, batch, _):
        assert process.poll() is None and held.is_file()
        created, expires = scenario.sql(
            "SELECT created_at, expires_at FROM requests WHERE command_id='native-claim-deadline'"
        )
        # The real Host deadline expires while the native claim is still held.
        hard_deadline = min(expires, created + timeout_ms)
        stdout, _ = process.communicate(timeout=50)
        result = json.loads(stdout.splitlines()[-1])
        assert process.returncode != 0
        assert result["error"]["code"] in {"expired", "unknown", "timeout", "unavailable"}
        assert time.time_ns() // 1_000_000 >= hard_deadline - 250
        assert not (result.get("data") or {}).get("question_receipt")
        wait(lambda: not held.is_file(), timeout=10, process=scenario.source_process)
        assert (source / "question-probe.claim-events").read_text().splitlines() == ["acquired", "released"]
        assert device.call("session", "question", "list", session)["batches"] == [batch]
        local.with_suffix(".local-timed.release").touch()
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["No"]}]
        assert device.call("session", "question", "list", session)["batches"] == []


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_claim_probe(rust_scenario, rust_paired_device, rust_session_id):
    """An actual timed wait claim is tracked by source scope and released to the next native provider."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    local = scenario.directory / "source" / "question-probe.local-timed"
    local.write_text(json.dumps({"sessionId": native, "callId": "native-fixture-call"}))
    # Create the sibling after starting the held command, while the helper
    # can still resolve the only native session without guessing its identity.
    command = "native-claim-scope"
    with held_native_answer(scenario, device, session, command) as (process, held, _hold, _args, batch, _native):
        calls = local.with_suffix(".local-timed.calls")
        wait(calls.exists, timeout=5)
        assert native_answer_count(scenario, "open") == 1
        other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
        assert not device.call("session", "question", "cancel", other, "--command", command)["cancellation_requested"]
        assert held.is_file()
        assert device.call("session", "question", "cancel", session, "--command", command)["cancellation_requested"]
        output, _ = process.communicate(timeout=20)
        assert process.returncode == 7 and json.loads(output)["error"]["code"] == "unknown"
        wait(lambda: not held.exists(), timeout=5)
        assert not device.call("session", "question", "cancel", session, "--command", command)["cancellation_requested"]
        assert device.call("session", "question", "list", session)["batches"] == [batch]
        local.with_suffix(".local-timed.release").touch(exist_ok=False)
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["No"]}]
        assert calls.read_text().splitlines() == ["requested"]
        assert native_answer_count(scenario, "open") == 1
        assert device.call("session", "question", "list", session)["batches"] == []


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.parametrize("winner", [
    pytest.param("local", marks=pytest.mark.description("When the local provider answers first, the native result is local and a late remote answer is rejected.")),
    pytest.param("remote", marks=pytest.mark.description("When the remote provider answers first, the native result settles once and its native wait claim is released.")),
    pytest.param("expiry", marks=pytest.mark.description("When no provider answers, native timeout continues and the stale remote handle is rejected.")),
    pytest.param("cancel", marks=pytest.mark.description("When the native caller cancels, the pending remote handle is removed without an answer.")),
    pytest.param("disconnect", marks=pytest.mark.description("When the remote claimant disconnects before submitting, its native claim releases and the local provider can answer.")),
    pytest.param("simultaneous", marks=pytest.mark.description("When two remote submissions race a local provider, at most one native answer is accepted and all claims are released.")),
])
def test_native_question_open_race_probe(winner, rust_scenario, rust_paired_device, rust_session_id):
    """The actual DSH waterfall settles once and releases any native claims."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    local = source / "question-probe.local-timed"
    local.write_text(json.dumps({"sessionId": native, "callId": "native-fixture-call"}))
    release_local = local.with_suffix(".local-timed.release")
    local_calls = local.with_suffix(".local-timed.calls")
    claim_events = source / "question-probe.claim-events"

    try:
        if winner in {"disconnect", "simultaneous"}:
            verify_held_question_race(scenario, device, session, native, winner, release_local)
        else:
            batch = start_tool_question(
                scenario, device, session, native, "open",
                question_timeout=8 if winner == "expiry" else None,
            )
            answer = scenario.directory / "race-answer.json"
            answer.write_text(json.dumps({"answers": simple_answer()}))
            args = guarded_answer_args(session, batch, answer)
            if winner == "local":
                release_local.touch(exist_ok=False)
                assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["No"]}]
                code, result = device.invoke(*args, success=False)
                assert code == 8 and result[-1]["error"]["code"] == "conflict"
            elif winner == "remote":
                result = device.call(*args)
                assert result["question_receipt"] == {
                    "batch_id": batch["batch_id"], "phase": "QUESTION_SETTLED",
                }
                assert question_tool_result(scenario, native)["answers"] == simple_answer()
            elif winner == "expiry":
                wait(lambda: continued_question(scenario, native), timeout=18)
                assert question_tool_result(scenario, native)["pending"] is True
                pending, = device.call("session", "question", "list", session)["batches"]
                assert pending["phase"] == "QUESTION_CONTINUED" and pending["answerable"]
                assert pending["batch_id"] != batch["batch_id"]
                code, result = device.invoke(*args, success=False)
                assert code == 8 and result[-1]["error"]["code"] == "conflict"
            else:
                assert winner == "cancel"
                assert device.interrupt(session)["status"] == "succeeded"
                scenario.wait_for_idle(native)
                history = scenario.request("session.history", session_id=native)["events"]
                [result] = [event["data"] for event in history if event["type"] == "tool/result"]
                assert result["error"]["code"] == "ASK_ABORTED"
                code, result = device.invoke(*args, success=False)
                assert code == 8 and result[-1]["error"]["code"] == "conflict"

        assert local_calls.read_text().splitlines() == ["requested"]
        events = claim_events.read_text().splitlines() if claim_events.exists() else []
        if winner in {"local", "expiry", "cancel"}:
            assert events == []
        elif winner in {"remote", "disconnect"}:
            assert events == ["acquired", "released"]
        else:
            assert events.count("acquired") == events.count("released") >= 1
        if winner != "expiry":
            assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()


def verify_held_question_race(scenario, device, session, native, winner, release_local):
    # Pair the contender before the first remote claim starts so pairing
    # latency cannot consume the original answer's remaining deadline.
    other = scenario.pair("competing-provider") if winner == "simultaneous" else None
    contender = None
    try:
        with held_native_answer(scenario, device, session, "native-question-race") as (process, held, _hold, args, _batch, _native):
            if other is None:
                process.kill()
                process.communicate(timeout=5)
                assert process.returncode == -signal.SIGKILL
                assert held.is_file()
                wait(lambda: not held.exists(), timeout=40)
                release_local.touch(exist_ok=False)
                assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["No"]}]
            else:
                contender = subprocess.Popen(
                    other.args(*args), cwd=ROOT, env=other.env(),
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                release_local.touch(exist_ok=False)
                (scenario.directory / "source" / "question-probe.release-claim").touch(exist_ok=False)
                outcomes = []
                for candidate in (process, contender):
                    output, _ = candidate.communicate(timeout=25)
                    if candidate.returncode == 0:
                        assert json.loads(output)["data"]["question_receipt"]["phase"] == "QUESTION_SETTLED"
                    outcomes.append(candidate.returncode)
                wait(lambda: not held.exists(), timeout=5)
                [answer] = question_tool_result(scenario, native)["answers"]
                assert (answer["selected"], outcomes.count(0)) in [(["Yes"], 1), (["No"], 0)]
    finally:
        if contender is not None and contender.poll() is None:
            contender.kill()
            contender.communicate(timeout=5)


def continued_answer_params(batch):
    question, = batch["questions"]
    assert question["id"] == "q1" and batch["answerable"]
    return {
        "question_id": batch["question_id"], "guard": batch["guard"],
        "answer": {"answers": [{"id": "q1", "selected": ["Yes"]}]},
        "admission_receipt": True,
    }


@pytest.mark.timed_questions
def test_native_question_continued_probe(rust_scenario, rust_paired_device, rust_session_id):
    """A timed native question is discovered from the projection and a guarded answer is queued."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question")
    device.send_confirmed(rust_session_id, "synthetic continued question", delivery="start-if-idle")
    wait(lambda: continued_question(scenario, native), timeout=15)
    batch = continued_question(scenario, native)
    reply = scenario.request("question.answer", **continued_answer_params(batch))
    assert reply["outcome"] == "reply_queued"


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.parametrize("order", [
    pytest.param("legacy-first", marks=pytest.mark.description("A live untimed question followed by a timed question retains native order.")),
    pytest.param("timed-first", marks=pytest.mark.description("A timed continued question followed by a live untimed question retains native order.")),
])
def test_native_question_mixed_order(order, rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    legacy_first = order == "legacy-first"

    def observed():
        return scenario.request("question.list", session_id=native)["items"]

    def live_untimed():
        return any(batch["questions"][0]["id"] == "legacy" and batch["state"] == "open" for batch in observed())

    def continued():
        return any(batch["questions"][0]["id"] == "q1" and batch["state"] == "continued" for batch in observed())

    scenario.model.plan("question", hold=True, question_gated=legacy_first)
    try:
        device.send_confirmed(session, "synthetic mixed question order", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        if not legacy_first:
            wait(continued, timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({
            "prompts": [{"id": "legacy", "question": "Fixture untimed question"}],
        }))
        scenario.request("session.state", session_id=native)
        wait(live_untimed, timeout=15)
        scenario.model.question_release.set()
        wait(continued, timeout=15)

        page = device.call("session", "question", "list", session)
        batch_order = [(batch["questions"][0]["id"], batch["phase"]) for batch in page["batches"]]
        expected = [("legacy", "QUESTION_OPEN"), ("q1", "QUESTION_CONTINUED")]
        assert batch_order == (expected if legacy_first else expected[::-1])
        assert native_answer_count(scenario, "continued") == 0
        assert native_answer_count(scenario, "open") == 0
        untimed = next(batch for batch in page["batches"] if batch["phase"] == "QUESTION_OPEN")
        answer = scenario.directory / "mixed-order-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "legacy", "selected": []}]}))
        reply = device.call(*guarded_answer_args(session, untimed, answer))
        assert reply["question_receipt"] == {
            "batch_id": untimed["batch_id"], "phase": "QUESTION_SETTLED",
        }
        facts = source / "question-probe.facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {
            "selected": None, "localCalls": 1, "localAborted": 1, "nativeClaims": 0,
        }
        [remaining] = observed()
        assert remaining["state"] == "continued"
    finally:
        scenario.model.question_release.set()
        scenario.model.release.set()


@pytest.mark.timed_questions
def test_native_question_stale_open_after_continuation(rust_scenario, rust_paired_device, rust_session_id):
    """The native timeout retires the open handle while leaving its continuation answerable."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question-long")
    device.send_confirmed(rust_session_id, "synthetic question becoming continued", delivery="start-if-idle")

    def open_questions():
        items = scenario.request("question.list", session_id=native)["items"]
        return [item for item in items if item["state"] == "open"]

    wait(open_questions, timeout=10)
    previous, = open_questions()
    wait(lambda: continued_question(scenario, native), timeout=10)
    pending = continued_question(scenario, native)
    assert pending["call_id"] == previous["call_id"] and pending["question_id"] != previous["question_id"]
    assert pending["guard"] != previous["guard"] and pending["answerable"]
    reply = scenario.request(
        "question.answer", question_id=previous["question_id"], guard=previous["guard"],
        answer={"answers": [{"id": "q1", "selected": ["Yes"]}]},
    )
    assert reply["outcome"] == "already_resolved"
    assert continued_question(scenario, native) == pending


@pytest.mark.timed_questions
def test_native_question_continued_admission(rust_scenario, rust_paired_device, rust_session_id):
    """A continued reply stays queued before native admission and duplicate replies are refused."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic held continued question", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        batch = continued_question(scenario, native)
        params = continued_answer_params(batch)
        assert scenario.request("question.answer", **params)["outcome"] == "reply_queued"
        assert continued_question(scenario, native) == batch
        with pytest.raises(subprocess.CalledProcessError, match="returned non-zero exit status") as error:
            scenario.request("question.answer", **params)
        assert "probe failed: -32003 " in error.value.stderr
        assert continued_question(scenario, native) == batch
    finally:
        scenario.model.release.set()
    wait(lambda: not scenario.request("question.list", session_id=native)["items"], timeout=15)
    history = scenario.request("session.history", session_id=native)
    assert sum(
        event["type"] == "user/message" and event["data"].get("source", {}).get("kind") == "user-question-reply"
        for event in history["events"]
    ) == 1


@pytest.mark.timed_questions
@pytest.mark.parametrize("shape", [
    pytest.param("unknown", marks=pytest.mark.description("Native continued answer is probed with a label not offered in its single-select question.")),
    pytest.param("duplicate", marks=pytest.mark.description("Native continued answer is probed with a repeated selected label.")),
    pytest.param("multiple", marks=pytest.mark.description("Native continued answer is probed with two labels in a single-select question.")),
    pytest.param("custom", marks=pytest.mark.description("Native continued answer is probed with a custom-only response.")),
])
@pytest.mark.source_question_probe
def test_native_question_answer_shape_probe(rust_scenario, rust_paired_device, rust_session_id, shape):
    """The native continued-answer service accepts input from the local provider."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic local continued shape", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        pending = continued_question(scenario, native)
        (source / "question-probe.continued-answer").write_text(shape)
        scenario.request("session.state", session_id=native)
        facts = source / "question-probe.continued-facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"accepted": True}
        assert continued_question(scenario, native) == pending
    finally:
        scenario.model.release.set()
    wait(lambda: not scenario.request("question.list", session_id=native)["items"], timeout=15)


@pytest.mark.parametrize("shape,count,custom", [
    pytest.param("unknown", 1, False, marks=pytest.mark.description("Native open answer accepts a provider-selected label not offered by its question.")),
    pytest.param("duplicate", 2, False, marks=pytest.mark.description("Native open answer accepts a provider's repeated selected label.")),
    pytest.param("multiple", 2, False, marks=pytest.mark.description("Native open answer accepts two labels from a single-select question.")),
    pytest.param("approval-custom", 0, True, marks=pytest.mark.description("Native blocking approval service accepts a provider's custom answer shape.")),
])
@pytest.mark.source_question_probe
def test_native_question_open_answer_shape_probe(rust_scenario, rust_paired_device, rust_session_id, shape, count, custom):
    """The native local provider can return the source's original answer shape."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic local question provider", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({"shape": shape}))
        scenario.request("session.state", session_id=native)
        facts = source / "question-probe.facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"accepted": True, "selectedCount": count, "customPresent": custom}
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.parametrize("shape,selected,custom", [
    pytest.param("unknown", ["Unknown"], None, id="unknown", marks=pytest.mark.description("A remote open answer preserves an unoffered native-accepted label.")),
    pytest.param("duplicate", ["Yes", "Yes"], None, id="duplicate", marks=pytest.mark.description("A remote open answer preserves repeated selected labels accepted by native DSH.")),
    pytest.param("multiple", ["Yes", "No"], None, id="multiple", marks=pytest.mark.description("A remote open answer preserves multiple selected labels accepted by native DSH.")),
    pytest.param("custom", [], "Fixture custom", id="custom", marks=pytest.mark.description("A remote open answer preserves native custom-only text.")),
])
@pytest.mark.source_question_probe
def test_native_question_remote_answer_shape_roundtrip(
    rust_scenario, rust_paired_device, rust_session_id, shape, selected, custom,
):
    """An encrypted ordinary answer reaches the native provider with its original labels and order."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    values = [{"id": "q1", "selected": selected}]
    if custom is not None:
        values[0]["custom"] = custom
    try:
        facts = scenario.start_question(
            device, session, [{"id": "q1", "question": "Fixture",
                               "options": [{"label": "Yes"}, {"label": "No"}]}], values,
        )
        batch, = device.call("session", "question", "list", session)["batches"]
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": selected, "custom": custom}]}))
        receipt = device.call(*guarded_answer_args(session, batch, answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_continued_replaced_root(rust_scenario, rust_paired_device, rust_session_id):
    """A continued native question cannot be answered by a retired runtime owner's guard."""
    scenario, device = rust_scenario, rust_paired_device
    trigger = scenario.only_native_session()
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    native = "fixture-managed-root"
    assert _manage_root(scenario, trigger, native, "create") == {"created": True}
    session, = {row["session_id"] for row in device.sessions(scenario.host)} - before
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(session, "synthetic continued root", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2 and continued_question(scenario, native), timeout=20)
        old, = device.call("session", "question", "list", session)["batches"]
        assert old["phase"] == "QUESTION_CONTINUED" and old["answerable"]
        assert device.call("session", "question", "list", session)["batches"] == [old]
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)
    assert _manage_root(scenario, trigger, native, "replace") == {"replaced": True}
    new, = device.call("session", "question", "list", session)["batches"]
    assert new["batch_id"] == old["batch_id"] and new["answerable"]
    assert new["digest"] != old["digest"] and new["version"] > old["version"]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": simple_answer()}))
    code, result = device.invoke(*guarded_answer_args(session, old, answer), success=False)
    assert code == 8 and result[-1]["error"]["code"] == "conflict"
    assert native_answer_count(scenario, "continued") == 0
    receipt = device.call(*guarded_answer_args(session, new, answer))["question_receipt"]
    assert receipt["phase"] == "QUESTION_REPLY_QUEUED"
    assert native_answer_count(scenario, "continued") == 1


def simple_open_prompt():
    return [{"id": "q1", "question": "Fixture", "options": [{"label": "Yes"}]}]


def simple_answer():
    return [{"id": "q1", "selected": ["Yes"]}]


@pytest.mark.timed_questions
def test_native_question_continued_remote_without_projection_override(rust_scenario, rust_paired_device, rust_session_id):
    """The encrypted client reports the actual admission of the native continued answer."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(session, "synthetic remote continuation", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        native_batch = continued_question(scenario, native)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_CONTINUED" and batch["answerable"]
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        args = guarded_answer_args(session, batch, answer)
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        queued, = device.call("session", "question", "list", session)["batches"]
        assert queued["batch_id"] == batch["batch_id"]
        assert queued["phase"] == "QUESTION_REPLY_QUEUED" and not queued["answerable"]
        assert queued["version"] > batch["version"] and queued["digest"] != batch["digest"]
        code, result = device.invoke(*args, success=False)
        assert code == 2 and result[-1]["error"]["code"] == "invalid_argument"
        assert "not answerable" in result[-1]["error"]["message"]
        with pytest.raises(subprocess.CalledProcessError) as duplicate:
            scenario.request("question.answer", **continued_answer_params(native_batch))
        assert "probe failed: -32003 " in duplicate.value.stderr
    finally:
        scenario.model.release.set()
    wait(lambda: device.call("session", "question", "list", session)["batches"] == [], timeout=15)


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_two_remote_providers_and_reused_call(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """Two encrypted devices race one native question, then an old guard cannot capture its successor."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    other = scenario.pair("second-question-device")
    assert any(row["session_id"] == session for row in other.sessions(scenario.host))
    answer = scenario.directory / "remote-race-answer.json"
    answer.write_text(json.dumps({"answers": simple_answer()}))
    try:
        first = start_tool_question(scenario, device, session, native, "open")
        source_first, = scenario.request("question.list", session_id=native)["items"]
        sibling, = other.call("session", "question", "list", session)["batches"]
        assert sibling == first
        args = guarded_answer_args(session, first, answer)
        start = Barrier(2, timeout=10)

        def submit(contender):
            start.wait()
            return contender.invoke(*args, success=False)

        with ThreadPoolExecutor(max_workers=2) as executor:
            outcomes = list(executor.map(submit, (device, other)))
        successful = [values[-1]["data"] for code, values in outcomes if code == 0]
        settled, = successful
        assert settled["question_receipt"] == {"batch_id": first["batch_id"], "phase": "QUESTION_SETTLED"}
        assert question_tool_result(scenario, native)["answers"] == simple_answer()
        assert native_answer_count(scenario, "open") == 1
        scenario.model.release.set()
        scenario.wait_for_idle(native)

        # The model repeats the tool call ID, so the new broker handle and
        # guard must still fence a delayed answer to the previous request.
        fresh = start_tool_question(scenario, device, session, native, "open")
        source_fresh, = scenario.request("question.list", session_id=native)["items"]
        assert source_fresh["call_id"] == source_first["call_id"]
        assert fresh["batch_id"] != first["batch_id"] and fresh["digest"] != first["digest"]
        code, result = device.invoke(*args, success=False)
        assert code == 8 and result[-1]["error"]["code"] == "conflict"
        assert native_answer_count(scenario, "open") == 1
        second_answer = [{"id": "q1", "selected": ["No"]}]
        answer.write_text(json.dumps({"answers": second_answer}))
        final = device.call(*guarded_answer_args(session, fresh, answer))
        assert final["question_receipt"] == {"batch_id": fresh["batch_id"], "phase": "QUESTION_SETTLED"}
        assert question_tool_result(scenario, native, expected_count=2)["answers"] == second_answer
        assert native_answer_count(scenario, "open") == 2
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_invalid_remote_answers_do_not_settle(rust_scenario, rust_paired_device, rust_session_id):
    """Malformed and misaddressed requests leave a real native open question untouched."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        facts = scenario.start_question(device, session, simple_open_prompt(), simple_answer())
        batch, = device.call("session", "question", "list", session)["batches"]
        answer = scenario.directory / "invalid-question-answer.json"
        args = guarded_answer_args(session, batch, answer)
        for answers in [
            [],
            [{"id": "other", "selected": []}],
            [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
            [{"id": "q1", "selected": [123]}],
            [{"id": "q1", "selected": [], "custom": 123}],
        ]:
            answer.write_text(json.dumps({"answers": answers}))
            code, result = device.invoke(*args, success=False)
            assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
            current, = device.call("session", "question", "list", session)["batches"]
            assert current == batch and current["answerable"] and not facts.exists()
        answer.write_text(json.dumps({"answers": simple_answer()}))
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_stale_remote_guards_do_not_settle(rust_scenario, rust_paired_device, rust_session_id):
    """Stale epoch, version, and digest fail before a real native open question settles."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    values = [{"id": "q1", "selected": ["Yes"]}]
    try:
        facts = scenario.start_question(device, session, [{
            "id": "q1", "question": "Fixture", "options": [{"label": "Yes"}],
        }], values)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["answerable"] and batch["phase"] == "QUESTION_OPEN"
        answer = scenario.directory / "stale-question-answer.json"
        answer.write_text(json.dumps({"answers": values}))
        bad_digest = ("0" if batch["digest"][0] != "0" else "1") + batch["digest"][1:]
        for changes in [{"source_epoch": "stale-epoch"}, {"version": batch["version"] + 1}, {"digest": bad_digest}]:
            code, result = device.invoke(*guarded_answer_args(session, {**batch, **changes}, answer), success=False)
            assert code == 8 and result[-1]["error"]["code"] == "conflict"
            current, = device.call("session", "question", "list", session)["batches"]
            assert current == batch and not facts.exists()
        assert device.call(*guarded_answer_args(session, batch, answer))["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_multiple_answers_are_atomic_and_preserve_labels(rust_scenario, rust_paired_device, rust_session_id):
    """A native multi-question batch rejects partial answers and preserves explicit multiple selections."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    prompts = [
        {"id": "q1", "question": "First fixture", "multiSelect": True,
         "options": [{"label": "A"}, {"label": "B"}, {"label": "C"}]},
        {"id": "q2", "question": "Second fixture", "options": [{"label": "Yes"}, {"label": "No"}]},
    ]
    values = [{"id": "q2", "selected": ["No"], "custom": "Fixture custom"}, {"id": "q1", "selected": ["C", "A"]}]
    try:
        facts = scenario.start_question(device, session, prompts, values)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert [(q["id"], q["multi_select"]) for q in batch["questions"]] == [("q1", True), ("q2", False)]
        answer = scenario.directory / "multiple-native-answer.json"
        args = guarded_answer_args(session, batch, answer)
        for rejected in [
            [{"id": "q1", "selected": ["A", "C"]}],
            [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
            [{"id": "q1", "selected": []}, {"id": "other", "selected": []}],
        ]:
            answer.write_text(json.dumps({"answers": rejected}))
            code, result = device.invoke(*args, success=False)
            assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
            current, = device.call("session", "question", "list", session)["batches"]
            assert current == batch and not facts.exists()
        answer.write_text(json.dumps({"answers": values}))
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
        assert device.call("session", "question", "list", session)["batches"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
def test_native_question_multiple_continued_answers_are_atomic(rust_scenario, rust_paired_device, rust_session_id):
    """An incomplete or ill-scoped answer queues nothing. A valid batch queues once in submitted order."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("question-multiple", hold=True)
    try:
        device.send_confirmed(session, "synthetic multiple continued questions", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        raw = continued_question(scenario, native)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert [(q["id"], q["multi_select"]) for q in batch["questions"]] == [("q1", True), ("q2", False)]
        answer = scenario.directory / "multiple-continued-answer.json"
        args = guarded_answer_args(session, batch, answer)
        for values in [
            [{"id": "q1", "selected": ["A"]}],
            [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
            [{"id": "q1", "selected": []}, {"id": "other", "selected": []}],
        ]:
            answer.write_text(json.dumps({"answers": values}))
            code, result = device.invoke(*args, success=False)
            assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
            assert continued_question(scenario, native) == raw
            assert scenario.request("session.state", session_id=native)["state"]["queue"] == []
        values = [{"id": "q2", "selected": ["No"], "custom": "Fixture custom"}, {"id": "q1", "selected": ["B", "A"]}]
        answer.write_text(json.dumps({"answers": values}))
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        assert continued_question(scenario, native) == raw
        entry, = scenario.request("session.state", session_id=native)["state"]["queue"]
        queued_answer = json.loads(entry["content"][0]["text"])
        assert queued_answer["answers"] == values
    finally:
        scenario.model.release.set()
    wait(lambda: device.call("session", "question", "list", session)["batches"] == [], timeout=15)
