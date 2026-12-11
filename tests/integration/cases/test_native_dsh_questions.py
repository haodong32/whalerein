"""Native DSH integration scenarios for questions."""

import json
import signal

import pytest

from environment import wait
from native_question_helpers import (
    guarded_answer_args, held_native_answer, question_tool_result,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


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


def simple_open_prompt():
    return [{"id": "q1", "question": "Fixture", "options": [{"label": "Yes"}]}]


def simple_answer():
    return [{"id": "q1", "selected": ["Yes"]}]

