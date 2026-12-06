"""QMQ native-DSH journeys: interrupt claims, observed model and queue state races."""

import json
import os
import subprocess

import pytest

from environment import ROOT, wait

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


@pytest.mark.description("A native interrupt during an open answer releases the claim so a later answer settles.")
def test_native_interrupt_releases_an_open_question_claim(scenario, paired_device):
    session = scenario.create()
    paired_device.sessions(scenario.host)
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    assert scenario.request("question-start-remote-fixture", sessionId=session)["started"]
    batch = None

    def capture_open_question():
        nonlocal batch
        batches = paired_device.call("session", "question", "list", "--session", session)["batches"]
        if len(batches) != 1 or batches[0]["phase"] != "QUESTION_OPEN" or not batches[0]["answerable"]:
            return False
        if batch is not None and batches[0]["batch_id"] != batch["batch_id"]:
            return False
        batch = batches[0]
        return True

    wait(capture_open_question, timeout=15, process=scenario.native)
    answer = _answer_file(scenario)
    # Hold the native claim so the interrupt lands while the answer is in flight.
    assert scenario.request("gx-hold-question-claim")["armed"]
    process = _cli(paired_device, "session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
        "--phase", batch["phase"], "--input", str(answer))
    try:
        wait(lambda: scenario.request("gx-held-question-status")["entered"], timeout=15, process=scenario.native)
        paired_device.interrupt(session)
        assert scenario.request("gx-release-question-claim")["released"]
        assert scenario.request("gx-reset-question-claim")["reset"]
        output, error = process.communicate(timeout=30)
        # The interrupted answer is definitive (conflict) or unconfirmed; it
        # must never look like the question stayed permanently busy.
        assert process.returncode in (7, 8), (process.returncode, output, error)
        # The interrupt releases the claim on the original native question.
        # Re-read its authoritative guard before answering that same batch.
        wait(capture_open_question, timeout=15, process=scenario.native)
        receipt = paired_device.call("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
            "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
            "--phase", batch["phase"], "--input", str(answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert scenario.request("question-result-remote-fixture", sessionId=session) == {"selected": "Yes", "pending": False}
    finally:
        if process.poll() is None:
            process.kill()
        try: scenario.request("gx-reset-question-claim")
        except Exception: pass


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
