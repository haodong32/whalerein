"""Native DSH integration scenarios for fork."""


import pytest

from environment import wait


pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_adapter_fork_completed_turn(rust_scenario, rust_paired_device, rust_session_id):
    """A native fork delegates boundary selection and creates no automatic child run."""
    scenario, device = rust_scenario, rust_paired_device
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(
        rust_session_id, "native integration fixture", delivery="start-if-idle"
    )
    scenario.wait_for_assistant(native_parent)
    calls = scenario.model.calls

    before = {row["session_id"] for row in device.sessions(scenario.host)}
    child = scenario.request("session.fork", session_id=native_parent)
    native_child = child["session_id"]
    assert native_child and native_child != native_parent
    assert child["parent_session_id"] == native_parent
    assert scenario.owner("refresh_inventory")["complete"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert rust_session_id in before and before < after and len(after - before) == 1
    assert scenario.model.calls == calls
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]


@pytest.fixture
def running_fork_source(rust_scenario, rust_paired_device, rust_session_id):
    """Keep the next turn open while native DSH holds exactly one queued item."""
    scenario = rust_scenario
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    rust_paired_device.send_confirmed(
        rust_session_id, "synthetic completed turn", delivery="start-if-idle"
    )
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    completed = scenario.request("session.history", session_id=native_parent)["events"]
    scenario.model.plan(hold=True)
    try:
        assert scenario.request(
            "session.send", session_id=native_parent, mode="queue", content="synthetic running turn"
        )["outcome"] == "accepted"
        assert scenario.model.started.wait(timeout=15)
        assert scenario.request(
            "session.send", session_id=native_parent, mode="queue", content="synthetic queued turn"
        )["outcome"] == "accepted"
        wait(
            lambda: len(scenario.request("queue.read", session_id=native_parent)["items"]) == 1,
            timeout=10,
        )
        yield scenario, native_parent, completed
    finally:
        scenario.model.release.set()


def test_native_fork_running_source_with_queued_followup(running_fork_source):
    """A running source with queued work forks only its latest completed prefix."""
    scenario, parent, _ = running_fork_source
    child = scenario.request("session.fork", session_id=parent)["session_id"]
    assert child and child != parent
    parent_state = scenario.request("session.state", session_id=parent)["state"]
    child_state = scenario.request("session.state", session_id=child)["state"]
    assert parent_state["running"] and len(parent_state["queue"]) == 1
    assert not child_state["running"] and child_state.get("queue") in (None, [])
    child_messages = scenario.request("session.history", session_id=child)["events"]
    assert sum(event["type"] == "assistant/message" for event in child_messages) == 1
    assert scenario.model.calls == 1
    scenario.model.release.set()
    assert len(scenario.wait_for_assistant(parent, count=3)) == 3
    scenario.wait_for_idle(parent)


def _expect_fork_unknown(device, parent):
    code, envelopes = device.invoke("session", "fork", parent, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    receipt = envelopes[-1]["data"]["lifecycle_receipt"]
    assert receipt["disposition"] == "UNKNOWN" and not receipt["session_id"]
    assert receipt["reconcile_mode"] == "PARENT_SESSION_ID"
    assert receipt["reconcile_key"] == parent
    return receipt


@pytest.fixture
def completed_fork_parent(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    return scenario, device, parent, native_parent


def _recent_cache_digest(device, host, session):
    return device.cached_recent_history_digest(host, session)


def _seed_recent_history(device, host, session):
    assert _recent_cache_digest(device, host, session) is None
    watcher = device.start_watch("session", "watch", session, "--host", host, "--timeout", "40")
    try:
        watcher.wait_for_baseline(session, host=host)
        wait(lambda: _recent_cache_digest(device, host, session) is not None, timeout=20)
    finally:
        watcher.close()
    return _recent_cache_digest(device, host, session)


def test_native_remote_fork_parent_child_histories_independent(
    rust_scenario, rust_paired_device, rust_session_id
):
    """A forked child gets an independent cache and subsequent child work leaves its parent intact."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent turn", delivery="start-if-idle")
    parent_replies = scenario.wait_for_assistant(native_parent)
    assert len(parent_replies) == 1
    parent_before = _seed_recent_history(device, scenario.host, parent)
    assert parent_before

    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    child = receipt["session_id"]
    assert child != parent and receipt["parent_session_id"] == parent
    child_before = _seed_recent_history(device, scenario.host, child)
    assert child_before
    assert _recent_cache_digest(device, scenario.host, parent) == parent_before

    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    native_child, = native_ids - {native_parent}
    watcher = device.start_watch("session", "watch", child, "--host", scenario.host, "--timeout", "40")
    try:
        watcher.wait_for_baseline(child, host=scenario.host)
        scenario.model.plan()
        device.send_confirmed(child, "synthetic child turn", delivery="start-if-idle")
        assert len(scenario.wait_for_assistant(native_child, count=2)) == 2
        watcher.wait(
            lambda value: (event := value.get("data", {}).get("event", {})).get("type") == "message"
            and event.get("role") == "ASSISTANT",
            timeout=20,
        )
    finally:
        watcher.close()
    child_after = _recent_cache_digest(device, scenario.host, child)
    assert child_after and child_after != child_before
    assert _recent_cache_digest(device, scenario.host, parent) == parent_before
    assert scenario.wait_for_assistant(native_parent) == parent_replies

