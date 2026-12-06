"""Native DSH integration scenarios for fork."""

from contextlib import ExitStack, closing
from hashlib import sha256
from pathlib import Path
import json
import sqlite3
from urllib.request import urlopen
from subprocess import CalledProcessError, run

import pytest

from environment import ROOT, http, wait

from _native_dsh_support import events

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


def test_native_fork_empty_parent_rejected(rust_scenario, rust_paired_device, rust_session_id):
    """A native source without a completed turn fails before child creation."""
    scenario, device = rust_scenario, rust_paired_device
    native_parent = scenario.only_native_session()
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before == {rust_session_id}
    with pytest.raises(CalledProcessError) as failure:
        scenario.request("session.fork", session_id=native_parent)
    # DSH maps an unavailable fork boundary to the App Server guard conflict.
    assert "DSH App Server probe failed: -32005 " in failure.value.stderr
    assert scenario.only_native_session() == native_parent
    assert scenario.owner("refresh_inventory")["complete"]
    assert {row["session_id"] for row in device.sessions(scenario.host)} == before


def test_native_fork_cold_parent(rust_scenario, rust_paired_device, rust_session_id):
    """A cold source can be forked without restoring or changing its parent."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)

    scenario.restart_source()
    assert not scenario.request("session.state", session_id=native_parent)["state"]["active"]
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    receipt = scenario.request("session.fork", session_id=native_parent)
    native_child = receipt["session_id"]
    assert native_child and native_child != native_parent
    assert receipt["parent_session_id"] == native_parent
    assert not scenario.request("session.state", session_id=native_parent)["state"]["active"]
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]
    sessions = {row["sessionId"]: row for row in scenario.native_sessions()}
    assert sessions[native_parent]["cwd"]
    assert sessions[native_child]["cwd"] == sessions[native_parent]["cwd"]

    def history_types(session):
        history = scenario.request("session.history", session_id=session)["events"]
        return [event["type"] for event in history]

    parent_types = history_types(native_parent)
    child_types = history_types(native_child)
    assert parent_types.count("assistant/message") == child_types.count("assistant/message") == 1
    assert scenario.owner("refresh_inventory")["complete"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before == {parent}
    assert after > before and len(after - before) == 1

    scenario.restart_source()
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert history_types(native_parent) == parent_types
    assert history_types(native_child) == child_types


def _arm_fork_probe(scenario, mode, **fields):
    control = scenario.directory / "source" / "fork-probe"
    control.with_suffix(".facts").unlink(missing_ok=True)
    control.write_text(json.dumps({"mode": mode, **fields}), encoding="utf-8")
    return control.with_suffix(".facts")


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


@pytest.mark.source_fork_probe
def test_native_fork_workspace_attach_fault(completed_fork_parent):
    """An unproven native workspace fault remains unknown even when a child was created."""
    scenario, device, parent, native_parent = completed_fork_parent
    facts = _arm_fork_probe(scenario, "workspace")
    with pytest.raises(CalledProcessError) as failure:
        scenario.request("session.fork", session_id=native_parent)
    assert "DSH App Server probe failed: -32012 " in failure.value.stderr
    assert json.loads(facts.read_text()) == {"entered": True, "attachFailed": True}
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    assert scenario.owner("refresh_inventory")["complete"]
    rows = {row["session_id"] for row in device.sessions(scenario.host)}
    assert parent in rows and len(rows) == 2


def test_native_remote_fork_running_queue_replay_and_recovery(
    running_fork_source, rust_paired_device, rust_session_id
):
    """An encrypted fork preserves a running source and recovers its original identity after restart."""
    scenario, native_parent, _ = running_fork_source
    device, parent = rust_paired_device, rust_session_id
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    result = device.call("session", "fork", parent)
    receipt = result["lifecycle_receipt"]
    child = receipt["session_id"]
    assert child and child not in before and receipt["parent_session_id"] == parent
    state = scenario.request("session.state", session_id=native_parent)["state"]
    assert state["running"] and len(state["queue"]) == 1
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    native_child, = native_ids - {native_parent}
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]
    child_events = scenario.request("session.history", session_id=native_child)["events"]
    assert sum(event["type"] == "assistant/message" for event in child_events) == 1

    identities = {row["session_id"] for row in device.sessions(scenario.host)}
    assert identities == before | {child}
    request_id = result["request_id"]
    status, replay = scenario.replay_command(device)
    assert status in (200, 202) and replay["requestId"] == request_id
    assert {row["session_id"] for row in device.sessions(scenario.host)} == identities
    scenario.model.release.set()
    assert len(scenario.wait_for_assistant(native_parent, count=3)) == 3
    scenario.wait_for_idle(native_parent)

    # Simulate a client that recorded the intent and lost its terminal result.
    with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
        updated = db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request_id,))
        assert updated.rowcount == 1
    scenario.restart_source()
    recovered = device.call("operation", "recover", request_id)["lifecycle_receipt"]
    assert recovered["session_id"] == child and recovered["parent_session_id"] == parent
    assert {row["session_id"] for row in device.sessions(scenario.host)} == identities
    assert {row["sessionId"] for row in scenario.native_sessions()} == native_ids


@pytest.mark.source_fork_probe
def test_native_remote_fork_safety_workspace_unknown(completed_fork_parent):
    """An unproven native workspace fault stays unknown through encrypted transport."""
    scenario, device, parent, native_parent = completed_fork_parent
    facts = _arm_fork_probe(scenario, "workspace")
    _expect_fork_unknown(device, parent)
    assert json.loads(facts.read_text()) == {"entered": True, "attachFailed": True}
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    assert scenario.owner("refresh_inventory")["complete"]
    rows = {row["session_id"] for row in device.sessions(scenario.host)}
    assert parent in rows and len(rows) == 2


def test_native_remote_fork_journal_fault_stays_unknown(
    rust_scenario, rust_paired_device, rust_session_id
):
    """An uncommitted Host result stays unknown after restart and does not re-execute."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    # Fail just the terminal transaction. SQLite still records the admitted
    # intent and the native child persists independently of the Hub journal.
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("""
            CREATE TRIGGER fixture_fork_commit_fault BEFORE UPDATE OF state ON journal
            WHEN NEW.kind = 'fork' AND NEW.state = 'confirmed'
            BEGIN SELECT RAISE(ABORT, 'fixture fork journal failure'); END
        """)
        try:
            code, envelopes = device.invoke("session", "fork", parent, success=False)
        finally:
            db.execute("DROP TRIGGER fixture_fork_commit_fault")
        assert db.execute("SELECT state FROM journal WHERE kind = 'fork'").fetchall() == [
            ("admitted",),
        ]
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert not envelopes[-1].get("data", {}).get("lifecycle_receipt")
    pending = device.call("operation", "list")["pending_commands"]
    assert len(pending) == 1
    request_id = pending[0]["request_id"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert before < after and len(after - before) == 1
    assert native_parent in native_ids and len(native_ids) == 2

    scenario.restart_source()
    code, envelopes = device.invoke("operation", "recover", request_id, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert {row["sessionId"] for row in scenario.native_sessions()} == native_ids


def _recent_cache_digest(device, host, session):
    """Compare recent-window writes without reading any cached message bodies."""
    path = device.data_dir / "cache.sqlite3"
    if not path.is_file():
        return None
    with closing(sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True)) as cache:
        row = cache.execute(
            "SELECT payload FROM conversation_recent WHERE host_id=? AND session_id=?",
            (host, session),
        ).fetchone()
    return sha256(row[0]).hexdigest() if row is not None else None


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


def test_native_remote_fork_open_empty_source_unknown(
    rust_scenario, rust_paired_device, rust_session_id
):
    """An open fork entry rejects an empty source conservatively without adding sessions."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    code, envelopes = device.invoke("session", "fork", parent, success=False)
    assert code != 0
    receipt = envelopes[-1]["data"]["lifecycle_receipt"]
    assert receipt["disposition"] == "FAILED" and not receipt["session_id"]
    assert receipt["reason_code"] == "SOURCE_NO_COMPLETE_TURN"
    assert receipt["reconcile_key"] == parent
    assert device.call("operation", "list")["pending_commands"] == []
    assert {row["session_id"] for row in device.sessions(scenario.host)} == {parent}
    assert scenario.only_native_session() == native_parent


def test_native_remote_fork_new_distinct_commands(rust_scenario, rust_paired_device):
    """Two explicit remote fork commands create distinct children with the source directory."""
    scenario, device = rust_scenario, rust_paired_device
    cwd = scenario.directory / "fork-workspace"
    cwd.mkdir()
    parent = device.call("session", "create", "--host", scenario.host, "--cwd", str(cwd))[
        "lifecycle_receipt"
    ]["session_id"]
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)

    calls = scenario.model.calls
    entries = {entry.name for entry in cwd.iterdir()}
    first = device.call("session", "fork", parent)["lifecycle_receipt"]
    second = device.call("session", "fork", parent)["lifecycle_receipt"]
    first_id, second_id = first["session_id"], second["session_id"]
    assert len({parent, first_id, second_id}) == 3
    assert first["parent_session_id"] == second["parent_session_id"] == parent
    assert {row["session_id"] for row in device.sessions(scenario.host)} == {
        parent, first_id, second_id,
    }
    sessions = {row["sessionId"]: row for row in scenario.native_sessions()}
    assert native_parent in sessions and len(sessions) == 3
    for native_child in sessions.keys() - {native_parent}:
        assert sessions[native_child]["cwd"] == str(cwd)
        assert not scenario.request("session.state", session_id=native_child)["state"]["running"]
    assert scenario.model.calls == calls
    assert {entry.name for entry in cwd.iterdir()} == entries


def test_native_remote_fork_new_missing_source(rust_scenario, rust_paired_device, rust_session_id):
    """A missing source returns not found without creating a new native session."""
    scenario, device = rust_scenario, rust_paired_device
    native_parent = scenario.only_native_session()
    missing = "f" * 32
    assert missing != rust_session_id
    code, envelopes = device.invoke("session", "fork", missing, "--host", scenario.host, success=False)
    assert code == 3 and envelopes[-1]["error"]["code"] == "not_found"
    receipt = envelopes[-1]["data"]["lifecycle_receipt"]
    assert receipt["disposition"] == "FAILED" and not receipt["session_id"]
    assert receipt["reason_code"] == "SOURCE_NOT_FOUND"
    assert receipt["phase"] == "PREFLIGHT"
    assert device.call("operation", "list")["pending_commands"] == []
    assert {row["session_id"] for row in device.sessions(scenario.host)} == {rust_session_id}
    assert scenario.only_native_session() == native_parent


@pytest.mark.source_fork_probe
def test_native_remote_fork_new_postchange_fault(completed_fork_parent):
    """A fault after native child creation is reported as unknown and never replayed."""
    scenario, device, parent, native_parent = completed_fork_parent
    facts = _arm_fork_probe(scenario, "postchange")
    _expect_fork_unknown(device, parent)
    assert json.loads(facts.read_text()) == {"entered": True, "created": True}
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    assert scenario.owner("refresh_inventory")["complete"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert parent in after and len(after) == 2
    assert device.call("operation", "list")["pending_commands"] == []

    scenario.restart_source()
    assert device.call("operation", "list")["pending_commands"] == []
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert {row["sessionId"] for row in scenario.native_sessions()} == native_ids


@pytest.mark.source_fork_probe
def test_native_remote_fork_safety_nested_warning_spoof(completed_fork_parent):
    """A nested preset error cannot confirm an unrelated session as the fork child."""
    scenario, device, parent, native_parent = completed_fork_parent
    victim = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    before = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in before and len(before) == 2 and victim != parent
    native_victim, = before - {native_parent}
    facts = _arm_fork_probe(scenario, "preset-spoof", victim=native_victim)
    receipt = _expect_fork_unknown(device, parent)
    assert receipt.get("parent_session_id") != victim
    assert json.loads(facts.read_text()) == {"entered": True, "presetFailed": True}
    assert {row["sessionId"] for row in scenario.native_sessions()} == before
    assert scenario.owner("refresh_inventory")["complete"]
    assert {row["session_id"] for row in device.sessions(scenario.host)} == {parent, victim}


def test_native_remote_fork_boundaries_authorization_revoked(
    rust_scenario, rust_paired_device, rust_session_id
):
    """After device revocation a replay of the original encrypted fork is denied without another child."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent turn", delivery="start-if-idle")
    native_parent = scenario.only_native_session()
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    before = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in before and len(before) == 2
    with scenario.fixture_bearer(device) as bearer:
        device.revoke()
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            scenario.replay_command(device, token_override=bearer)
    assert {row["sessionId"] for row in scenario.native_sessions()} == before
    assert receipt["parent_session_id"] == parent


