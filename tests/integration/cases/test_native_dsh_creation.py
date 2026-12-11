"""Native DSH integration scenarios for creation."""

from subprocess import CalledProcessError

import pytest


pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_adapter_explicit_directory_and_missing_workspace(rust_scenario, rust_paired_device):
    """Native create ensures a requested directory and rejects a missing workspace before mutation."""
    scenario, device = rust_scenario, rust_paired_device
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    with pytest.raises(CalledProcessError) as failure:
        scenario.request("session.create", workspace_id="fixture-missing-workspace")
    assert "probe failed: -32016 " in failure.value.stderr
    assert scenario.native_sessions() == []
    assert {row["session_id"] for row in device.sessions(scenario.host)} == before

    cwd = scenario.directory / "explicit-native-cwd"
    assert not cwd.exists()
    created = scenario.request("session.create", cwd=str(cwd))
    assert cwd.is_dir() and created["session_id"] == scenario.only_native_session()
    scenario.owner("refresh_inventory")
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert len(after - before) == 1
    assert scenario.model.calls == 0


def test_native_remote_session_create_and_reuse(rust_scenario, rust_paired_device):
    """An isolated CLI creates and reuses a native session, then sends a distinct first prompt."""
    scenario, paired_device = rust_scenario, rust_paired_device
    assert scenario.native_sessions() == []
    created = paired_device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    session = created["session_id"]
    assert created["disposition"] == "READY" and scenario.model.calls == 0
    native_before = scenario.only_native_session()
    reused = paired_device.call("session", "create", "--host", scenario.host, "--session-id", session)["lifecycle_receipt"]
    assert reused["session_id"] == session
    assert scenario.only_native_session() == native_before
    assert any(item["session_id"] == session for item in paired_device.sessions(scenario.host))
    scenario.model.plan()
    assert paired_device.send_confirmed(session, "synthetic fixture", delivery="start-if-idle")['status'] == 'succeeded'
    assert len(scenario.wait_for_assistant(native_before)) == 1
    assert scenario.model.calls == 1

