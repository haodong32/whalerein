"""GX-04 native delivery mode recovery across isolated result faults."""

import sqlite3
from contextlib import closing, contextmanager, nullcontext
from uuid import uuid4

import pytest
from environment import wait
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.__getattr__("native-dsh")


@contextmanager
def fail_terminal_send_commit(scenario):
    """Leave the admitted intent durable while failing its terminal update."""
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("""
            CREATE TRIGGER fixture_send_commit_fault BEFORE UPDATE OF state ON journal
            WHEN NEW.kind = 'send' AND NEW.state = 'confirmed'
            BEGIN SELECT RAISE(ABORT, 'fixture send journal failure'); END
        """)
        try:
            yield
        finally:
            db.execute("DROP TRIGGER fixture_send_commit_fault")


@pytest.mark.parametrize("delivery,fault", [
    pytest.param(delivery, fault, marks=pytest.mark.description(
        f"Native {delivery} delivery under {fault} preserves its outcome without another mutation."
    ))
    for delivery in ("enqueue-after-run", "start-if-idle", "steer")
    for fault in ("journal", "notification")
])
def test_gx04_native_delivery_modes_recover_without_replay(
    delivery, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native delivery survives a controlled result fault without a second user event."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert not native_user_messages(scenario, native)
    command = uuid4().hex
    prompt = "synthetic delivery"
    scenario.model.plan()
    if fault == "notification":
        scenario.owner("drop_command_reply", command_id=command)

    commit_fault = fail_terminal_send_commit(scenario) if fault == "journal" else nullcontext()
    with commit_fault:
        code, envelopes = device.invoke(
            "session", "send", session, "--detach", "--delivery", delivery, "--operation-id", command, "--", prompt,
            success=False,
        )
        if fault == "journal":
            code, outcome = device.settle_detached_delivery(code, envelopes[-1], session, prompt, delivery)
            assert code == 7 and outcome["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["sends"]
            assert pending["operation_id"] == command
        else:
            assert code == 0
            wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
            operation = envelopes[-1]["data"]
            assert operation["operation_id"] == command
            receipt = device.confirm_detached_delivery(operation, session, prompt, delivery)
            assert receipt["command_id"] == receipt["delivery_id"] == command

    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert scenario.model.calls == 1
    assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        expected = "admitted" if fault == "journal" else "confirmed"
        assert db.execute(
            "SELECT state FROM journal WHERE kind = 'send' AND operation_id = ?", (command,),
        ).fetchall() == [(expected,)]

    scenario.restart_source()
    code, envelopes = device.invoke("operation", "recover", command, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        recovered = envelopes[-1]["data"]["receipt"]
        assert code == 0 and recovered["command_id"] == recovered["delivery_id"] == command
    assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
    assert scenario.model.calls == 1