def test_native_remote_fork_boundaries_offline_no_deferred_action(
    rust_scenario, rust_paired_device, rust_session_id
):
    """An offline fork is rejected and is not queued for later host restart."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before == {parent}
    scenario.plugin.close()
    wait(
        lambda: any(row["host_id"] == scenario.host and not row["online"] for row in device.hosts()),
        timeout=30,
    )
    code, _ = device.invoke("session", "fork", parent, success=False)
    assert code != 0
    scenario.start_plugin()
    assert {row["session_id"] for row in device.sessions(scenario.host)} == before
    assert scenario.only_native_session() == native_parent


def test_native_fork_proven_context_prefix(running_fork_source):
    """A fork of a running parent copies exactly the prior committed message content."""
    scenario, parent, completed = running_fork_source
    child = scenario.request("session.fork", session_id=parent)["session_id"]
    assert child and child != parent
    inherited = scenario.request("session.history", session_id=child)["events"]

    # Compare the payloads without including source message or context data in
    # assertion output. The fork can assign new sequence positions.
    def digest(events):
        payloads = [(event["type"], event.get("data")) for event in events]
        return sha256(json.dumps(payloads, sort_keys=True).encode()).hexdigest()

    message_types = {"user/message", "assistant/message", "tool/result"}
    messages = [event for event in completed if event["type"] in message_types]
    inherited_messages = [event for event in inherited if event["type"] in message_types]
    assert len(messages) >= 2 and len(inherited_messages) == len(messages)
    assert any(event["type"] in {"system/message", "developer/message"} for event in completed)
    assert digest(inherited_messages) == digest(messages)
    assert digest(inherited[:len(completed)]) == digest(completed)
    assert scenario.request("session.state", session_id=parent)["state"]["running"]
    assert not scenario.request("session.state", session_id=child)["state"]["running"]
    scenario.model.release.set()
    assert len(scenario.wait_for_assistant(parent, count=3)) == 3
    scenario.wait_for_idle(parent)


@pytest.mark.source_fork_probe
def test_native_fork_proven_default_model_and_preset(completed_fork_parent):
    """Native fork inherits recorded selection and preset while using current defaults as fallback."""
    scenario, device, parent, native_parent = completed_fork_parent
    facts = _arm_fork_probe(scenario, "inheritance")
    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    assert receipt["session_id"] != parent and receipt["parent_session_id"] == parent
    assert json.loads(facts.read_text()) == {
        "defaultFallback": True,
        "currentInherited": True,
        "parentUnchanged": True,
        "inheritedPreset": True,
    }
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    native_child, = native_ids - {native_parent}
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]


def test_native_fork_proven_wrong_host_route(rust_scenario, rust_paired_device, rust_session_id):
    """A fork request routed to the wrong Host cannot create another child."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic complete turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    assert receipt["parent_session_id"] == parent
    before = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in before and len(before) == 2
    with pytest.raises(RuntimeError, match=r"HTTP (400|401|403|404)"):
        scenario.replay_command(device, route_host_override="fixture-wrong-host")
    assert {row["sessionId"] for row in scenario.native_sessions()} == before


