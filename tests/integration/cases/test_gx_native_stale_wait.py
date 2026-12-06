"""GX-04 stale observation after an encrypted channel replacement."""

import json
import subprocess
import time

import pytest

from environment import ROOT, wait

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_wait_probe
def test_gx04_native_stale_wait_does_not_complete_new_channel(rust_scenario, rust_paired_device, rust_session_id):
    """A late native idle result from the old channel cannot complete the replacement wait."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    probe = scenario.directory / "source" / "wait-probe"
    release = probe.with_suffix(".late-release")
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic stale wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    probe.with_suffix(".late-idle").touch(exist_ok=False)
    process = subprocess.Popen(
        device.args("session", "wait", session, "--timeout", "12", "--fail-on-timeout"),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    started = time.monotonic()
    try:
        wait(probe.with_suffix(".late-entered").is_file, timeout=6, process=scenario.source_process)
        original, = scenario.owner("active_waits")
        scenario.owner("close_wait_channel")
        wait(probe.with_suffix(".late-aborted").is_file, timeout=5, process=scenario.source_process)

        def replacement():
            active = scenario.owner("active_waits")
            return len(active) == 1 and active[0]["channel"] != original["channel"]

        wait(replacement, timeout=6, process=scenario.plugin)
        release.touch(exist_ok=False)
        wait(probe.with_suffix(".late-returned").is_file, timeout=5, process=scenario.source_process)
        with pytest.raises(subprocess.TimeoutExpired):
            process.wait(timeout=0.3)
        assert replacement()
        assert scenario.request("session.state", session_id=native)["state"]["running"]
        scenario.model.release.set()
        stdout, _ = process.communicate(timeout=13)
        assert process.returncode == 0
        assert json.loads(stdout)["data"]["reason"] == "idle"
        assert time.monotonic() - started < 15 and scenario.model.calls == 1
    finally:
        release.touch(exist_ok=True)
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
