"""Host presence-driven release of an abruptly disconnected question claimant."""

import json
import signal
import sqlite3
import subprocess
import time
from contextlib import closing

import pytest

from environment import ROOT, wait
from native_question_helpers import held_native_answer, question_tool_result


pytestmark = pytest.mark.__getattr__("native-dsh")


def _lease(scenario, command):
    """Read exact lease metadata without fetching the command or answer payload."""
    with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as access:
        return access.execute(
            "SELECT client_lease_state, client_lease_until, cancel_published_at IS NOT NULL, status "
            "FROM requests WHERE command_id = ?",
            (command,),
        ).fetchone()


def _assert_expired_claim(scenario, device, session, command, held, batch, started):
    deadline = started + 15
    def expired():
        state, _, _, status = _lease(scenario, command)
        if state == "expired":
            return True
        assert status in {"received", "host_accepted"}, f"Access ended an owned request before lease expiry ({status})"
        return False

    wait(expired, timeout=max(0.1, deadline - time.monotonic()), process=scenario.access)
    wait(lambda: _lease(scenario, command)[2], timeout=max(0.1, deadline - time.monotonic()), process=scenario.access)
    wait(lambda: not held.exists(), timeout=max(0.1, deadline - time.monotonic()), process=scenario.source_process)
    assert time.monotonic() < deadline
    claims = scenario.directory / "source" / "question-probe.claim-events"
    assert claims.read_text().splitlines() == ["acquired", "released"]
    assert device.call("session", "question", "list", session)["batches"] == [batch]


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_simulated_presence_releases_claim(rust_scenario, rust_paired_device, rust_session_id):
    """A real observation disconnect leaves a live HTTP answer claim until its own lease expires."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-watch-disconnect"
    with held_native_answer(scenario, device, session, command) as (process, held, hold, args, batch, native):
        watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "40")
        try:
            watcher.wait_for_baseline(session, host=scenario.host)
            assert len(scenario.owner("active_watch_heads")) == 1
            watcher.process.kill()
            assert watcher.wait_exit(timeout=5) == -signal.SIGKILL
            wait(lambda: not scenario.owner("active_watch_heads"), timeout=6, process=scenario.plugin)
            assert process.poll() is None and held.is_file()
            assert _lease(scenario, command)[0] == "live"
        finally:
            watcher.close()

        started = time.monotonic()
        process.kill()
        process.communicate(timeout=5)
        time.sleep(3)
        assert held.is_file() and _lease(scenario, command)[0] == "live"
        _assert_expired_claim(scenario, device, session, command, held, batch, started)
        hold.unlink()
        receipt = device.call(*args, "--command-id", "presence-after-watch-disconnect")["question_receipt"]
        assert receipt["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_abrupt_kill_releases_by_http_lease(rust_scenario, rust_paired_device, rust_session_id):
    """Stopping a CLI without cleanup releases its exact App Server claim through Access lease expiry."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-abrupt-kill"
    with held_native_answer(scenario, device, session, command) as (process, held, hold, args, batch, native):
        assert _lease(scenario, command)[0] == "live"
        started = time.monotonic()
        process.kill()
        process.communicate(timeout=5)
        assert process.returncode == -signal.SIGKILL
        _assert_expired_claim(scenario, device, session, command, held, batch, started)
        hold.unlink()
        receipt = device.call(*args, "--command-id", "lease-after-kill")["question_receipt"]
        assert receipt["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_half_open_releases_claim(rust_scenario, rust_paired_device, rust_session_id):
    """A suspended CLI stops polling and loses the claim while its process still exists."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-half-open"
    with held_native_answer(scenario, device, session, command) as (process, held, _hold, _args, batch, _native):
        assert _lease(scenario, command)[0] == "live"
        started = time.monotonic()
        process.send_signal(signal.SIGSTOP)
        _assert_expired_claim(scenario, device, session, command, held, batch, started)
        assert process.poll() is None


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_heartbeat_prevents_early_release(rust_scenario, rust_paired_device, rust_session_id):
    """Polling extends the same lease past its first window and death ends only that claim."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-heartbeat"
    with held_native_answer(scenario, device, session, command) as (process, held, _hold, _args, batch, _native):
        initial = _lease(scenario, command)
        # Cross the original 10-second lease while the bounded foreground
        # command is still polling its result.
        time.sleep(10.25)
        current = _lease(scenario, command)
        assert current[0] == "live" and current[1] > initial[1]
        assert held.is_file()
        assert process.poll() is None
        started = time.monotonic()
        process.kill()
        process.communicate(timeout=5)
        _assert_expired_claim(scenario, device, session, command, held, batch, started)


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_reconnect_within_lease_keeps_claim(rust_scenario, rust_paired_device, rust_session_id):
    """Resumed polling renews the original lease before expiry without releasing its native claim."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-resumed"
    with held_native_answer(scenario, device, session, command) as (process, held, _hold, _args, batch, _native):
        initial = _lease(scenario, command)
        entered = time.monotonic()
        process.send_signal(signal.SIGSTOP)
        time.sleep(5)
        paused = _lease(scenario, command)
        assert paused[0] == "live" and held.is_file()
        process.send_signal(signal.SIGCONT)
        wait(lambda: _lease(scenario, command)[1] > max(initial[1], paused[1]), timeout=5)
        time.sleep(max(0, 10.25 - (time.monotonic() - entered)))
        assert _lease(scenario, command)[0] == "live"
        assert held.is_file()
        assert process.poll() is None
        started = time.monotonic()
        process.kill()
        process.communicate(timeout=5)
        _assert_expired_claim(scenario, device, session, command, held, batch, started)


def _create_sibling(scenario, device):
    before = {row["sessionId"] for row in scenario.native_sessions()}
    receipt = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    native, = {row["sessionId"] for row in scenario.native_sessions()} - before
    return receipt["session_id"], native


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_killed_claim_release_keeps_sibling_watch_and_command(rust_scenario, rust_paired_device, rust_session_id):
    """A killed answer expires only its lease while a sibling wait and Watch keep working."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "sibling-killed-claim"
    with held_native_answer(scenario, device, session, command) as (claim, held, hold, args, batch, native):
        command_session, command_native = _create_sibling(scenario, device)
        watch_session, watch_native = _create_sibling(scenario, device)
        scenario.model.plan(hold=True)
        device.send_confirmed(command_session, "synthetic sibling wait", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        sender = subprocess.Popen(
            device.args("session", "wait", command_session, "--host", scenario.host, "--timeout", "30", "--fail-on-timeout"),
            cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        watcher = device.start_watch("session", "watch", watch_session, "--host", scenario.host, "--once", "--timeout", "35")
        try:
            wait(lambda: len(scenario.owner("active_waits")) == 1, timeout=8, process=scenario.plugin)
            watcher.wait_for_baseline(watch_session, host=scenario.host)
            assert held.is_file() and sender.poll() is None

            started = time.monotonic()
            claim.kill()
            output, _ = claim.communicate(timeout=5)
            assert claim.returncode == -signal.SIGKILL and "QUESTION_SETTLED" not in output
            assert held.is_file() and _lease(scenario, command)[0] == "live"
            assert sender.poll() is None and watcher.process.poll() is None

            scenario.model.release.set()
            observed, _ = sender.communicate(timeout=8)
            assert sender.returncode == 0
            waited = json.loads(observed)["data"]
            assert waited["reason"] == "idle" and not waited["state"]["running"]
            assert len(scenario.wait_for_assistant(command_native)) == 1
            assert held.is_file()

            code, envelopes = device.invoke(*args, "--command-id", "sibling-steal-attempt", success=False)
            assert code != 0 and envelopes[-1]["error"]["code"] == "conflict"
            assert held.is_file() and watcher.process.poll() is None
            _assert_expired_claim(scenario, device, session, command, held, batch, started)
            assert 7 <= time.monotonic() - started < 20
            assert watcher.process.poll() is None
            hold.unlink()

            # Hold the model so --once can prove the user commit arrived
            # before a reply preview has a chance to close the watch.
            scenario.model.plan(hold=True)
            prompt = "unrelated sibling watch fixture"
            delivery = device.send_confirmed(watch_session, prompt, delivery="start-if-idle")
            watch_event = watcher.wait(lambda envelope: envelope.get("data", {}).get("event", {}).get("role") == "USER")
            event = watch_event["data"]["event"]
            assert event["session"] == {"host_id": scenario.host, "session_id": watch_session}
            assert event["message_id"] == delivery["delivery_id"]
            assert [block["text"] for block in event["blocks"] if block["type"] == "text"] == [prompt]
            assert watcher.wait_exit(timeout=5) == 0
            scenario.model.release.set()
            assert len(scenario.wait_for_assistant(watch_native)) == 1
            scenario.wait_for_idle(watch_native)

            receipt = device.call(*args, "--command-id", "sibling-after-release")["question_receipt"]
            assert receipt["phase"] == "QUESTION_SETTLED"
            assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
            assert device.call("session", "question", "list", session)["batches"] == []
            code, envelopes = device.invoke(*args, "--command-id", "sibling-after-release-again", success=False)
            assert code != 0 and envelopes[-1]["error"]["code"] == "conflict"
        finally:
            scenario.model.release.set()
            watcher.close()
            if sender.poll() is None:
                sender.kill()
                sender.communicate(timeout=5)