def test_native_fork_proven_concurrent_watches(
    rust_scenario, rust_paired_device, rust_session_id
):
    """Two devices watch parent and child concurrently without crossing native live events."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic complete turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    child = device.call("session", "fork", parent)["lifecycle_receipt"]["session_id"]
    assert child and child != parent
    second = scenario.pair("second-device")

    with ExitStack() as cleanup:
        streams = []
        for client, session in [(device, parent), (second, child)]:
            watcher = client.start_watch(
                "session", "watch", session, "--host", scenario.host, "--timeout", "60"
            )
            cleanup.callback(watcher.close)
            watcher.wait_for_baseline(session, host=scenario.host)
            streams.append((watcher, session))
        assert sum(client["watches"] for client in scenario.owner("snapshot")["clients"]) == 2

        scenario.model.plan(hold=True)
        try:
            device.send_confirmed(parent, "synthetic parent turn", delivery="start-if-idle")
            second.send_confirmed(child, "synthetic child turn", delivery="start-if-idle")
            wait(lambda: scenario.model.calls == 2, timeout=12)
            for watcher, _ in streams:
                watcher.wait(lambda value: events([value])[0].get("type") == "preview", timeout=12)
        finally:
            scenario.model.release.set()

        for watcher, session in streams:
            watcher.wait(
                lambda value: (event := events([value])[0]).get("type") == "message"
                and event.get("role") == "ASSISTANT",
                timeout=20,
            )
            visible = [event for event in events(watcher.values) if event.get("type") in ("preview", "message")]
            assert all(event.get("session") == {"host_id": scenario.host, "session_id": session} for event in visible)


@pytest.mark.source_history_gate
def test_native_fork_start_while_watch_baselines_inflight(
    rust_scenario, rust_paired_device, rust_session_id
):
    """Parent and child live events remain isolated when execution starts before their watch baselines complete."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic complete turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    child = device.call("session", "fork", parent)["lifecycle_receipt"]["session_id"]
    assert child and child != parent
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_ids and len(native_ids) == 2
    native_child, = native_ids - {native_parent}
    second = scenario.pair("second-device")

    with ExitStack() as cleanup:
        gate = scenario.hold_history_reads()
        cleanup.callback(gate.unlink, missing_ok=True)
        streams = []
        for client, session in [(device, parent), (second, child)]:
            watcher = client.start_watch(
                "session", "watch", session, "--host", scenario.host, "--timeout", "60"
            )
            cleanup.callback(watcher.close)
            streams.append((watcher, session))
        wait(lambda: scenario.held_history_reads() == 2, timeout=10)
        assert sum(client["watches"] for client in scenario.owner("snapshot")["clients"]) == 2

        scenario.model.plan(hold=True)
        try:
            for native_id in (native_parent, native_child):
                assert scenario.request(
                    "session.send", session_id=native_id, mode="queue", content="synthetic concurrent turn"
                )["outcome"] == "accepted"
            wait(lambda: scenario.model.calls == 2, timeout=8)
            assert _recent_cache_digest(device, scenario.host, parent) is None
            assert _recent_cache_digest(second, scenario.host, child) is None
            gate.unlink()
            for watcher, session in streams:
                watcher.wait_for_baseline(session, host=scenario.host)
                watcher.wait(lambda value: events([value])[0].get("type") == "preview", timeout=12)
        finally:
            scenario.model.release.set()

        for watcher, session in streams:
            watcher.wait(
                lambda value: (event := events([value])[0]).get("type") == "message"
                and event.get("role") == "ASSISTANT",
                timeout=20,
            )
            visible = [
                event for event in events(watcher.values)
                if event.get("type") in ("preview", "message")
            ]
            assert all(
                event.get("session") == {"host_id": scenario.host, "session_id": session}
                for event in visible
            )
        assert _recent_cache_digest(device, scenario.host, parent)
        assert _recent_cache_digest(second, scenario.host, child)


