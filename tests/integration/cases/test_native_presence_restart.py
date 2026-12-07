"""Q03: a native question claim held across an Access restart still releases safely.

Access keeps HTTP-polling claims only in memory. After an Access restart the
original request deadline is the fallback release path. A later answer must
still settle the question exactly once.
"""

import signal
import time

import pytest

from environment import wait
from journey_helpers import restart_access
from native_question_helpers import held_native_answer, native_answer_count, question_tool_result

pytestmark = [
    pytest.mark.__getattr__("native-dsh"),
    pytest.mark.timed_questions,
    pytest.mark.source_question_probe,
]

# Allow runner scheduling overhead around the 30-second request deadline.
CLAIM_RELEASE_SECONDS = 45
QUESTION_WINDOW_SECONDS = 120


def _verify_release_and_retry(scenario, device, session, held, hold, args, batch, native, started):
    wait(lambda: not held.exists(), timeout=CLAIM_RELEASE_SECONDS)
    assert time.monotonic() - started < CLAIM_RELEASE_SECONDS
    pending, = scenario.request("question.list", session_id=native)["items"]
    assert pending["state"] == "open"
    current, = device.call("session", "question", "list", session)["batches"]
    assert current == batch and current["answerable"]
    assert native_answer_count(scenario, "open") == 1

    hold.unlink()
    reply = device.call(*args, "--command-id", "presence-restart-after")
    assert reply["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
    assert device.call("session", "question", "list", session)["batches"] == []
    assert native_answer_count(scenario, "open") == 2
    status, replay = scenario.replay_command(device)
    assert status in (200, 202) and replay["commandId"] == reply["command_id"]
    assert native_answer_count(scenario, "open") == 2


@pytest.mark.description(
    "A native claim held across an Access restart releases by the bounded request deadline when the client then exits, fabricates no answer, and a later answer settles once."
)
def test_question_claim_held_across_access_restart_releases_after_client_exit(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_answer(
        scenario, device, session, "presence-restart-held", question_timeout=QUESTION_WINDOW_SECONDS,
    ) as (process, held, hold, args, batch, native):
        # Freeze the client until Access has lost the in-memory claim.
        process.send_signal(signal.SIGSTOP)
        restart_access(scenario)
        assert held.is_file()
        started = time.monotonic()
        process.kill()
        process.communicate(timeout=15)
        _verify_release_and_retry(scenario, device, session, held, hold, args, batch, native, started)


@pytest.mark.description(
    "A native claim held while its client dies during an Access restart releases by the bounded request deadline, fabricates no answer, and a later answer settles once."
)
def test_question_claim_held_across_access_restart_releases_after_client_died_during_restart(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_answer(
        scenario, device, session, "presence-restart-died", question_timeout=QUESTION_WINDOW_SECONDS,
    ) as (process, held, hold, args, batch, native):
        started = time.monotonic()
        scenario.access.close()
        assert held.is_file()
        process.kill()
        process.communicate(timeout=15)
        scenario.start_access()
        _verify_release_and_retry(scenario, device, session, held, hold, args, batch, native, started)
