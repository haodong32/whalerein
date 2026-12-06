"""AC-01.above and AC-02.inline/reference through the real Host and Access.

A result above the Host-to-Access packet budget is uploaded and published as a
reference; the paired CLI resolves it through the Access directory and prints
the exact content. A small result stays inline and creates no directory object.
"""

import json
import os
import select
import subprocess
from contextlib import contextmanager

import pytest
from environment import ROOT, wait
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.chain


def compact_device(device):
    """Make the paired Core advertise its 32 KiB compact receive budget."""
    config = device.config_path
    text = config.read_text()
    assert "[transport]" not in text
    config.write_text(text.rstrip("\n") + '\n[transport]\nprofile = "compact"\n')


@contextmanager
def native_queue_item(scenario, device, size):
    """Populate the native inbox without creating any encrypted CLI request rows."""
    created = scenario.request("session.create")
    native = created["session_id"]
    public, = device.sessions(scenario.host)
    session = public["session_id"]
    scenario.model.plan(hold=True)
    try:
        running = scenario.request(
            "session.send", session_id=native, request_id="fixture-running-relay-turn",
            content="synthetic relay turn",
        )
        assert running["outcome"] == "accepted" and scenario.model.started.wait(timeout=15)
        queued = scenario.request(
            "session.send", session_id=native, request_id="fixture-relay-item",
            content="x" * size, mode="queue",
        )
        assert queued["outcome"] == "accepted"
        wait(lambda: bool(scenario.request("queue.read", session_id=native)["items"]), timeout=10)
        yield session
    finally:
        scenario.model.release.set()


@pytest.mark.relay_directory
def test_ac02_inline_result_stays_inline(rust_scenario, rust_paired_device):
    """A small queue result is read inline and leaves no temporary ciphertext reference."""
    scenario, device = rust_scenario, rust_paired_device
    with native_queue_item(scenario, device, 512) as session:
        result = device.call("session", "queue", "list", session)
        item, = result["items"]
        assert item["blocks"][0]["text"] == "x" * 512
        assert scenario.sql(
            "SELECT count(*) FROM temporary_ciphertext_objects WHERE purpose='PAYLOAD_PURPOSE_RESULT'"
        ) == "0"
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE device_id='{device.identity['device_id']}' AND kind IN (1,2,3)"
        ) == "0"


@pytest.mark.relay_directory
def test_ac01_above_result_uses_the_access_directory(rust_scenario, rust_paired_device):
    """A result above the Host packet budget is uploaded before its reference, then resolves to exact bytes."""
    scenario, device = rust_scenario, rust_paired_device
    compact_device(device)
    with native_queue_item(scenario, device, 100 * 1024) as session:
        result = device.call("session", "queue", "list", session)
        item, = result["items"]
        assert item["blocks"][0]["text"] == "x" * (100 * 1024)
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE device_id='{device.identity['device_id']}' AND kind IN (1,2,3)"
        ) == "0"
        # The standalone query's exact bytes are in the temporary object.
        scope = "FROM temporary_ciphertext_objects WHERE purpose='PAYLOAD_PURPOSE_RESULT'"
        assert int(scenario.sql(f"SELECT count(*) {scope}")) >= 1
        assert scenario.sql(f"SELECT count(*) {scope} AND app_session_id <> ''") == "0"


@pytest.mark.relay_directory
def test_ac02_duplicate_result_read_is_harmless(rust_scenario, rust_paired_device):
    """Reading the result twice preserves its exact content and creates no durable query row."""
    scenario, device = rust_scenario, rust_paired_device
    with native_queue_item(scenario, device, 4096) as session:
        first = device.call("session", "queue", "list", session)
        second = device.call("session", "queue", "list", session)
        assert first["items"][0]["blocks"][0]["text"] == second["items"][0]["blocks"][0]["text"] == "x" * 4096
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE kind=2 AND device_id='{device.identity['device_id']}'"
        ) == "0"