@pytest.mark.privacy_debug_logging
@pytest.mark.source_fork_probe
def test_native_remote_fork_privacy_in_cli_access_dsh_logs(
    rust_scenario, rust_paired_device, rust_session_id
):
    """Encrypted fork diagnostics and its receipt do not expose a synthetic prior message."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    markers = ("fork-synthetic-private-content-91e9d7", "fork-synthetic-tool-parameter-b4821")
    scenario.model.plan("tool-sensitive")
    device.send_confirmed(parent, markers[0], delivery="start-if-idle")
    def pending_approvals():
        return scenario.request("approval.list", session_id=native_parent)["items"]

    # Approval is setup for the privacy check. Use the source-owned arbiter
    # so this case reaches fork independently of CLI approval-list behavior.
    wait(pending_approvals, timeout=15, process=scenario.source_process)
    approval, = pending_approvals()
    decision = scenario.request(
        "approval.decide", approval_id=approval["approval_id"],
        guard=approval["guard"], version=approval["version"], decision="approve",
    )
    assert decision["outcome"] == "confirmed"
    scenario.wait_for_idle(native_parent)
    history = scenario.request("session.history", session_id=native_parent)["events"]
    assert all(marker in json.dumps(history) for marker in markers)

    _arm_fork_probe(scenario, "privacy-observe")
    access_log = Path(scenario.access.output.name)
    host_log = Path(scenario.plugin.output.name)
    source_log = Path(scenario.source_process.output.name)
    logs = (access_log, host_log, source_log)
    offsets = {path: path.stat().st_size for path in logs}
    result = run(
        device.args("session", "fork", parent),
        cwd=ROOT, env=device.env(), capture_output=True, text=True, timeout=90, check=False,
    )
    assert result.returncode == 0
    command = json.loads(result.stdout)["data"]
    assert command["lifecycle_receipt"]["disposition"] == "READY"
    assert command["lifecycle_receipt"]["parent_session_id"] == parent
    assert all(marker not in result.stdout and marker not in result.stderr for marker in markers)

    def log_since_fork(path):
        with path.open("rb") as log:
            log.seek(offsets[path])
            return log.read()

    wait(lambda: b"host result stored" in log_since_fork(access_log), timeout=10)
    assert b"host request accepted" in log_since_fork(access_log)
    assert b"Fixture native fork completed" in log_since_fork(source_log)
    with urlopen(f"http://{scenario.metrics_address}/metrics", timeout=5) as response:
        metrics = response.read()
    assert b'whalerein_hub_operations_total{kind="fork",outcome="confirmed"} 1' in metrics
    assert all(marker.encode() not in metrics for marker in markers)
    assert all(marker.encode() not in log_since_fork(path) for path in logs for marker in markers)

    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        state, durable_receipt = db.execute(
            "SELECT state, result FROM journal WHERE kind = 'fork' AND operation_id = ?",
            (command["command_id"],),
        ).fetchone()
    assert state == "confirmed"
    assert all(marker not in durable_receipt for marker in markers)
