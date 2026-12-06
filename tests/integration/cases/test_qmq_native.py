"""QMQ native-DSH journeys: interrupt claims, observed model and queue state races."""

import json
import os
import subprocess

import pytest

from environment import ROOT, wait
from native_question_helpers import guarded_answer_args

pytestmark = pytest.mark.__getattr__("native-dsh")


def _cli(paired_device, *args):
    return subprocess.Popen(
        paired_device.args("--yes", *args),
        cwd=ROOT,
        env=paired_device.env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def _answer_file(scenario, name="qmq-native-answer.json"):
    path = scenario.directory / name
    path.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    return path


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.description("A native interrupt during an open answer releases the claim so a later answer settles.")
def test_native_interrupt_releases_an_open_question_claim(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    hold = source / "question-probe.hold-claim"
    held = source / "question-probe.claim-held"
    facts = source / "question-probe.facts"
    scenario.model.plan(hold=True)
    process = None
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({
            "kind": "timed", "prompts": [{"id": "q1", "question": "Fixture", "options": [{"label": "Yes"}]}],
        }), encoding="utf-8")
        scenario.request("session.state", session_id=native)
        wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=12)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_OPEN" and batch["answerable"]
        answer = _answer_file(scenario)
        hold.touch(exist_ok=False)
        process = _cli(device, *guarded_answer_args(session, batch, answer))
        wait(held.is_file, timeout=15)
        assert device.interrupt(session)["status"] == "succeeded"
        # Release must come from interrupt cancellation while the probe still
        # holds the answer before it can settle normally.
        wait(lambda: not held.exists(), timeout=15)
        output, _ = process.communicate(timeout=20)
        assert process.returncode in (7, 8)
        assert json.loads(output.splitlines()[-1])["error"]["code"] in {"unknown", "conflict"}
        assert not facts.exists()
        hold.unlink()
        current, = device.call("session", "question", "list", session)["batches"]
        assert current["batch_id"] == batch["batch_id"] and current["answerable"]
        code, envelopes = device.invoke(*guarded_answer_args(session, current, answer), success=False)
        wait(facts.is_file, timeout=10)
        assert json.loads(facts.read_text(encoding="utf-8"))["selected"] == "Yes"
        assert code == 0
        assert envelopes[-1]["data"]["question_receipt"]["phase"] == "QUESTION_SETTLED"
    finally:
        hold.unlink(missing_ok=True)
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        scenario.model.release.set()


@pytest.mark.description("The next native turn after model set reports the selected model as used.")
def test_native_model_set_is_used_by_the_next_turn(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    catalog = scenario.request("model.list")
    group = next(group for group in catalog["groups"] if len(group["models"]) >= 2)
    selected = group["models"][1]
    receipt = device.call(
        "session", "model", "set", session, "--provider", group["id"], "--model", selected["id"],
    )
    assert receipt["model_selection"]["selected"]["model"] == selected["id"]
    scenario.model.plan()
    device.send_confirmed(session, "synthetic model turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    observed = scenario.request("model.read", session_id=native)
    assert observed["last_used"]["model"] == selected["id"]
    assert observed["pending"] is None
    assert observed["next"]["model"] == selected["id"]


@pytest.mark.source_queue_probe
@pytest.mark.description("A queue promotion whose session goes idle before the native update never claims a silent success.")
def test_native_queue_promotion_state_race_is_observable(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_suffix(".hold-promotion")
    process = None
    try:
        device.send_confirmed(session, "synthetic active queue turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        scenario.request("session.send", session_id=native, mode="queue", content="synthetic queued turn")

        def queue():
            return device.call("session", "queue", "list", session)["items"]

        wait(queue, timeout=10)
        pending, = queue()
        gate.touch(exist_ok=False)
        process = _cli(device, "session", "queue", "steer", session, "--item", pending["item_id"])
        wait(lambda: "promotion-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=12)
        scenario.model.release.set()
        assert len(scenario.wait_for_assistant(native, count=2)) == 2
        scenario.wait_for_idle(native)
        gate.unlink()
        output, _ = process.communicate(timeout=20)
        assert process.returncode in (7, 8)
        assert json.loads(output)["error"]["code"] in ("unknown", "conflict")
        assert counters.read_text(encoding="utf-8").splitlines().count("update-queue") == 1
        assert queue() == []
    finally:
        gate.unlink(missing_ok=True)
        scenario.model.release.set()
        if process and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
