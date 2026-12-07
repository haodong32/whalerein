"""QMQ-16: a profile-level queue opt-out rejects every remote queue command."""

import pytest

pytestmark = [pytest.mark.chain, pytest.mark.source_queue_disabled]


@pytest.mark.parametrize("subcommand", [
    pytest.param(value, marks=pytest.mark.description(
        f"With pendingQueueEnabled=false, queue {value} exits 9 unsupported_capability."
    ))
    for value in ("list", "edit", "remove", "steer")
])
def test_pending_queue_disabled_rejects_every_queue_subcommand(
    rust_scenario, rust_paired_device, rust_session_id, subcommand,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    capability, = device.sessions(scenario.host)
    assert capability["session_id"] == session
    advertised = capability["source_capabilities"]
    assert all(
        advertised[name] is False
        for name in ("pending_queue_read", "pending_queue_edit", "pending_queue_remove", "pending_queue_steer")
    )
    counters = scenario.directory / "source" / "source-counters"
    before = counters.read_text(encoding="utf-8").splitlines()
    args = ["session", "queue", subcommand, session]
    if subcommand != "list":
        args += ["--item", "fixture-queue-item"]
    if subcommand == "edit":
        args += ["replacement"]
    code, values = device.invoke(*args, success=False)
    assert code == 9
    assert values[-1]["error"]["code"] == "unsupported_capability"
    after = counters.read_text(encoding="utf-8").splitlines()
    assert after.count("read-state") == before.count("read-state")
    assert after.count("update-queue") == before.count("update-queue")
