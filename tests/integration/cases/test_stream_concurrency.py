"""One active watch per client instance; unrelated commands keep working."""

import pytest

pytestmark = pytest.mark.chain


@pytest.mark.description(
    "A second watch for the same client instance fails deterministically with conflict, and send still works while the first watch remains attached."
)
def test_a_second_watch_is_a_deterministic_conflict_while_send_works(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.call("session", "show", session)
    first = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "60")
    try:
        first.wait_for_baseline(session, host=scenario.host)
        competing = device.start_watch("session", "watch", session, "--once", "--timeout", "3")
        try:
            assert competing.wait_exit() == 8
            error = competing.values[-1]["error"]
            assert error["code"] == "conflict" and "another watch is active" in error["message"]
        finally:
            competing.close()

        prompt = "send after conflict fixture"
        delivery = device.send_confirmed(session, prompt, delivery="start-if-idle")
        event = first.wait(
            lambda value: value.get("data", {}).get("event", {}).get("message_id") == delivery["delivery_id"],
            timeout=25,
        )["data"]["event"]
        assert event["type"] == "message" and event["role"] == "USER"
        assert event["session"] == {"host_id": scenario.host, "session_id": session}
        assert [block["text"] for block in event["blocks"] if block["type"] == "text"] == [prompt]
        assert len(scenario.wait_for_assistant(native)) == 1
        scenario.wait_for_idle(native)
    finally:
        first.close()

    second = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "15")
    try:
        second.wait_for_baseline(session, host=scenario.host)
    finally:
        second.close()
