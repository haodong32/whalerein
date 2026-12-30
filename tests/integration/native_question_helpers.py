"""Shared CLI and App Server assertions for native question journeys."""

import json
import subprocess
from contextlib import contextmanager

from environment import ROOT, wait


def guarded_answer_args(session, batch, answer):
    return (
        "session", "question", "answer", session, batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]),
        "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer),
    )


def question_tool_result(scenario, native, *, expected_count=1):
    def results():
        committed = []
        for message in scenario.request("session.history", session_id=native)["messages"]:
            for block in message.get("blocks", ()):
                if block.get("type") != "tool_activity":
                    continue
                for part in block.get("result", ()):
                    if part.get("type") != "text":
                        continue
                    try:
                        value = json.loads(part["text"])
                    except (TypeError, ValueError):
                        continue
                    if isinstance(value, dict) and "answers" in value:
                        committed.append(value)
        return committed

    wait(lambda: len(results()) >= expected_count, timeout=5)
    committed = results()
    assert len(committed) == expected_count
    return committed[-1]


def native_root_facts(scenario, native):
    """Observe a local question through the provider owned by this native root."""
    source = scenario.directory / "source"
    (source / "question-probe.root").write_text(native, encoding="utf-8")
    assert scenario.request("session.state", session_id=native)["state"]["active"]
    facts = source / "question-probe.root-facts"
    wait(facts.is_file, timeout=5)
    return json.loads(facts.read_text())


def continued_question(scenario, native):
    items = scenario.request("question.list", session_id=native)["items"]
    if len(items) == 1 and items[0]["state"] == "continued":
        return items[0]
    return None


def native_answer_count(scenario, phase):
    calls = scenario.directory / "source" / "question-probe.answer-calls"
    return calls.read_text().splitlines().count(phase) if calls.exists() else 0


def start_tool_question(scenario, device, session, native, phase, *, question_timeout=None):
    kind = "question-held" if phase == "open" else "question"
    scenario.model.plan(kind, hold=True, question_timeout=question_timeout)
    device.send_confirmed(session, "synthetic native question", delivery="start-if-idle")
    if phase == "open":
        wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=15)
    else:
        wait(lambda: scenario.model.calls >= 2 and continued_question(scenario, native), timeout=15)
    batch, = device.call("session", "question", "list", session)["batches"]
    expected = "QUESTION_OPEN" if phase == "open" else "QUESTION_CONTINUED"
    assert batch["answerable"] and batch["phase"] == expected
    return batch


@contextmanager
def held_native_answer(scenario, device, session, command_id, *, question_timeout=None):
    """Start an encrypted answer whose actual native claim stays held."""
    native = scenario.only_native_session()
    process = None
    source = scenario.directory / "source"
    hold = source / "question-probe.hold-claim"
    held = source / "question-probe.claim-held"
    try:
        # This asks from the real DSH tool so the native projection can
        # verify the final answer after the remote claim is released.
        batch = start_tool_question(
            scenario, device, session, native, "open", question_timeout=question_timeout,
        )
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        args = guarded_answer_args(session, batch, answer)
        hold.touch(exist_ok=False)
        process = subprocess.Popen(
            device.args(*args, "--command-id", command_id),
            cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        wait(held.is_file, timeout=15)
        yield process, held, hold, args, batch, native
    finally:
        hold.unlink(missing_ok=True)
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        scenario.model.release.set()

