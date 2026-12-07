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


def assert_queued_image_replaced(scenario, device, session, *, remote_edit):
    native = scenario.only_native_session()
    catalog = scenario.request("model.list")
    provider = next(group["id"] for group in catalog["groups"] if any(
        model["id"] == "deepseek-flash" for model in group["models"]
    ))
    scenario.request("model.select", session_id=native, provider=provider, model="deepseek-flash")
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        local = scenario.request(
            "session.send", session_id=native, request_id="queue-image-fixture", content="fixture text",
            attachments=[{
                "type": "image", "mediaType": "image/png", "name": "fixture.png",
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==",
            }],
        )
        assert local["outcome"] == "accepted"
        original, = scenario.request("queue.read", session_id=native)["items"]
        queue = device.call("session", "queue", "list", session)
        queued, = queue["items"]
        assert queue["available"] and queued["item_id"] == original["id"]
        assert queued["delivery_id"] == original["rpcId"] == local["message_id"]
        image, = [block for block in queued["blocks"] if block["type"] == "attachment"]
        assert image["media_type"] == "image/png" and image["size"] > 0 and not image["available"]
        assert "attachment_ref" not in image
        if remote_edit:
            result = device.call("session", "queue", "edit", session, "--item", queued["item_id"], "replacement fixture")
            assert result["command"]["status"] == "succeeded"
        else:
            result = scenario.request(
                "queue.update", session_id=native, item_id=queued["item_id"], op="edit", content="replacement fixture",
            )
            assert result["outcome"] == "accepted"
        updated, = scenario.request("queue.read", session_id=native)["items"]
        assert updated["content"] == [{"type": "text", "text": "replacement fixture"}]
        assert (updated["id"], updated["placement"], updated["rpcId"]) == (
            original["id"], original["placement"], original["rpcId"],
        )
        updated_remote, = device.call("session", "queue", "list", session)["items"]
        assert updated_remote["blocks"] == [{"type": "text", "text": "replacement fixture"}]
    finally:
        scenario.model.release.set()
