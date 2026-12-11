"""Native DSH integration scenarios for wait."""

import json
import subprocess
from subprocess import CalledProcessError

import pytest

from environment import ROOT, wait

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_wait_probe
def test_native_wait_probe(rust_scenario, rust_paired_device, rust_session_id):
    """Native wait keeps timeout, cancellation, maintenance and cold state separate."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    marker = scenario.directory / "source" / "wait-probe"
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic cancellable wait", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        running = scenario.request("session.wait", session_id=native_id, timeout_ms=250)
        assert running["reason"] == "timeout" and running["state"]["running"]
        aborted = scenario.request("fixture.cancel-wait", session_id=native_id, wait_id="running")
        assert aborted == {"isolated": True, "cancelled": True, "aborted": True}
        assert scenario.request("session.state", session_id=native_id)["state"]["running"]
    finally:
        scenario.model.release.set()

    scenario.wait_for_idle(native_id)
    idle = scenario.request("session.wait", session_id=native_id, timeout_ms=3_000)
    assert idle["reason"] == "idle" and idle["state"]["active"] and not idle["state"]["running"]
    adapter_idle = device.call("session", "wait", session, "--timeout", "3")
    assert adapter_idle["reason"] == "idle" and adapter_idle["state"]["active"]
    assert "output" not in adapter_idle

    marker.with_suffix(".maintenance").touch(exist_ok=False)
    maintenance = scenario.request("session.wait", session_id=native_id, timeout_ms=3_000)
    assert maintenance["reason"] == "idle"
    assert json.loads(marker.with_suffix(".maintenance-facts").read_text()) == {
        "active": True, "running": False, "premature": False,
    }

    marker.with_suffix(".hold-output").touch(exist_ok=False)
    stopped = scenario.request(
        "fixture.cancel-wait", session_id=native_id, wait_id="output", await_output=True,
    )
    assert stopped == {"isolated": True, "cancelled": True, "aborted": True}
    assert marker.with_suffix(".output-aborted").is_file()

    marker.with_suffix(".fail-output").touch(exist_ok=False)
    with pytest.raises(CalledProcessError) as failed_output:
        scenario.request("session.wait", session_id=native_id, timeout_ms=3_000)
    assert "synthetic-private-output-marker" not in failed_output.value.stderr
    assert not marker.with_suffix(".fail-output").exists()

    marker.with_suffix(".no-state").touch(exist_ok=False)
    with pytest.raises(CalledProcessError):
        scenario.request("session.wait", session_id=native_id, timeout_ms=100)
    assert json.loads(marker.with_suffix(".state-error").read_text()) is True

    calls = scenario.model.calls
    scenario.restart_source()
    cold = scenario.request("session.wait", session_id=native_id, timeout_ms=3_000)
    assert cold["reason"] == "idle" and not cold["state"]["active"] and cold["state"]["queue"] is None
    adapter_cold = device.call("session", "wait", session, "--timeout", "3")
    assert adapter_cold["reason"] == "idle"
    assert not adapter_cold["state"]["active"] and not adapter_cold["state"]["queue_available"]
    assert scenario.model.calls == calls


def native_wait_remote_question_over_encrypted_chain(outcome, scenario, device, session):
    """Native question input disappears after an actual answer or native expiry."""
    native_id = scenario.only_native_session()
    expires = outcome == "expire"
    scenario.model.plan("text" if expires else "question-held", hold=True)
    try:
        device.send_confirmed(session, "synthetic waiting question", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        marker = scenario.directory / "source" / "wait-probe"
        if expires:
            marker.with_suffix(".expiring-question").touch(exist_ok=False)
            assert scenario.request("session.state", session_id=native_id)["state"]["running"]

        def questions():
            return scenario.request("question.list", session_id=native_id)["items"]

        wait(questions, timeout=15)
        question, = questions()
        result = device.call("session", "wait", session, "--timeout", "3")
        assert result["reason"] == "input_required"
        assert "question" in result["state"]["pending_input"]
        assert result["state"]["running"]
        if outcome == "settle":
            result = scenario.request(
                "question.answer", question_id=question["question_id"], guard=question["guard"],
                answer={"answers": [{"id": question["questions"][0]["id"], "selected": ["Yes"]}]},
            )
            assert result["outcome"] == "confirmed"
        if expires:
            result_file = marker.with_suffix(".question-expiry")
            wait(result_file.is_file, timeout=12)
            assert json.loads(result_file.read_text()) is True
        else:
            wait(lambda: scenario.model.calls >= 2, timeout=18)
        assert all(item["state"] != "open" for item in questions())
        result = device.call("session", "wait", session, "--timeout", "2")
        assert result["reason"] == "timeout" and result["state"]["pending_input"] == []
    finally:
        scenario.model.release.set()


def test_native_wait_remote_question_settled(rust_scenario, rust_paired_device, rust_session_id):
    """An answered native Remote question disappears from the encrypted wait state."""
    native_wait_remote_question_over_encrypted_chain(
        "settle", rust_scenario, rust_paired_device, rust_session_id,
    )


def native_wait_after_intermediate_slices(outcome, scenario, device, session):
    """Native slices time out before a later Agent stop or Remote input."""
    native_id = scenario.only_native_session()
    question = outcome == "input"
    scenario.model.plan(
        "question-held" if question else "text", hold=True, question_gated=question,
    )
    device.send_confirmed(session, "synthetic multi-slice wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    timeouts = scenario.directory / "source" / "wait-probe.timeouts"
    process = subprocess.Popen(
        device.args("session", "wait", session, "--timeout", "10"),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        wait(lambda: len(timeouts.read_text().splitlines()) >= 2, timeout=8, process=scenario.source_process)
        assert process.poll() is None
        assert scenario.request("session.state", session_id=native_id)["state"]["running"]
        if question:
            scenario.model.question_release.set()
        else:
            scenario.model.release.set()
        output, _ = process.communicate(timeout=12)
        assert process.returncode == 0
        result = json.loads(output)["data"]
        assert result["reason"] == ("input_required" if question else "idle")
        if question:
            assert "question" in result["state"]["pending_input"] and result["state"]["running"]
            device.interrupt(session)
            scenario.wait_for_idle(native_id)
    finally:
        scenario.model.question_release.set()
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)

