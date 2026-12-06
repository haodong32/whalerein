"""Native DSH integration scenarios for creation."""

from subprocess import CalledProcessError

import pytest

from native_app_server import native_app_server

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


def test_native_adapter_workspace_attachment_and_failure(scenario, paired_device):
    """An unproven native attachment failure remains unknown after create and reuse."""
    successful = scenario.request("workspace-native-create")
    existing = (successful["receipt"].get("identity") or {}).get("session_id", "")
    assert existing and successful["attached"]
    attached = scenario.request("workspace-attach-fail", sessionId=existing)
    assert attached.get("result", {}).get("attach_error") == "workspace_attach_failed"
    before = len(paired_device.sessions(scenario.host))
    fresh = scenario.request("workspace-attach-fail")
    assert fresh.get("result", {}).get("attach_error") == "workspace_attach_failed"
    assert len(paired_device.sessions(scenario.host)) == before + 1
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


def test_native_cli_production_entry_points(scenario, paired_device):
    """Open capability advertisement is reachable through the CLI without test-only switches."""
    session = scenario.create()
    paired_device.sessions(scenario.host)
    catalog = paired_device.call("session", "models", "--host", scenario.host)
    assert catalog["groups"], "Native model catalog is empty"
    model = paired_device.call("session", "model", "get", "--session", session)
    assert model["default_selection"] is not None
    assert paired_device.call("session", "wait", session, "--timeout", "1")["reason"] in ("idle", "timeout", "input-required")
    queue_state = paired_device.call("session", "queue", "list", "--session", session)
    assert "available" in queue_state
    created = paired_device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert created["disposition"] == "READY"
    child_source = created["session_id"]
    scenario.model.plan()
    paired_device.send(child_source, "synthetic production entry", delivery="start-if-idle")
    scenario.wait_idle(child_source)
    forked = paired_device.call("session", "fork", child_source)["lifecycle_receipt"]
    assert forked["operation"] == "fork" and forked["session_id"] != child_source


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


def test_native_remote_workspace_creation(scenario, paired_device):
    """An isolated CLI creates a native session attached to the requested workspace."""
    assert scenario.request("test-enable-create")["enabled"]
    workspace = scenario.request("workspace-id")["workspaceId"]
    created = paired_device.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]
    assert created["disposition"] == "READY"
    assert scenario.request("workspace-has-session", sessionId=created["session_id"])["attached"]
    assert scenario.model.calls == 0


def test_native_create_falls_back_from_started_and_archived_identity(scenario):
    """Preferred identities that have started or are archived use native fallback identities."""
    started = scenario.request("create-adapter")["identity"]["session_id"]
    scenario.model.plan()
    scenario.request("start", sessionId=started)
    scenario.wait_idle(started)
    fallback = scenario.request("create-preferred", sessionId=started)
    fallback_id = (fallback.get("identity") or {}).get("session_id", "")
    assert fallback_id and fallback_id != started
    workspace = scenario.request("workspace-native-create")["receipt"]["identity"]["session_id"]
    assert scenario.request("archive-session", sessionId=workspace)["archived"]
    archived = scenario.request("create-preferred", sessionId=workspace)
    archived_id = (archived.get("identity") or {}).get("session_id", "")
    assert archived_id and archived_id != workspace
    assert scenario.model.calls == 1


def test_native_create_explicit_and_missing_preset(scenario, paired_device):
    """An available native preset is applied; absent presets do not produce a claimed identity."""
    before = len(paired_device.sessions(scenario.host))
    missing = scenario.request("create-missing-preset")
    facts = missing.get("result", {})
    assert facts.get("failure_code") in ("not_found", "invalid_argument") or facts.get("entered") is False
    assert len(paired_device.sessions(scenario.host)) == before
    created = scenario.request("create-explicit-preset")
    assert created["available"] and created["confirmed"]
    assert created["receipt"].get("identity", {}).get("session_id")
    assert len(paired_device.sessions(scenario.host)) == before + 1
    assert scenario.model.calls == 0


def test_native_remote_workspace_attachment_unknown(scenario, paired_device):
    """An unproven native attachment failure reports unknown without retrying create."""
    assert scenario.request("test-enable-create")["enabled"]
    workspace = scenario.request("workspace-id")["workspaceId"]
    before = len(paired_device.sessions(scenario.host))
    assert scenario.request("test-fail-next-attachment")["armed"]
    exit_code, envelopes = paired_device.invoke("session", "create", "--host", scenario.host, "--workspace", workspace, success=False)
    assert len(paired_device.sessions(scenario.host)) == before + 1
    receipt = envelopes[-1].get("data", {}).get("lifecycle_receipt")
    if receipt:
        # The native create proved a real identity; only the follow-up
        # workspace attachment failed.
        assert receipt["disposition"] == "READY_WITH_WARNING"
        assert receipt["warning_code"] == "workspace_attach_failed"
        assert exit_code == 0
    else:
        assert exit_code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert scenario.model.calls == 0


def test_native_remote_workspace_with_preset_and_independent_creations(scenario, paired_device):
    """Distinct native create commands at one workspace retain distinct IDs and the requested preset."""
    assert scenario.request("test-enable-create")["enabled"]
    workspace = scenario.request("workspace-id")["workspaceId"]
    preset = scenario.request("default-preset-info")
    assert preset["available"]
    first = paired_device.call("session", "create", "--host", scenario.host, "--workspace", workspace, "--preset", preset["presetId"])["lifecycle_receipt"]
    second = paired_device.call("session", "create", "--host", scenario.host, "--workspace", workspace, "--preset", preset["presetId"])["lifecycle_receipt"]
    assert first["session_id"] != second["session_id"]
    for receipt in (first, second):
        assert receipt["disposition"] == "READY"
        assert scenario.request("workspace-has-session", sessionId=receipt["session_id"])["attached"]
        assert scenario.request("session-has-default-preset", sessionId=receipt["session_id"])["matches"]
    assert scenario.model.calls == 0


def test_native_workspace_error_can_occur_after_session_persistence(scenario):
    """Detect whether the same workspace error can arise inside preset setup after persistence."""
    result = scenario.request("workspace-error-after-persist", sessionId="fixture-workspace-race")
    assert result["persisted"] is True
    # A structured nested workspace error entered native but never proved which
    # session it created; the adapter reports facts without a claimed identity.
    assert result["identity"] is None
    assert scenario.model.calls == 0
