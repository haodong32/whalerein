"""Exercise the live DSH inbox while a real model turn is held."""

import sqlite3
from contextlib import closing, contextmanager


def delivery_id(message):
    """The request identity a committed user message was submitted with."""
    return message.get("delivery_id") or message["message_id"]


def native_user_messages(scenario, native):
    """Committed submitted prompts; internal context never reaches the user lane."""
    messages = scenario.request("session.history", session_id=native)["messages"]
    return [message for message in messages if message["role"] == "user"]


def retained_native_queue(scenario, native):
    queue = scenario.request("queue.read", session_id=native)
    assert isinstance(queue["items"], list)
    return (
        {item["id"] for item in queue["items"]},
        {message["message_id"] for message in native_user_messages(scenario, native)},
    )


@contextmanager
def held_native_queue(scenario, device, session, *messages, native=None, hold_timeout=25):
    native = native or scenario.only_native_session()
    scenario.model.plan(hold=True, hold_timeout=hold_timeout)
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
