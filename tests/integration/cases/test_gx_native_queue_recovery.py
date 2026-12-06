"""GX-04 native queue control recovery across isolated result faults."""

import sqlite3
from contextlib import closing, contextmanager, nullcontext

import pytest
from environment import wait
from native_queue_helpers import held_native_queue, queue_journal_state, queue_update_count

pytestmark = pytest.mark.__getattr__("native-dsh")


@contextmanager
def fail_terminal_queue_commit(scenario):
    """Fail only the queue result write so the admitted command survives restart."""
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("""
            CREATE TRIGGER fixture_queue_commit_fault BEFORE UPDATE OF state ON journal
            WHEN NEW.kind IN ('queue_edit', 'queue_remove', 'queue_promote') AND NEW.state = 'confirmed'
            BEGIN SELECT RAISE(ABORT, 'fixture queue journal failure'); END
        """)
        try:
            yield
        finally:
            db.execute("DROP TRIGGER fixture_queue_commit_fault")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_queue_probe
@pytest.mark.parametrize("action,fault", [
    pytest.param(action, fault, marks=pytest.mark.description(
        f"Native queue {action} under {fault} recovers without a second source mutation."
    ))
    for action in ("edit", "remove", "steer") for fault in ("journal", "notification")
])
def test_gx04_native_queue_actions_recover_without_replay(
    action, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """An accepted native queue mutation is never reissued after Host result recovery."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued prompt") as (native, [queued]):
        item = queued["id"]
        count = queue_update_count(scenario)
        if fault == "notification":
            scenario.delivery_replay.before_next_command(
                lambda command: scenario.owner("drop_command_reply", command_id=command),
            )
        options = ("replacement fixture",) if action == "edit" else ()
        commit_fault = fail_terminal_queue_commit(scenario) if fault == "journal" else nullcontext()
        with commit_fault:
            code, envelopes = device.invoke("session", "queue", action, session, "--item", item, *options, success=False)
        assert queue_update_count(scenario) == count + 1
        items = scenario.request("queue.read", session_id=native)["items"]
        if action == "remove":
            assert items == []
        else:
            edited, = items
            assert edited["id"] == item and edited["rpcId"] == queued["rpcId"]
            if action == "edit":
                assert edited["content"] == [{"type": "text", "text": "replacement fixture"}]
            else:
                assert edited["placement"] == "steering"

        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["pending_commands"]
            request, command = pending["request_id"], pending["command_id"]
            assert queue_journal_state(scenario, command) == [("admitted",)]
        else:
            assert code == 0
            wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
            receipt = envelopes[-1]["data"]["command"]
            request, command = receipt["request_id"], receipt["command_id"]
            assert queue_journal_state(scenario, command) == [("confirmed",)]
            # Force the CLI to recover from the Host instead of its confirmed cache entry.
            with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
                assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request,)).rowcount == 1

        scenario.restart_source()
        assert queue_update_count(scenario) == count + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["command_id"] == command
        assert queue_update_count(scenario) == count + 1
