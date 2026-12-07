"""Watch/wait exit-code matrix and not-found behavior for a single Host."""

import signal
import uuid

import pytest

from environment import wait

pytestmark = pytest.mark.chain


def _finish_watch(device, *args):
    stream = device.start_watch("session", "watch", *args)
    try:
        code = stream.wait_exit(timeout=15)
        assert stream.values, "watch produced no terminal envelope"
        return code, stream.values[-1]
    finally:
        stream.close()


@pytest.mark.description("A bounded watch that produces no output times out with exit 7.")
def test_watch_without_output_reports_timeout(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "synthetic earlier turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    code, value = _finish_watch(device, session, "--once", "--timeout", "2")
    assert code == 7 and value["error"]["code"] == "timeout"


@pytest.mark.description(
    "A watch on an offline single Host reports host_offline exit 5 instead of a silent deadline."
)
def test_watch_offline_reports_host_offline(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    device.call("session", "show", session)
    scenario.plugin.close()
    wait(
        lambda: any(
            row["host_id"] == scenario.host and not row["online"] for row in device.hosts()
        ),
        timeout=45,
    )
    code, value = _finish_watch(device, session, "--once", "--timeout", "3")
    assert code == 5 and value["error"]["code"] == "host_offline"


@pytest.mark.description(
    "For a single authorized Host, watch and wait on a nonexistent session report not_found exit 3 rather than a transport timeout."
)
def test_nonexistent_session_watch_and_wait_are_not_found(rust_paired_device):
    device = rust_paired_device
    missing = uuid.uuid4().hex
    code, value = _finish_watch(device, missing, "--once", "--timeout", "3")
    assert code == 3 and value["error"]["code"] == "not_found"
    code, values = device.invoke("session", "wait", missing, "--timeout", "3", success=False)
    assert code == 3 and values[-1]["error"]["code"] == "not_found"


@pytest.mark.source_wait_probe
@pytest.mark.description(
    "Ctrl-C during a wait cancels the Host observation, then the next wait completes instead of blocking on the stale claim."
)
def test_ctrl_c_during_wait_cleans_up_before_the_next_wait(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    observations = scenario.directory / "source" / "wait-probe.observations"
    device.send_confirmed(session, "synthetic cancellable wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    watcher = device.start_watch("session", "wait", session, "--timeout", "30")
    try:
        wait(lambda: "started" in observations.read_text().splitlines(), timeout=15)
        watcher.process.send_signal(signal.SIGINT)
        assert watcher.wait_exit(timeout=15) == 2
        assert watcher.values[-1]["error"]["code"] == "cancelled"
        wait(lambda: "cancelled" in observations.read_text().splitlines(), timeout=6)
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        watcher.close()
        scenario.model.release.set()
    observation = device.call("session", "wait", session, "--timeout", "10")
    assert observation["reason"] == "idle"
