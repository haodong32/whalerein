"""Exercise the live DSH inbox while a real model turn is held."""

import sqlite3
from contextlib import closing, contextmanager


def native_user_messages(scenario, native):
    """DSH also records runtime context as user messages. Only read submitted prompts."""
    history = scenario.request("session.history", session_id=native)["events"]
    return [
        event["data"] for event in history
        if event["type"] == "user/message" and event["data"].get("source", {}).get("kind") == "user"
    ]


def retained_native_queue(scenario, native):
    queue = scenario.request("session.state", session_id=native)["state"]["queue"]
    assert queue is not None
    return {item["id"] for item in queue}, {message["id"] for message in native_user_messages(scenario, native)}


@contextmanager
def held_native_queue(scenario, device, session, *messages):
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        delivery_ids = [
            device.send_confirmed(session, text, delivery="enqueue-after-run")["delivery_id"]
            for text in messages
        ]
        assert len(set(delivery_ids)) == len(messages)
        queue = scenario.request("queue.read", session_id=native)
        assert queue["running"] and len(queue["items"]) == len(messages)
        assert [item["rpcId"] for item in queue["items"]] == delivery_ids
        yield native, queue["items"]
    finally:
        scenario.model.release.set()


def queue_update_count(scenario):
    counters = scenario.directory / "source" / "source-counters"
    return counters.read_text(encoding="utf-8").splitlines().count("update-queue")


def queue_journal_state(scenario, command):
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        return db.execute(
            "SELECT state FROM journal WHERE operation_id = ? AND kind IN ('queue_edit', 'queue_remove', 'queue_promote')",
            (command,),
        ).fetchall()


def arm_queue_fault(scenario, kind):
    marker = scenario.directory / "source" / "source-counters.queue-fault"
    with marker.open("x", encoding="utf-8") as fault:
        fault.write(kind)


def assert_readonly_queue_entry(scenario, device, session, *, kind, actions):
    placement, private = {
        "context": ("context", "synthetic hidden context"),
        "system": ("queued", "synthetic privileged content"),
    }[kind]
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        marker = scenario.directory / "source" / "queue-context"
        marker.write_text(kind, encoding="utf-8")
        original, = scenario.request("queue.read", session_id=native)["items"]
        assert original["placement"] == placement and "rpcId" not in original

        current = device.call("session", "queue", "list", session)
        visible, = current["items"]
        assert visible["item_id"] == original["id"] and visible["placement"] == placement.upper()
        assert visible["actions"] == [] and visible["delivery_id"] is None
        assert private not in str(visible)
        for action in actions:
            options = ("replacement fixture",) if action == "edit" else ()
            code, envelopes = device.invoke(
                "session", "queue", action, session, "--item", original["id"], *options, success=False,
            )
            assert code == 8 and envelopes[-1]["error"]["code"] == "conflict"
        assert scenario.request("queue.read", session_id=native)["items"] == [original]
    finally:
        scenario.model.release.set()
