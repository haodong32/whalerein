"""A reconnecting watcher neither replays committed history nor drops new output."""

import sqlite3
from contextlib import closing

import pytest

from environment import wait

pytestmark = pytest.mark.chain


def _messages(watcher):
    return [
        event for value in watcher.values
        if (event := value.get("data", {}).get("event", {})).get("type") == "message"
        and event.get("role") in {"USER", "ASSISTANT"}
    ]


@pytest.mark.description(
    "When the Host connection restarts, an attached watcher reconnects without replaying committed history and receives exactly one copy of the next turn."
)
def test_reconnect_does_not_replay_committed_history(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "baseline history fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)

    def cached_baseline():
        path = device.data_dir / "cache.sqlite3"
        if not path.is_file():
            return False
        with closing(sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True)) as cache:
            return cache.execute(
                "SELECT 1 FROM conversation_recent WHERE host_id=? AND session_id=?",
                (scenario.host, session),
            ).fetchone() is not None

    watcher = device.start_watch("session", "watch", session, "--timeout", "60")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        # State can arrive before the history page. Wait for the saved cursor
        # so this test interrupts an observation that has a repair boundary.
        wait(cached_baseline, timeout=10)
        before, = scenario.owner("active_watch_heads")
        scenario.plugin.close()
        wait(lambda: any(
            row["host_id"] == scenario.host and not row["online"] for row in device.hosts()
        ), timeout=25)
        scenario.start_plugin()
        wait(lambda: any(
            row["host_id"] == scenario.host and row["online"] for row in device.hosts()
        ), timeout=25)
        device.send_confirmed(session, "after reconnect fixture", delivery="start-if-idle")
        scenario.wait_for_assistant(native, count=2)
        try:
            watcher.wait(lambda _: len(_messages(watcher)) >= 2, timeout=35)
        except TimeoutError:
            baselines = [
                value for value in watcher.values
                if value.get("data", {}).get("event", {}).get("type") == "state"
            ]
            roles = {event["role"] for event in _messages(watcher)}
            active = scenario.owner("active_watch_heads")
            if not active:
                pytest.fail("the replacement Host has no registered watch")
            if any(watch_id == before[0] for watch_id, _ in active):
                pytest.fail("the watch registration did not change after restart")
            # RFC v1 history messages carry no per-record sequence; the fixed
            # source head of the history read is the equivalent committed
            # position the replacement Host must have forwarded.
            head = scenario.request("session.history", session_id=native)["head_seq"]
            if not any(cursor and cursor.startswith("seq:") and int(cursor[4:]) >= head
                       for _, cursor in active):
                pytest.fail("the replacement Host has not forwarded the committed history head")
            if len(baselines) < 2:
                pytest.fail("watch did not receive a second source baseline")
            if roles == {"USER"}:
                pytest.fail("watch repaired only the user message")
            if roles == {"ASSISTANT"}:
                pytest.fail("watch repaired only the assistant message")
            pytest.fail("watch reattached without repairing conversation output")
        except AssertionError:
            envelope = watcher.values[-1]
            code = envelope.get("error", {}).get("code")
            if code == "unauthorized":
                pytest.fail("reconnecting watch received an authorization denial")
            if code == "forbidden":
                pytest.fail("reconnecting watch received a scope denial")
            if code in ("not_paired", "revoked"):
                pytest.fail("reconnecting watch lost its pairing")
            if code == "host_offline":
                pytest.fail("reconnecting watch treated Host downtime as terminal")
            if code == "security":
                pytest.fail("reconnecting watch rejected its source response")
            if code == "invalid_argument":
                pytest.fail("reconnecting watch sent an invalid observation request")
            if code is None:
                pytest.fail("reconnecting watch exited without a typed error")
            pytest.fail("reconnecting watch received another typed error")
    finally:
        watcher.close()

    messages = _messages(watcher)
    assert sorted(message["role"] for message in messages) == ["ASSISTANT", "USER"]
    ids = {message["message_id"] for message in messages}
    assert len(ids) == 2 and all(ids)
    text = [block.get("text", "") for message in messages for block in message.get("blocks", [])]
    assert any("after reconnect fixture" in value for value in text)
    assert all("baseline history fixture" not in value for value in text)
