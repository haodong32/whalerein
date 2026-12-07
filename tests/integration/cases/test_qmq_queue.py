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

        for index, content in enumerate((text, large)):
            code, values = device.invoke(*args, "--stdin", stdin_text=content, success=False)
            if code != 0:
                failure_code = values[-1].get("error", {}).get("code")
                if index == 0:
                    pytest.fail("short UTF-8 queue edit failed")
                if failure_code == "payload_too_large":
                    pytest.fail("large UTF-8 queue edit exceeded a transport budget")
                if failure_code == "unknown":
                    pytest.fail("large UTF-8 queue edit was not confirmed")
                pytest.fail("large UTF-8 queue edit failed")
            current, = items()
            assert current["item_id"] == item["item_id"]
            assert fingerprint(current["blocks"][0]["text"]) == fingerprint(content)

        code, values = device.invoke(*args, "--stdin", stdin_text="  \n\t ", success=False)
        assert code == 2 and values[-1]["error"]["code"] == "invalid_argument"
        assert fingerprint(items()[0]["blocks"][0]["text"]) == fingerprint(large)
    finally:
        scenario.model.release.set()


@pytest.mark.source_queue_probe
@pytest.mark.description("Queue promotion availability follows live state and a state flip is a definitive conflict.")
def test_queue_promotion_follows_live_state(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    counters = scenario.directory / "source" / "source-counters"
    idle = counters.with_suffix(".queue-idle")
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic active queue turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        queued = scenario.request("session.send", session_id=native, mode="queue", content="synthetic queued turn")
        assert queued["outcome"] == "accepted"

        def items():
            return device.call("session", "queue", "list", session)["items"]

        wait(items, timeout=10)
        item, = items()
        assert "PROMOTE" in item["actions"]
        args = ("session", "queue", "steer", session, "--item", item["item_id"])
        idle.touch(exist_ok=False)
        observed, = items()
        assert observed["item_id"] == item["item_id"] and "PROMOTE" not in observed["actions"]
        code, values = device.invoke(*args, success=False)
        assert code == 8 and values[-1]["error"]["code"] == "conflict"
        assert "update-queue" not in counters.read_text(encoding="utf-8").splitlines()
        idle.unlink()

        assert "PROMOTE" in items()[0]["actions"]
        command = device.call(*args)["command"]
        assert command["status"] == "succeeded"
        promoted, = items()
        assert promoted["item_id"] == item["item_id"] and promoted["placement"] == "STEERING"
        assert counters.read_text(encoding="utf-8").splitlines().count("update-queue") == 1
    finally:
        idle.unlink(missing_ok=True)
        scenario.model.release.set()
