"""Native DSH integration scenarios for questions."""

import json
import signal
import subprocess
import time

import pytest

from environment import ROOT, wait
from native_question_helpers import (
    guarded_answer_args, held_native_answer, native_root_facts,
    question_tool_result,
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


def _manage_root(scenario, trigger, native, action, *, synthetic=False):
    control = scenario.directory / "source" / "question-probe.managed"
    facts = control.with_suffix(".managed-facts")
    facts.unlink(missing_ok=True)
    control.write_text(json.dumps({"trigger": trigger, "sessionId": native, "action": action, "synthetic": synthetic}))
    scenario.request("session.state", session_id=trigger)
    return json.loads(facts.read_text())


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


def simple_open_prompt():
    return [{"id": "q1", "question": "Fixture", "options": [{"label": "Yes"}]}]


def simple_answer():
    return [{"id": "q1", "selected": ["Yes"]}]

