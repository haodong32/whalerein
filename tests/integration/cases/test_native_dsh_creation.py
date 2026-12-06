"""Native DSH integration scenarios for creation."""

import json
from subprocess import CalledProcessError

import pytest

from native_app_server import native_app_server
from native_creation_helpers import (
    arm_creation_fault,
    native_creation_facts,
    native_session_ids,
    native_workspace,
    public_session_ids,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_adapter_create_default_and_reuse(rust_scenario, rust_paired_device):
    """An isolated DSH create delegates the default location and reuses an eligible blank identity."""
    scenario = rust_scenario
    device = rust_paired_device
    assert device.sessions(scenario.host) == []
    first = scenario.request("session.create")
    native_id = first["session_id"]
    assert native_id
    scenario.owner("refresh_inventory")
    listed = device.sessions(scenario.host)
    assert len(listed) == 1
    second = scenario.request("session.create", preferred_session_id=native_id)
    assert second["session_id"] == native_id
    scenario.owner("refresh_inventory")
    assert [item["session_id"] for item in device.sessions(scenario.host)] == [listed[0]["session_id"]]
    assert scenario.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_adapter_workspace_attachment_and_failure(rust_scenario, rust_paired_device):
    """An unproven native attachment failure remains unknown after create and reuse."""
    scenario, device = rust_scenario, rust_paired_device
    workspace = native_workspace(scenario)["workspaceId"]
    attached = scenario.request("session.create", workspace_id=workspace)
    existing = attached["session_id"]
    assert native_creation_facts(scenario) == [
        {"sessionId": existing, "attached": True, "presetId": native_workspace(scenario)["presetId"]},
    ]
    scenario.owner("refresh_inventory")
    before = public_session_ids(device, scenario)
    for preferred in (existing, None):
        before_native = native_session_ids(scenario)
        facts = arm_creation_fault(scenario, "attach")
        params = {"preferred_session_id": preferred} if preferred is not None else {}
        with pytest.raises(CalledProcessError) as failure:
            scenario.request("session.create", workspace_id=workspace, **params)
        assert "probe failed: -32012 " in failure.value.stderr
        assert json.loads(facts.read_text(encoding="utf-8")) == {"attachmentEntered": True}
        delta = native_session_ids(scenario) - before_native
        assert len(delta) == int(preferred is None)
    scenario.owner("refresh_inventory")
    assert len(public_session_ids(device, scenario) - before) == 1
    assert scenario.model.calls == 0


def test_native_adapter_creation_concurrency_and_restart(native_app_server):
    """Concurrent App Server clients and a cold restart preserve one blank native session identity."""
    start, create_preferred, _, model = native_app_server
    preferred = "fixture-preferred-identity"
    with start():
        created = create_preferred(preferred, 2)
        assert created["session_ids"] == [preferred, preferred]

    with start():
        recovered = create_preferred(preferred, 1)
    assert recovered["session_ids"] == [preferred]
    assert recovered["profile_id"] == created["profile_id"]
    assert recovered["incarnation_id"] != created["incarnation_id"]
    assert model.calls == 0


def test_native_adapter_explicit_directory_and_missing_workspace(rust_scenario, rust_paired_device):
    """Native create ensures a requested directory and rejects a missing workspace before mutation."""
    scenario, device = rust_scenario, rust_paired_device
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    with pytest.raises(CalledProcessError) as failure:
        scenario.request("session.create", workspace_id="fixture-missing-workspace")
    assert "probe failed: -32012 " in failure.value.stderr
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


def test_native_cli_production_entry_points(rust_scenario, rust_paired_device, rust_session_id):
    """The CLI can use catalog, model, queue, wait, create and fork with the shipped capabilities."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_before = scenario.only_native_session()
    catalog = device.call("session", "models", "--host", scenario.host)
    assert catalog["groups"], "Native model catalog is empty"
    model = device.call("session", "model", "get", session)
    assert model["default_selection"] is not None
    assert device.call("session", "wait", session, "--timeout", "3")["reason"] == "idle"
    queue = device.call("session", "queue", "list", session)
    assert "available" in queue
    if not queue["available"]:
        native_state = scenario.request("session.state", session_id=native_before)["state"]
        assert native_state["queue"] is None

    created = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert created["disposition"] == "READY"
    parent = created["session_id"]
    assert parent != session
    native_ids = {row["sessionId"] for row in scenario.native_sessions()}
    native_parent, = native_ids - {native_before}
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic production entry", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    forked = device.call("session", "fork", parent)["lifecycle_receipt"]
    assert forked["operation"] == "fork" and forked["session_id"] != parent
    assert forked["parent_session_id"] == parent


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


@pytest.mark.source_creation_probe
def test_native_remote_workspace_creation(rust_scenario, rust_paired_device):
    """An isolated CLI creates a native session attached to the requested workspace."""
    scenario, device = rust_scenario, rust_paired_device
    workspace = native_workspace(scenario)["workspaceId"]
    created = device.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]
    assert created["disposition"] == "READY"
    facts, = native_creation_facts(scenario)
    assert facts["attached"] and facts["sessionId"] == scenario.only_native_session()
    assert public_session_ids(device, scenario) == {created["session_id"]}
    assert scenario.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_create_falls_back_from_started_and_archived_identity(rust_scenario, rust_paired_device):
    """Preferred identities that have started or are archived use native fallback identities."""
    scenario, device = rust_scenario, rust_paired_device
    started = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    native = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(started, "synthetic fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    fallback = scenario.request("session.create", preferred_session_id=native)
    assert fallback["session_id"] != native

    workspace = native_workspace(scenario)["workspaceId"]
    archived = scenario.request("session.create", workspace_id=workspace)["session_id"]
    probe = scenario.directory / "source" / "creation-probe"
    probe.with_name("creation-probe.archive").write_text(archived, encoding="utf-8")
    scenario.native_sessions()
    assert json.loads(probe.with_name("creation-probe.archive-facts").read_text(encoding="utf-8")) == {"archived": True}
    result = scenario.request("session.create", preferred_session_id=archived)
    assert result["session_id"] != archived
    assert len({native, fallback['session_id'], archived, result['session_id']}) == 4
    assert scenario.model.calls == 1


@pytest.mark.source_creation_probe
def test_native_create_explicit_and_missing_preset(rust_scenario, rust_paired_device):
    """An available native preset is applied; absent presets do not produce a claimed identity."""
    scenario, device = rust_scenario, rust_paired_device
    preset = native_workspace(scenario)["presetId"]
    before = public_session_ids(device, scenario)
    native_before = native_session_ids(scenario)
    with pytest.raises(CalledProcessError) as failure:
        scenario.request("session.create", preset="fixture-nonexistent-preset")
    assert "probe failed:" in failure.value.stderr
    assert public_session_ids(device, scenario) == before and native_session_ids(scenario) == native_before
    created = scenario.request("session.create", preset=preset)
    facts, = native_creation_facts(scenario)
    assert facts["sessionId"] == created["session_id"] and facts["presetId"] == preset
    scenario.owner("refresh_inventory")
    assert len(public_session_ids(device, scenario) - before) == 1
    assert scenario.model.calls == 0


@pytest.mark.capture_delivery_replay
@pytest.mark.source_creation_probe
@pytest.mark.source_create_counter
def test_native_remote_workspace_attachment_unknown(rust_scenario, rust_paired_device):
    """An unproven native attachment failure reports unknown without retrying create."""
    scenario, device = rust_scenario, rust_paired_device
    workspace = native_workspace(scenario)["workspaceId"]
    before = public_session_ids(device, scenario)
    facts = arm_creation_fault(scenario, "attach")
    code, envelopes = device.invoke("session", "create", "--host", scenario.host, "--workspace", workspace, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert not envelopes[-1].get("data", {}).get("lifecycle_receipt")
    assert json.loads(facts.read_text(encoding="utf-8")) == {"attachmentEntered": True}
    scenario.owner("refresh_inventory")
    after = public_session_ids(device, scenario)
    assert len(after - before) == 1
    native = scenario.only_native_session()
    pending, = device.call("operation", "list")["pending_commands"]
    command = pending["command_id"]
    status, result = scenario.delivery_replay.replay(command)
    assert status in (200, 202) and result["commandId"] == command
    code, values = device.invoke("operation", "recover", pending["request_id"], success=False)
    assert code == 7 and values[-1]["error"]["code"] == "unknown"
    assert public_session_ids(device, scenario) == after and scenario.only_native_session() == native
    assert scenario.source_create_calls() == 1 and scenario.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_remote_workspace_with_preset_and_independent_creations(rust_scenario, rust_paired_device):
    """Distinct native create commands at one workspace retain distinct IDs and the requested preset."""
    scenario, device = rust_scenario, rust_paired_device
    placement = native_workspace(scenario)
    args = (
        "session", "create", "--host", scenario.host,
        "--workspace", placement["workspaceId"], "--preset", placement["presetId"],
    )
    first, second = [device.call(*args)["lifecycle_receipt"] for _ in range(2)]
    assert first["session_id"] != second["session_id"]
    assert all(receipt["disposition"] == "READY" for receipt in (first, second))
    facts = native_creation_facts(scenario)
    assert len(facts) == 2 and {fact["sessionId"] for fact in facts} == native_session_ids(scenario)
    assert all(fact["attached"] and fact["presetId"] == placement["presetId"] for fact in facts)
    assert scenario.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_workspace_error_can_occur_after_session_persistence(rust_scenario):
    """Detect whether the same workspace error can arise inside preset setup after persistence."""
    scenario = rust_scenario
    placement = native_workspace(scenario)
    facts = arm_creation_fault(scenario, "nested-workspace")
    with pytest.raises(CalledProcessError) as failure:
        scenario.request(
            "session.create", preferred_session_id="fixture-workspace-race",
            workspace_id=placement["workspaceId"], preset=placement["presetId"],
        )
    assert "probe failed: -32012 " in failure.value.stderr
    assert json.loads(facts.read_text(encoding="utf-8")) == {"persisted": True}
    assert scenario.model.calls == 0
