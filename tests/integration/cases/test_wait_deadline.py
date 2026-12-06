"""Controlled encrypted wait deadline and transport-failure acceptance."""

import json
import subprocess
import time
from pathlib import Path
from urllib.request import urlopen

import pytest
from environment import ROOT, wait

pytestmark = pytest.mark.chain


def start_wait(device, session, seconds=8):
    return subprocess.Popen(
        device.args("session", "wait", session, "--timeout", str(seconds)),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )


def active_slice(scenario, previous_channel=None):
    slices = scenario.owner("active_waits")
    if len(slices) == 1 and slices[0]["channel"] != previous_channel:
        return slices[0]
    return None


def begin_running_wait(scenario, device, session, seconds=8):
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic deadline turn", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    return native, start_wait(device, session, seconds)


def test_wait_deadline_replacement_does_not_reset_total(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """Replacing a live wait channel near the deadline leaves the original deadline intact."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native, process = begin_running_wait(scenario, device, session)
    started = time.monotonic()
    try:
        wait(lambda: active_slice(scenario), timeout=5)
        first = active_slice(scenario)
        wait(lambda: time.monotonic() - started >= 6.0, timeout=7)
        previous = active_slice(scenario)
        assert previous["channel"] == first["channel"]
        scenario.owner("close_wait_channel")
        wait(lambda: active_slice(scenario, previous["channel"]), timeout=2)
        replacement = active_slice(scenario, previous["channel"])
        stdout, _ = process.communicate(timeout=5)
        elapsed = time.monotonic() - started
        result = json.loads(stdout)
        Path("/reports/wait-near-deadline.json").write_text(json.dumps({
            "elapsed_seconds": round(elapsed, 3), "initial_slice_ms": first["timeout_ms"],
            "reissued_slice_ms": replacement["timeout_ms"], "exit": process.returncode,
            "reason": result.get("data", {}).get("reason"),
        }))
        assert process.returncode == 0 and result["data"]["reason"] == "timeout"
        assert 7.4 <= elapsed <= 9.0
        assert 0 < replacement["timeout_ms"] < first["timeout_ms"]
        assert replacement["timeout_ms"] <= 2_200
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.host_metrics
def test_wait_deadline_transport_expiry_after_valid_slice_is_error(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """A transport expiry after a valid slice is an error before the overall deadline."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native, process = begin_running_wait(scenario, device, session, seconds=10)
    started = time.monotonic()
    try:
        wait(lambda: after_first_wait_slice(scenario) and active_slice(scenario), timeout=8)
        scenario.owner("expire_wait_result")
        stdout, _ = process.communicate(timeout=6)
        elapsed = time.monotonic() - started
        result = json.loads(stdout)
        Path("/reports/wait-transport-expiry.json").write_text(json.dumps({
            "elapsed_seconds": round(elapsed, 3), "exit": process.returncode,
            "code": result.get("error", {}).get("code"), "has_data": "data" in result,
        }))
        assert process.returncode == 7 and result["error"]["code"] == "expired"
        assert result["data"]["target"]["session_id"] == session
        assert elapsed < 10
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def after_first_wait_slice(scenario):
    # The Host counter advances only after it returns a full encrypted slice,
    # whereas the source probe also sees shorter internal DSH polls.
    with urlopen(f"http://{scenario.metrics_address}/metrics", timeout=1) as response:
        return b'whalerein_hub_operations_total{kind="wait",outcome="confirmed"} 1' in response.read()


def access_loss_after_valid_slice(scenario, device, session, restore):
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic running wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    scenario.owner("limit_wait_slices", timeout_ms=1_000)
    process = start_wait(device, session)
    started = time.monotonic()
    try:
        wait(
            lambda: after_first_wait_slice(scenario) and active_slice(scenario),
            timeout=7, process=scenario.plugin,
        )
        assert process.poll() is None
        scenario.access.close()
        if restore:
            time.sleep(0.5)
            scenario.start_access()
        stdout, _ = process.communicate(timeout=12)
        elapsed = time.monotonic() - started
        return process.returncode, json.loads(stdout), elapsed, native
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.host_metrics
def test_wait_deadline_access_loss_after_valid_slice_is_error(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """Losing Access after a valid slice remains a transport error, never a successful business timeout."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        code, result, elapsed, native = access_loss_after_valid_slice(scenario, device, session, False)
        Path("/reports/wait-access-loss.json").write_text(json.dumps({
            "elapsed_seconds": round(elapsed, 3), "exit": code,
            "code": result.get("error", {}).get("code"),
            "reason": result.get("data", {}).get("reason"),
        }))
        assert code != 0 and "error" in result and result["data"]["target"]["session_id"] == session
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()


@pytest.mark.host_metrics
def test_wait_deadline_transient_access_failure_recovers(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """An Access outage followed by recovery preserves a valid timeout and the original deadline."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    try:
        code, result, elapsed, native = access_loss_after_valid_slice(scenario, device, session, True)
        Path("/reports/wait-access-recovered.json").write_text(json.dumps({
            "elapsed_seconds": round(elapsed, 3), "exit": code,
            "reason": result.get("data", {}).get("reason"),
        }))
        assert code == 0 and result["data"]["reason"] == "timeout"
        assert 7.4 <= elapsed <= 9.0
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
