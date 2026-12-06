"""Transient stale-notice publication and bounded native answer recovery."""

import time
import urllib.request

import pytest

from environment import wait
from native_question_helpers import held_native_answer, native_answer_count, question_tool_result
from presence_faults import PresencePublishFault

pytestmark = pytest.mark.chain

# HostRequest deadline is 30 seconds. Allow time for the Linux runner to
# reschedule the source and for Access to reconnect through the fault proxy.
DEADLINE_MARGIN = 15
METRICS_ADDRESS = "127.0.0.1:18089"


def _counter(name):
    """Read one counter from Access' existing Prometheus endpoint."""
    with urllib.request.urlopen(f"http://{METRICS_ADDRESS}/metrics", timeout=5) as response:
        text = response.read().decode()
    for line in text.splitlines():
        if line.startswith((name + " ", name + "{")):
            return float(line.rsplit(" ", 1)[1])
    return 0.0


@pytest.mark.capture_delivery_replay
@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.description(
    "A failed request_stale publication releases the real native claim by its deadline and a later answer settles exactly once."
)
def test_failed_stale_presence_publish_releases_by_deadline_and_recovers(
    rust_scenario, rust_paired_device, rust_session_id, monkeypatch,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    scenario.access.close()
    proxy = PresencePublishFault(scenario.host)
    original = scenario.config.read_text()
    updated = original.replace('  url: "mqtt://127.0.0.1:1883"', f'  url: "{proxy.url}"', 1)
    assert updated != original
    scenario.config.write_text(updated)
    try:
        with monkeypatch.context() as env:
            env.setitem(scenario.env, "WHALEREIN_INTERNAL_ADDR", METRICS_ADDRESS)
            scenario.start_access()
        wait(lambda: proxy.connections >= 1, timeout=20)
        before_claims = native_answer_count(scenario, "open")
        with held_native_answer(scenario, device, session, "stale-fault-answer") as (process, held, hold, args, batch, native):
            assert native_answer_count(scenario, "open") == before_claims + 1
            before_stale = _counter("request_client_stale_total")
            connections = proxy.connections
            proxy.arm()
            started = time.monotonic()
            process.kill()
            process.communicate(timeout=10)

            wait(lambda: proxy.faults == 1, timeout=30, process=scenario.access)
            wait(lambda: not held.exists(), timeout=30 + DEADLINE_MARGIN, process=scenario.source_process)
            assert time.monotonic() - started < 30 + DEADLINE_MARGIN
            assert _counter("request_client_stale_total") > before_stale
            wait(lambda: proxy.connections > connections, timeout=20, process=scenario.access)
            assert device.call("session", "question", "list", session)["batches"] == [batch]
            assert native_answer_count(scenario, "open") == before_claims + 1

            hold.unlink()
            receipt = device.call(*args, "--command-id", "stale-recovered-answer")
            assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
            assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
            assert device.call("session", "question", "list", session)["batches"] == []
            assert native_answer_count(scenario, "open") == before_claims + 2
            status, replay = scenario.replay_command(device)
            assert status in (200, 202) and replay["commandId"] == receipt["command_id"]
            assert native_answer_count(scenario, "open") == before_claims + 2
    finally:
        scenario.access.close()
        scenario.config.write_text(original)
        scenario.start_access()
        proxy.close()
