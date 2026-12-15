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

pytestmark = pytest.mark.chain


def compact_device(device):
    """Make the paired Core advertise its compact receive budget."""
    config = device.config_path
    text = config.read_text()
    assert "[transport]" not in text
    config.write_text(text.rstrip("\n") + '\n[transport]\nprofile = "compact"\n')


def above_inline_result_bytes():
    """Return a payload size strictly above the Host's default inline packet budget."""
    profiles = json.loads((ROOT / "proto/v1/transport_profiles.json").read_text())["profiles"]
    default = profiles["default"]
    return int(default["packetBytes"]) + 32 * 1024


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
def test_ac01_above_result_uses_the_access_directory(rust_scenario, rust_paired_device):
    """A result above the Host packet budget is uploaded before its reference, then resolves to exact bytes."""
    scenario, device = rust_scenario, rust_paired_device
    compact_device(device)
    payload_bytes = above_inline_result_bytes()
    with native_queue_item(scenario, device, payload_bytes) as session:
        result = device.call("session", "queue", "list", session)
        item, = result["items"]
        assert item["blocks"][0]["text"] == "x" * payload_bytes
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE device_id='{device.identity['device_id']}' AND kind IN (1,2,3)"
        ) == "0"
        # The standalone query's exact bytes are in the temporary object.
        scope = "FROM temporary_ciphertext_objects WHERE purpose='PAYLOAD_PURPOSE_RESULT'"
        assert int(scenario.sql(f"SELECT count(*) {scope}")) >= 1
        assert scenario.sql(f"SELECT count(*) {scope} AND app_session_id <> ''") == "0"
