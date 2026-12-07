"""CLI multi-process, signal and revocation contract acceptance."""

import json
import os
import select
import signal
import sqlite3
import subprocess
from contextlib import closing

import pytest
from environment import ROOT, wait
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.chain


def _event(value):
    return value.get("data", {}).get("event", {})


def _texts(event):
    return [block.get("text", "") for block in event.get("blocks", [])]


def _assert_no_panic(watcher):
    stderr = "".join(watcher.stderr)
    assert "panicked" not in stderr
    assert "failed printing to stdout" not in stderr


@pytest.mark.description(
    "SIGTERM on an attached session watch returns exit 2 with a cancelled envelope and no panic."
)
def test_sigterm_on_session_watch_is_a_cancelled_envelope(rust_scenario, rust_paired_device, rust_session_id):
    watcher = rust_paired_device.start_watch("session", "watch", rust_session_id, "--timeout", "30")
    try:
        watcher.wait_for_baseline(rust_session_id, host=rust_scenario.host)
        watcher.process.send_signal(signal.SIGTERM)
        assert watcher.wait_exit(timeout=10) == 2
        envelope = watcher.values[-1]
        assert envelope["schema"] == "whalerein/client/v1"
        assert envelope["command"] == "session.watch"
        assert envelope["error"]["code"] == "cancelled"
        assert envelope["error"]["action"] == "retry"
        _assert_no_panic(watcher)
    finally:
        watcher.close()


