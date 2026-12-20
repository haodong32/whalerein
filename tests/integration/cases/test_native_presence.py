"""Lease expiry stops Access forwarding without cancelling the Host claim."""

import signal
import sqlite3
import time
from contextlib import closing

import pytest

from environment import wait
from native_question_helpers import held_native_answer, question_tool_result


pytestmark = pytest.mark.__getattr__("native-dsh")


def _lease(scenario, command):
    """Read exact lease metadata without fetching the command or answer payload."""
    with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as access:
        return access.execute(
            "SELECT client_lease_state, client_lease_until, status "
            "FROM requests WHERE command_id = ?",
            (command,),
        ).fetchone()


def _assert_lease_expired(scenario, command, started):
    deadline = started + 15

    def expired():
        state, _, status = _lease(scenario, command)
        if state == "expired":
            return True
        assert status in {"received", "host_accepted"}, f"Access ended an owned request before lease expiry ({status})"
        return False

    wait(expired, timeout=max(0.1, deadline - time.monotonic()), process=scenario.access)
    state, _, status = _lease(scenario, command)
    assert state == "expired" and status in {"received", "host_accepted"}


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_question_abrupt_kill_lease_expiry_keeps_host_claim(
    rust_scenario, rust_paired_device, rust_session_id
):
    """Lease expiry stops Access forwarding but does not cancel the Host's in-flight claim."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command = "presence-abrupt-kill"
    with held_native_answer(scenario, device, session, command) as (process, held, hold, args, batch, native):
        assert _lease(scenario, command)[0] == "live"
        started = time.monotonic()
        process.kill()
        process.communicate(timeout=5)
        assert process.returncode == -signal.SIGKILL
        _assert_lease_expired(scenario, command, started)
        # Access neither retries nor sends a cancel notice after lease expiry;
        # the Host's request deadline/claim is the only cancel path.
        assert held.exists()
        assert device.call("session", "question", "list", session)["batches"] == [batch]
        hold.unlink()
        wait(lambda: not held.exists(), timeout=35, process=scenario.source_process)
        claims = scenario.directory / "source" / "question-probe.claim-events"
        assert claims.read_text().splitlines() == ["acquired", "released"]
        receipt = device.call(*args, "--command-id", "lease-after-kill")["question_receipt"]
        assert receipt["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]