class LiveTopicObserver:
    """Record Host live and control event PUBLISHes through the real broker."""

    def __init__(self, scenario):
        self.process = subprocess.Popen(
            ["node", "tests/integration/drivers/transport/live-topic-observer.mjs"],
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
        self._expect({"type": "ready"})

    def _read(self, timeout=10):
        ready, _, _ = select.select([self.process.stdout], [], [], timeout)
        assert ready, "live topic observer produced no response"
        line = self.process.stdout.readline()
        assert line, "live topic observer produced no line"
        return json.loads(line)

    def _expect(self, expected):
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


def _event(value):
    return value.get("data", {}).get("event", {})


def _event_text(event):
    # A preview carries its displayable text directly; a committed message
    # carries typed blocks.
    if isinstance(event.get("text"), str):
        return event["text"]
    return "".join(block.get("text", "") for block in event.get("blocks", []))


@pytest.mark.description(
    "When an active Watch receives an incomplete live preview, the Host publishes it directly on the Device QoS 0 live topic without Access republishing and without a whalerein-target stamp, the retired Host live topic stays empty, a concurrent HTTPS history read returns committed state, the control event topic carries no preview, and the committed message is still delivered once at QoS 1."
)
def test_ac15_live_preview_only_and_committed_authority(rust_scenario, rust_paired_device, rust_session_id):
    """A dropped native live frame never compromises the authoritative final history."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    observer = LiveTopicObserver(scenario)
    model = scenario.model
    model.plan("staggered-preview", hold=True, hold_before_output=True)
    model.settle_release.clear()
    watcher = device.start_watch("session", "watch", session, "--timeout", "35")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        sent = device.send_confirmed(session, "synthetic preview transport fixture", delivery="start-if-idle")
        assert model.started.wait(timeout=15)
        watcher.wait(lambda value: _event(value).get("message_id") == sent["delivery_id"])
        baseline = observer.snapshot()

        model.opening_release.set()
        watcher.wait(lambda value: _event(value).get("type") == "preview" and _event_text(_event(value)), timeout=15)
        during = observer.snapshot()
        assert len(during["live"]) == len(baseline["live"])
        topic = f"whalerein/v1/h/{scenario.host}/d/{device.identity['device_id']}/live"
        direct = during["device_live"][len(baseline["device_live"]):]
        assert direct and all(entry["topic"] == topic and entry["qos"] == 0 for entry in direct)
        assert all("whalerein-target" not in entry["properties"] for entry in direct)
        assert len(during["event"]) == len(baseline["event"])
        assert len(during["device_event"]) == len(baseline["device_event"])
        assert not any(row.get("role") == "ASSISTANT" for row in device.history(session)["messages"])

        scenario.owner("drop_live_delta", session=session)
        model.preview_release.set()
        wait(lambda: scenario.owner("dropped_live_deltas") == 1, timeout=8, process=scenario.plugin)
        model.release.set()
        watcher.wait(lambda value: _event(value).get("type") == "preview" and _event(value).get("incomplete"), timeout=10)
        model.settle_release.set()

        reply, = scenario.wait_for_assistant(native)
        reply_id = reply["data"]["message"]["id"]
        watcher.wait(lambda value: _event(value).get("message_id") == reply_id, timeout=15)
        committed = [_event(value) for value in watcher.values if _event(value).get("message_id") == reply_id]
        assert len(committed) == 1 and _event_text(committed[0]) == "native fixture response"
        after = observer.snapshot()
        assert len(after["event"]) > len(baseline["event"])
        assert all(entry["qos"] == 1 for entry in after["event"][len(baseline["event"]):])
        assert all(entry["qos"] == 0 for entry in after["device_live"][len(baseline["device_live"]):])
        assert len(after["live"]) == len(baseline["live"])
    finally:
        model.opening_release.set()
        model.preview_release.set()
        model.release.set()
        model.settle_release.set()
        watcher.close()
        observer.close()


@pytest.mark.description(
    "When the live Watch receiver is disconnected, a foreground send on the same Device still completes through the control path."
)
def test_ac16_disconnected_live_delivery_does_not_block_control(rust_scenario, rust_paired_device, rust_session_id):
    """A disconnected live receiver drops previews while the same Device keeps sending."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    watcher = device.start_watch("session", "watch", session, "--timeout", "25")
    scenario.model.plan(hold=True)
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        device.send_confirmed(session, "synthetic live before disconnect", delivery="start-if-idle")
        watcher.wait(lambda value: _event(value).get("type") == "preview", timeout=15)
        watcher.close()
        assert scenario.request("session.state", session_id=native)["state"]["running"]
        receipt = device.send_confirmed(session, "control after live disconnect", delivery="enqueue-after-run")
        assert receipt["status"] == "succeeded" and receipt["delivery_id"]
        queued, = scenario.request("queue.read", session_id=native)["items"]
        assert queued["rpcId"] == receipt["delivery_id"]
        scenario.model.release.set()
        scenario.wait_for_assistant(native, count=2)
        scenario.wait_for_idle(native)
        delivered = [row["source"]["rpcId"] for row in native_user_messages(scenario, native)]
        assert delivered.count(receipt["delivery_id"]) == 1
    finally:
        scenario.model.release.set()
        watcher.close()
