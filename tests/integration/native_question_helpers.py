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
        history = scenario.request("session.history", session_id=native)["events"]
        return [event["data"]["message"] for event in history if event["type"] == "tool/result"]

    wait(lambda: len(results()) >= expected_count, timeout=5)
    committed = results()
    assert len(committed) == expected_count
    return json.loads(committed[-1]["content"][0]["text"])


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


def continued_page_question(scenario, device, session, native, name, padding=21_000):
    # Inspect membership without pulling large detail over the source RPC.
    prompt = f"{name} " + "x" * padding
    scenario.model.plan("question", question_prompt=prompt, tool_call_id=f"page-fixture-{name}")
    device.send_confirmed(session, "synthetic question page", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    wait(
        lambda: any(
            item["state"] == "continued" and item["call_id"] == f"page-fixture-{name}"
            for item in scenario.request("question.list", session_id=native, defer_content=True)["items"]
        ),
        timeout=45,
    )
    scenario.wait_for_idle(native)
    return prompt


def listed_page(device, session, prompt, cursor=None):
    args = ("session", "question", "list", session)
    page = device.call(*args, "--cursor", cursor) if cursor else device.call(*args)
    batch, = page["batches"]
    question, = batch["questions"]
    assert batch["phase"] == "QUESTION_CONTINUED" and batch["answerable"]
    assert question["question"] == prompt
    return page
