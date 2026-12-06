"""Native DSH integration scenarios for wait."""

import json
import subprocess
import time

import pytest

from environment import ROOT, wait

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_wait_probe(scenario):
    """Native wait observes running timeouts, independent cancellation, and cold idle without starting work."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    running = scenario.request("native-wait", sessionId=session, timeoutMs=250)
    assert running["reason"] == "timeout" and running["running"]
    assert scenario.request("native-wait-abort", sessionId=session, timeoutMs=5000)["aborted"]
    assert scenario.request("state", sessionId=session)["running"]
    scenario.model.release.set()
    scenario.wait_idle(session)
    idle = scenario.request("native-wait", sessionId=session, timeoutMs=3000)
    assert idle["reason"] == "idle" and idle["active"] and not idle["running"]
    adapter_idle = scenario.request("adapter-wait", sessionId=session, timeoutMs=3000)
    assert adapter_idle["reason"] == "idle" and adapter_idle["state"]["active"]
    assert "output" not in adapter_idle
    maintenance = scenario.request("native-maintenance", sessionId=session)
    assert maintenance == {"active": True, "running": False, "premature": False, "reason": "idle"}
    output = scenario.request("native-output-abort", sessionId=session)
    assert output["entered"] and output["aborted"]
    assert scenario.request("native-output-failure", sessionId=session)["propagated"]
    no_first = scenario.request("native-no-first-state", sessionId=session)
    assert no_first["failed"] and no_first["waitTimeout"]
    calls = scenario.model.calls
    scenario.native.close()
    scenario.start_native()
    cold = scenario.request("native-wait", sessionId=session, timeoutMs=3000)
    assert cold["reason"] == "idle" and not cold["active"] and not cold["queueAvailable"]
    adapter_cold = scenario.request("adapter-wait-state", sessionId=session)
    assert not adapter_cold["active"] and not adapter_cold["queueAvailable"]
    assert scenario.model.calls == calls


@pytest.mark.source_wait_probe
def test_native_wait_refreshes_silent_input(rust_scenario, rust_paired_device, rust_session_id):
    """The native wait resamples input without a Session event or Agent interruption."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    scenario.model.plan(hold=True)
    marker = scenario.directory / "source" / "wait-probe"
    try:
        rust_paired_device.send_confirmed(rust_session_id, "synthetic waiting turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        before = scenario.request("session.history", session_id=session, limit=1)["head_seq"]
        marker.touch(exist_ok=False)
        started = time.monotonic()
        result = scenario.request("session.wait", session_id=session, timeout_ms=3_500)
        elapsed = time.monotonic() - started
        assert result["reason"] == "input-required"
        assert result["state"]["pendingInput"] == ["question"]
        reads = marker.with_suffix(".reads").read_text(encoding="utf-8").splitlines()
        assert len(reads) >= 2
        assert 0.7 <= elapsed < 3
        after = scenario.request("session.history", session_id=session, limit=1)["head_seq"]
        assert before == after
        assert scenario.request("session.state", session_id=session)["state"]["running"]
    finally:
        marker.unlink(missing_ok=True)
        scenario.model.release.set()


def test_native_wait_output_failure_over_encrypted_chain(scenario, paired_device):
    """A native output-read failure remains an error and does not expose its contents."""
    session = scenario.create()
    paired_device.sessions(scenario.host)
    assert scenario.request("gx-arm-wait-capability")["enabled"]
    assert scenario.request("arm-native-wait-output-failure")["armed"]
    code, envelopes = paired_device.invoke("session", "wait", session, "--timeout", "3", success=False)
    assert code != 0
    assert envelopes[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": session}}
    assert "synthetic-private-output-marker" not in json.dumps(envelopes)
    assert paired_device.call("session", "wait", session, "--timeout", "3")["reason"] == "idle"


def native_wait_remote_question_over_encrypted_chain(outcome, scenario, paired_device):
    """Native Remote input disappears after actual answer or native expiry."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    paired_device.sessions(scenario.host)
    assert scenario.request("gx-arm-wait-capability")["enabled"]
    pending = scenario.request("wait-remote-question-start", sessionId=session, config={"timed": outcome == "expire"})
    try:
        assert pending["pending"] > 0
        result = paired_device.call("session", "wait", session, "--timeout", "3")
        assert result["reason"] == "input_required"
        assert "question" in result["state"]["pending_input"]
        assert scenario.request("state", sessionId=session)["running"]
        settled = scenario.request("wait-remote-question-settle" if outcome == "settle" else "wait-remote-question-expired")
        assert settled["pending"] == 0
        assert settled["answered" if outcome == "settle" else "expired"]
        result = paired_device.call("session", "wait", session, "--timeout", "1")
        assert result["reason"] == "timeout" and result["state"]["pending_input"] == []
    finally:
        scenario.request("wait-remote-question-stop")
        scenario.model.release.set()


def test_native_wait_remote_question_settled(scenario, paired_device):
    """An answered native Remote question disappears from the encrypted wait state."""
    native_wait_remote_question_over_encrypted_chain("settle", scenario, paired_device)


def test_native_wait_remote_question_expired(scenario, paired_device):
    """An expired native Remote foreground question disappears from encrypted wait state."""
    native_wait_remote_question_over_encrypted_chain("expire", scenario, paired_device)


def native_wait_after_intermediate_slices(outcome, scenario, paired_device):
    """Real native slices time out before a later Agent stop or Remote input."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    paired_device.sessions(scenario.host)
    assert scenario.request("gx-arm-short-native-wait")["enabled"]
    process = subprocess.Popen(paired_device.args("session", 'wait', session, "--timeout", "10"), cwd=ROOT, env=paired_device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    remote = False
    try:
        wait(lambda: scenario.request("gx-native-wait-timeouts")["count"] >= 2, timeout=8, process=scenario.native)
        assert process.poll() is None
        assert scenario.request("state", sessionId=session)["running"]
        if outcome == "input":
            started = scenario.request("wait-remote-question-start", sessionId=session)
            remote = True
            assert started["pending"] > 0
        else:
            scenario.model.release.set()
        output, _ = process.communicate(timeout=10)
        assert process.returncode == 0
        result = json.loads(output)["data"]
        assert result["reason"] == ("input_required" if outcome == "input" else "idle")
        if outcome == "input":
            assert "question" in result["state"]["pending_input"]
            assert scenario.request("state", sessionId=session)["running"]
    finally:
        if remote:
            scenario.request("wait-remote-question-stop")
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_native_wait_slices_then_idle(scenario, paired_device):
    """Two native slice timeouts do not end a wait before the Agent becomes idle."""
    native_wait_after_intermediate_slices("idle", scenario, paired_device)


def test_native_wait_slices_then_remote_input(scenario, paired_device):
    """Two native slice timeouts do not hide a later native Remote input."""
    native_wait_after_intermediate_slices("input", scenario, paired_device)


def test_native_wait_claimed_approval_probe(scenario, paired_device):
    """When the adapter claims a native approval, native wait and the adapter projection expose their separate input ownership."""
    session = scenario.create()
    scenario.model.plan("tool")
    scenario.request("start", sessionId=session)
    wait(lambda: bool(paired_device.approvals(session)), process=scenario.native)
    native = scenario.request("native-wait", sessionId=session, timeoutMs=300)
    assert native["reason"] == "timeout"
    assert "approval" not in native["pendingInput"]
    assert paired_device.approvals(session)
    adapted = scenario.request("adapter-wait", sessionId=session, timeoutMs=1000)
    assert adapted["reason"] == "input-required" and adapted["state"]["pendingInput"] == ["approval"]
    paired_device.resolve("reject", paired_device.approvals(session)[0])
    scenario.wait_idle(session)
