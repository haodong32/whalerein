"""Host presence-driven release of an abruptly disconnected question claimant."""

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



