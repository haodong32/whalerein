"""Native DSH integration scenarios for creation."""

import pytest

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_adapter_create_default_and_reuse(scenario, paired_device):
    """An isolated DSH create delegates the default location and reuses an eligible blank identity."""
    first = scenario.request("create-adapter")
    session = (first.get("identity") or {}).get("session_id", "")
    assert session
    second = scenario.request("create-preferred", sessionId=session)
    assert (second.get("identity") or {}).get("session_id") == session
    assert any(item["session_id"] == session for item in paired_device.sessions(scenario.host))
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


def test_native_adapter_creation_concurrency_and_restart(scenario, paired_device):
    """Native per-ID ordering preserves one blank identity across concurrent claims and a restart."""
    preferred = "fixture-preferred-identity"
    result = scenario.request("create-preferred-race", sessionId=preferred)
    assert len(result) == 2 and all((item.get("identity") or {}).get("session_id") == preferred for item in result)
    scenario.native.close()
    scenario.start_native()
    recovered = scenario.request("create-preferred", sessionId=preferred)
    assert (recovered.get("identity") or {}).get("session_id") == preferred
    assert scenario.model.calls == 0


def test_native_adapter_explicit_directory_and_missing_workspace(scenario, paired_device):
    """Native create ensures a requested directory and rejects a missing workspace before mutation."""
    before = len(paired_device.sessions(scenario.host))
    missing = scenario.request("create-missing-workspace")
    facts = missing.get("result", {})
    assert facts.get("failure_code") in ("not_found", "invalid_argument") or facts.get("entered") is False
    assert len(paired_device.sessions(scenario.host)) == before
    created = scenario.request("create-explicit-directory")
    assert created["directory_created"] and (created["receipt"].get("identity") or {}).get("session_id")
    assert len(paired_device.sessions(scenario.host)) == before + 1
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


def test_native_remote_session_create_and_reuse(scenario, paired_device):
    """An isolated CLI creates and reuses a native session, then sends a distinct first prompt."""
    assert scenario.request("test-enable-create")["enabled"]
    created = paired_device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    session = created["session_id"]
    assert created["disposition"] == "READY" and scenario.model.calls == 0
    reused = paired_device.call("session", "create", "--host", scenario.host, "--session-id", session)["lifecycle_receipt"]
    assert reused["session_id"] == session
    assert any(item["session_id"] == session for item in paired_device.sessions(scenario.host))
    scenario.model.plan()
    assert paired_device.send_confirmed(session, "synthetic fixture", delivery="start-if-idle")['status'] == 'succeeded'
    scenario.wait_idle(session)
    assert scenario.model.calls == 1


def test_native_remote_workspace_creation(scenario, paired_device):
    """An isolated CLI creates a native session attached to the requested workspace."""
    assert scenario.request("test-enable-create")["enabled"]
    workspace = scenario.request("workspace-id")["workspaceId"]
    created = paired_device.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]
    assert created["disposition"] == "READY"
    assert scenario.request("workspace-has-session", sessionId=created["session_id"])["attached"]
    assert scenario.model.calls == 0


def test_native_create_falls_back_from_started_and_archived_identity(scenario, paired_device):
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


def test_native_workspace_error_can_occur_after_session_persistence(scenario, paired_device):
    """Detect whether the same workspace error can arise inside preset setup after persistence."""
    result = scenario.request("workspace-error-after-persist", sessionId="fixture-workspace-race")
    assert result["persisted"] is True
    # A structured nested workspace error entered native but never proved which
    # session it created; the adapter reports facts without a claimed identity.
    assert result["identity"] is None
    assert scenario.model.calls == 0
