"""Exercise the live DSH inbox while a real model turn is held."""

from contextlib import contextmanager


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