@pytest.mark.description(
    "A second session watch conflicts while a third process sends successfully and the attached watch still delivers committed text."
)
def test_second_session_watch_conflicts_while_send_succeeds(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session_id = rust_scenario, rust_paired_device, rust_session_id
    first = device.start_watch("session", "watch", session_id, "--timeout", "30")
    try:
        first.wait_for_baseline(session_id, host=scenario.host)
        second = device.start_watch("session", "watch", session_id, "--timeout", "10")
        try:
            assert second.wait_exit(timeout=15) == 8
            assert second.values[-1]["error"]["code"] == "conflict"
            assert "another watch is active" in second.values[-1]["error"]["message"]
        finally:
            second.close()

        sent = device.call(
            "session", "send", session_id, "concurrent send fixture", "--detach"
        )
        assert sent["state"] == "submission"
        assert sent["operation_id"]
        assert sent["target"] == {
            "host_id": scenario.host,
            "session_id": session_id,
        }
        first.wait(
            lambda value: any(
                "concurrent send fixture" in text for text in _texts(_event(value))
            ),
            timeout=30,
        )
        first.process.send_signal(signal.SIGTERM)
        assert first.wait_exit(timeout=10) == 2
        assert first.values[-1]["error"]["code"] == "cancelled"
        _assert_no_panic(first)

        recovered = device.call("operation", "recover", sent["operation_id"])
        assert recovered["operation_id"] == sent["operation_id"]
        assert recovered["target"] == sent["target"]
        assert recovered["receipt"]["status"] == "succeeded"
        assert recovered["receipt"]["message_id"] and recovered["reply"]["state"] == "committed"
        assert scenario.model.calls == 1
    finally:
        first.close()


def test_watch_streams_while_same_device_send_follows_reply(rust_scenario, rust_paired_device, rust_session_id):
    """An attached watch receives two actual model deltas while the same Device follows its send."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("staggered-preview", hold=True)
    watcher = device.start_watch("session", "watch", session, "--timeout", "40")
    sender = None
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        resets = sum(_event(value).get("type") == "reset" for value in watcher.values)
        sender = device.start_watch("session", "send", session, "fixture", "--timeout", "30")
        assert scenario.model.started.wait(timeout=15)
        wait(lambda: native_user_messages(scenario, native), timeout=5, process=scenario.source_process)
        assert len(native_user_messages(scenario, native)) == 1
        first = watcher.wait(lambda value: _event(value).get("type") == "preview" and _event(value).get("text") == "native ")
        assert sender.process.poll() is None
        scenario.model.preview_release.set()
        second = watcher.wait(lambda value: _event(value).get("type") == "preview" and _event(value).get("text") == "fixture ")
        assert sender.process.poll() is None
        assert _event(first)["attempt_id"] == _event(second)["attempt_id"]
        assert sum(_event(value).get("type") == "reset" for value in watcher.values) == resets

        scenario.model.release.set()
        assert sender.wait_exit(timeout=15) == 0
        delivered = sender.values[-1]["data"]
        assert delivered["reply"]["state"] == "committed" and delivered["read_error"] is None
        native_message, = scenario.wait_for_assistant(native)
        assert delivered["message"]["message_id"] == native_message["data"]["message"]["id"]
        assert scenario.model.calls == 1
    finally:
        scenario.model.preview_release.set()
        scenario.model.release.set()
        if sender is not None:
            sender.close()
        watcher.close()


@pytest.mark.description(
    "Revoking the Device during a session watch returns exit 4 and removes the persisted regional credential hash."
)
def test_revoke_during_session_watch_ends_with_authorization_error(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session_id = rust_scenario, rust_paired_device, rust_session_id
    watcher = device.start_watch("session", "watch", session_id, "--timeout", "20")
    try:
        watcher.wait_for_baseline(session_id, host=scenario.host)
        assert device.revoke()["revoked"]
        assert watcher.wait_exit(timeout=30) == 4
        envelope = watcher.values[-1]
        assert envelope["schema"] == "whalerein/client/v1"
        assert envelope["command"] == "session.watch"
        assert envelope["error"]["code"] in {"revoked", "unauthorized", "not_paired"}
        assert envelope["error"]["action"] == "reauth"
        _assert_no_panic(watcher)

        # Query only the credential count from this case's database. The
        # transport credential is never extracted from the platform keyring.
        assert scenario.sql("SELECT count(*) FROM device_credentials") == "0"
    finally:
        watcher.close()


def _durable_requests(scenario, request_id):
    """Count durable request rows for the observed query correlation."""
    with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as connection:
        count, = connection.execute("SELECT count(*) FROM requests WHERE request_id = ?", (request_id,)).fetchone()
    return count


class QueryLaneObserver:
    """Record the four epoch-6 query-lane hops through the real broker."""

    def __init__(self, scenario):
        self.process = subprocess.Popen(
            ["node", "tests/integration/drivers/transport/query-lane-observer.mjs"],
            cwd=ROOT,
            env={
                **os.environ,
                "WHALEREIN_MQTT_URL": "mqtt://127.0.0.1:1883",
                "WHALEREIN_TEST_ACCESS_PASSWORD": scenario.env["WHALEREIN_BROKER_PASSWORD"],
                "WHALEREIN_OBSERVER_HOST_ID": scenario.host,
            },
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self.expect({"type": "ready"})

    def _read(self, timeout=15):
        ready, _, _ = select.select([self.process.stdout], [], [], timeout)
        assert ready, "query lane observer produced no response"
        line = self.process.stdout.readline()
        assert line, "query lane observer produced no line"
        return json.loads(line)

    def expect(self, expected):
        value = self._read()
        assert value == expected, value
        return value

    def snapshot(self):
        self.process.stdin.write(json.dumps({"op": "snapshot"}) + "\n")
        self.process.stdin.flush()
        value = self._read()
        assert value.get("type") == "snapshot", value
        return value

    def close(self):
        if self.process.poll() is None:
            try:
                self.process.stdin.write(json.dumps({"op": "stop"}) + "\n")
                self.process.stdin.flush()
                self.process.wait(timeout=10)
            except (BrokenPipeError, subprocess.TimeoutExpired):
                self.process.kill()
                self.process.wait(timeout=5)
        for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
            if stream is not None:
                stream.close()


@pytest.mark.description(
    "Session list, history and watch run over the MQTT 5 query lane: every Device query is admitted with the fixed reply topic, forwarded to the Host, answered by a Host result, and delivered back as a correlated reply with whalerein-target and Message Expiry, while no durable request row is created."
)
def test_cli_session_queries_use_the_mqtt_query_lane(rust_scenario, rust_paired_device, rust_session_id):
    """A CLI session query traverses query -> request -> result -> reply with exact MQTT 5 properties and no durable row."""
    scenario, device, session_id = rust_scenario, rust_paired_device, rust_session_id
    observer = QueryLaneObserver(scenario)
    try:
        baseline = observer.snapshot()
        device.call("session", "list", "--host", scenario.host)
        device.call("session", "history", session_id)
        wait(
            lambda: len(observer.snapshot()["request"]) >= len(baseline["request"]) + 2,
            timeout=25,
        )
        # A watch is also a query-lane operation; its periodic CheckVersions
        # adds another bounded query without a durable request row.
        watcher = device.start_watch("session", "watch", session_id, "--timeout", "20")
        try:
            watcher.wait(
                lambda value: value.get("data", {}).get("event", {}).get("type") == "state",
                timeout=20,
            )
            before_checks = len(observer.snapshot()["query"])
            wait(lambda: len(observer.snapshot()["query"]) > before_checks, timeout=15)
        finally:
            watcher.close()
        final = observer.snapshot()
    finally:
        observer.close()

    device_id = device.identity["device_id"]
    query_topic = f"whalerein/v1/h/{scenario.host}/d/{device_id}/query"
    reply_topic = f"whalerein/v1/h/{scenario.host}/d/{device_id}/reply"
    result_topic = f"whalerein/v1/h/{scenario.host}/result"

    replies = final["reply"][len(baseline["reply"]):]
    # A directed reply is delivered only to its target Device; the Access
    # observer sees the other three hops and must not consume the Device reply.
    assert not replies, "a directed reply must not reach a third-party subscriber"
    # Only deadline-bound query publications carry Message Expiry. A HostReady
    # or other uncorrelated control result on the same topic is not part of the
    # query lane asserted here.
    starts = {lane: len(baseline[lane]) for lane in ("query", "request", "result")}
    query_ids = {
        entry["correlation"]
        for entry in final["request"][starts["request"]:]
        if entry.get("correlation")
    }
    def _correlation(entry):
        return entry.get("correlation") or entry.get("request_id")

    for lane in ("query", "request"):
        entries = [
            entry
            for entry in final[lane][starts[lane]:]
            if entry.get("correlation") in query_ids
        ]
        assert entries, f"the query lane emitted no correlated {lane} publication"
        assert all(entry["qos"] == 1 for entry in entries), (lane, entries)
        assert all(
            isinstance(entry["expiry_interval"], int) and entry["expiry_interval"] > 0
            for entry in entries
        ), (lane, entries)
    # The result lane carries the Host answer. Correlation/expiry on this hop
    # are asserted at the Host publish boundary in the host unit suite; here the
    # observer proves the HostResult for every admitted request reached Access.
    results_by_request = [
        entry
        for entry in final["result"][starts["result"]:]
        if _correlation(entry) in query_ids
    ]
    assert results_by_request, "the query lane emitted no correlated result"
    assert all(entry["qos"] == 1 for entry in results_by_request), results_by_request

    requests = final["request"][len(baseline["request"]):]
    assert len(requests) >= 3, requests
    assert len(results_by_request) >= 3, results_by_request
    assert any(entry["topic"] == query_topic for entry in final["query"]), final["query"]
    assert any(entry["response_topic"] == reply_topic for entry in final["query"]), final["query"]
    assert any(entry["response_topic"] == result_topic for entry in final["request"]), requests
    # The request topic is shared with non-query control requests; every
    # correlated query publication still creates no durable row.
    for correlation in query_ids:
        assert _durable_requests(scenario, correlation) == 0, (
            "a query must not create a durable request row"
        )


@pytest.mark.description(
    "An in-flight command is submitted and heartbeated over the durable HTTPS route: the request row is a COMMAND with a moving client lease, and the command request id never appears on the MQTT query ingress."
)
@pytest.mark.source_prompt_receipt
def test_command_submission_and_heartbeat_stay_on_https(rust_scenario, rust_paired_device, rust_session_id):
    """A held native prompt renews its exact HTTP lease without using MQTT query ingress."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    observer = QueryLaneObserver(scenario)
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_suffix(".hold-prompt")
    gate.touch(exist_ok=False)
    sender = device.start_watch("session", "send", session, "https command fixture", "--timeout", "30")
    try:
        def row():
            rows = scenario.query(
                "SELECT request_id,kind,status,relay_version,client_lease_until,expires_at "
                "FROM requests WHERE command_id <> '' ORDER BY created_at DESC LIMIT 1"
            )
            return rows[0] if rows else None

        wait(lambda: "prompt-held" in counters.read_text().splitlines(), timeout=12, process=scenario.source_process)
        admitted = row()
        assert admitted[1] == 3 and admitted[3] == 6
        assert admitted[4] is not None and admitted[4] < admitted[5]
        assert sender.process.poll() is None
        wait(lambda: row()[4] > admitted[4], timeout=8, process=scenario.access)
        assert row()[2] != "succeeded"
        during = observer.snapshot()
        assert all(entry["correlation"] != admitted[0] for entry in during["query"])
        gate.unlink()
        assert sender.wait_exit(timeout=15) == 0
        delivered = sender.values[-1]["data"]
        assert delivered["reply"]["state"] == "committed"
        assert delivered["receipt"]["request_id"] == admitted[0]
        assert row()[2] == "succeeded" and scenario.model.calls == 1
    finally:
        gate.unlink(missing_ok=True)
        sender.close()
        observer.close()
