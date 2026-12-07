"""Real-time output semantics for `watch --once` and `interrupt` termination."""

import pytest


pytestmark = pytest.mark.chain


@pytest.mark.description(
    "When watch --once runs with a cold cache, replayed snapshot history is not visible output and the command times out exit 7."
)
def test_watch_once_cold_cache_does_not_replay_history(rust_scenario, rust_paired_device, rust_session_id):
    """A native history snapshot does not count as new output for --once."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    result = scenario.request("session.send", session_id=native, content="synthetic cold watch history")
    assert result["outcome"] == "accepted"
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    watch = device.start_watch("session", "watch", session, "--once", "--timeout", "3")
    try:
        code = watch.wait_exit()
        values = watch.values
    finally:
        watch.close()
    assert code == 7 and values[-1]["error"]["code"] == "timeout"
    assert not any(value.get("data", {}).get("event", {}).get("type") == "message" for value in values)


@pytest.mark.description(
    "When the cache is synchronized first, watch --once exits with only the newly committed turn and never replays older history."
)
def test_watch_once_after_sync_reports_only_new_output(rust_scenario, rust_paired_device, rust_session_id):
    """A synchronized CLI observes only the newly committed native turn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "old history fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    device.call("session", "show", session)
    # Isolate the first committed input from the native assistant preview,
    # which is also allowed to finish --once.
    scenario.model.plan(hold=True, hold_before_output=True)
    watch = device.start_watch("session", "watch", session, "--once", "--timeout", "15")
    try:
        watch.wait_for_baseline(session, host=scenario.host)
        device.send_confirmed(session, "new turn fixture", delivery="start-if-idle")
        watch.wait(lambda value: value.get("data", {}).get("event", {}).get("type") == "message", timeout=20)
        assert watch.wait_exit(timeout=10) == 0
    finally:
        scenario.model.release.set()
        watch.close()
    messages = [
        event for value in watch.values
        if (event := value.get("data", {}).get("event", {})).get("type") == "message"
    ]
    texts = [block.get("text", "") for message in messages for block in message["blocks"]]
    assert any("new turn fixture" in text for text in texts)
    assert all("old history fixture" not in text for text in texts)


@pytest.mark.description(
    "When interrupt is acknowledged and settled by the Host, the CLI reports terminal status succeeded rather than host_accepted."
)
def test_interrupt_reports_a_terminal_status(rust_scenario, rust_paired_device, rust_session_id):
    """An accepted native interrupt is followed to its terminal receipt."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic interrupt turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        result = device.call("session", "interrupt", session)
        assert result["status"] == "succeeded"
        assert device.call("session", "wait", session, "--timeout", "10")["reason"] == "idle"
        assert not scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
