"""QMQ queue lifecycle: cold vs unknown sessions, exact content round-trip and action availability."""

from hashlib import sha256
import uuid

import pytest

from environment import wait

pytestmark = pytest.mark.chain


@pytest.mark.description("Queue list distinguishes an unknown session (not_found) from a cold session.")
def test_queue_list_distinguishes_unknown_from_cold(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.restart_source()
    missing = uuid.uuid4().hex
    code, values = device.invoke("session", "queue", "list", missing, success=False)
    assert code == 3 and values[-1]["error"]["code"] == "not_found"
    assert values[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": missing}}
    queue = device.call("session", "queue", "list", session)
    assert queue["session_id"] == session and queue["available"] is False
    assert queue["items"] == []
    state = scenario.request("session.state", session_id=native)["state"]
    assert not state["active"] and state["queue"] is None


@pytest.mark.relay_directory
@pytest.mark.description("Queue edit round-trips multi-byte, newline and whitespace content exactly.")
def test_queue_edit_round_trips_multibyte_content(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running queue turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        queued = scenario.request("session.send", session_id=native, mode="queue", content="synthetic queued turn")
        assert queued["outcome"] == "accepted"

        def items():
            return device.call("session", "queue", "list", session)["items"]

        wait(items, timeout=10)
        item, = items()
        args = ("session", "queue", "edit", session, "--item", item["item_id"])
        text = "第一行\n第二行\t😀 café  "
        large = ("数据行\n" * 5000).strip()
        assert len(large.encode("utf-8")) > len(large) * 2

        def fingerprint(value):
            data = value.encode("utf-8")
            return len(data), sha256(data).hexdigest()

        for content in (text, large):
            device.call(*args, "--stdin", stdin_text=content)
            current, = items()
            assert current["item_id"] == item["item_id"]
            assert fingerprint(current["blocks"][0]["text"]) == fingerprint(content)

        code, values = device.invoke(*args, "--stdin", stdin_text="  \n\t ", success=False)
        assert code == 2 and values[-1]["error"]["code"] == "invalid_argument"
        assert fingerprint(items()[0]["blocks"][0]["text"]) == fingerprint(large)
    finally:
        scenario.model.release.set()


@pytest.mark.description("Queue promotion availability follows live state and a state flip is a definitive conflict.")
def test_queue_promotion_follows_live_state(scenario, paired_device):
    session = "qmq-queue-state"
    assert scenario.dsh.process.control("create_queue_session", session_id=session)
    paired_device.sessions(scenario.host)
    actions = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["actions"]
    assert "PROMOTE" in actions
    # The pre-read observes the idle state: promotion is not offered and the
    # command is a definitive conflict, not an unknown outcome.
    assert scenario.dsh.process.control("set_queue_idle", session_id=session)
    assert "PROMOTE" not in paired_device.call("session", "queue", "list", "--session", session)["items"][0]["actions"]
    code, values = paired_device.invoke("session", "queue", "steer", "--session", session, "--item", "queue-fixture", success=False)
    assert code == 8
    assert values[-1]["error"]["code"] == "conflict"
    # Re-reading after the session starts running makes the same action valid.
    assert scenario.dsh.process.control("running", session_id=session)
    assert "PROMOTE" in paired_device.call("session", "queue", "list", "--session", session)["items"][0]["actions"]
    result = paired_device.call("session", "queue", "steer", "--session", session, "--item", "queue-fixture")
    assert result["command"]["status"] == "succeeded"
    refreshed = paired_device.call("session", "queue", "list", "--session", session)
    assert len(refreshed["items"]) == 1
    assert refreshed["items"][0]["placement"] == "STEERING"
