"""Controlled encrypted wait deadline and transport-failure acceptance."""

import json
import subprocess
import time
from pathlib import Path
from urllib.request import urlopen

import pytest
from environment import ROOT, wait

pytestmark = pytest.mark.chain

# The product must honor the requested wait deadline. Twelve seconds leaves
# enough room for an Access restart and Host reconnect under host load while
# still proving the CLI waits out the deadline and stops close to it.
WAIT_SECONDS = 12
FIRST_SLICE_TIMEOUT = 8
# Preserve the original relative bounds (7.4/8 .. 9.0/8) as the requested
# deadline grows: a pass must wait nearly the full window and stop close to it.
MIN_ELAPSED_RATIO = 0.925
MAX_ELAPSED_RATIO = 1.125


def start_wait(device, session, seconds=WAIT_SECONDS):
    return subprocess.Popen(
        device.args("session", "wait", session, "--timeout", str(seconds)),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )


def active_slice(scenario, previous_channel=None):
    slices = scenario.owner("active_waits")
    if len(slices) == 1 and slices[0]["channel"] != previous_channel:
        return slices[0]
    return None


def after_first_wait_slice(scenario):
    # The Host counter advances only after it returns a full encrypted slice,
    # whereas the source probe also sees shorter internal DSH polls.
    with urlopen(f"http://{scenario.metrics_address}/metrics", timeout=1) as response:
        return b'whalerein_hub_operations_total{kind="wait",outcome="confirmed"} 1' in response.read()


def access_loss_after_valid_slice(scenario, device, session, restore, seconds=WAIT_SECONDS):
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic running wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    scenario.owner("limit_wait_slices", timeout_ms=1_000)
    process = start_wait(device, session, seconds)
    started = time.monotonic()
    try:
        wait(
            lambda: after_first_wait_slice(scenario) and active_slice(scenario),
            timeout=FIRST_SLICE_TIMEOUT, process=scenario.plugin,
        )
        assert process.poll() is None
        scenario.access.close()
        if restore:
            time.sleep(0.5)
            scenario.start_access()
        stdout, _ = process.communicate(timeout=seconds + 8)
        elapsed = time.monotonic() - started
        return process.returncode, json.loads(stdout), elapsed, native
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.host_metrics
def test_wait_deadline_transient_access_failure_recovers(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """An Access outage followed by recovery preserves a valid timeout and bounded deadline."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        code, result, elapsed, native = access_loss_after_valid_slice(scenario, device, session, True)
        Path("/reports/wait-access-recovered.json").write_text(json.dumps({
            "requested_seconds": WAIT_SECONDS,
            "elapsed_seconds": round(elapsed, 3), "exit": code,
            "reason": result.get("data", {}).get("reason"),
        }))
        assert code == 0 and result["data"]["reason"] == "timeout"
        assert WAIT_SECONDS * MIN_ELAPSED_RATIO <= elapsed <= WAIT_SECONDS * MAX_ELAPSED_RATIO
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
