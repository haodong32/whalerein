"""Native lifecycle outcome contract for session creation and fork."""

import json

import pytest

from native_creation_helpers import arm_creation_fault, arm_fork_probe, native_workspace

pytestmark = pytest.mark.__getattr__("native-dsh")


def receipt_of(envelope):
    return envelope["data"]["lifecycle_receipt"]


def test_native_lifecycle_create_ready_reports_operation_contract(rust_scenario, rust_paired_device):
    """A successful native create returns READY with identity and a coarse phase."""
    scenario, paired_device = rust_scenario, rust_paired_device
    created = paired_device.call("session", "create", "--host", scenario.host)
    receipt = created["lifecycle_receipt"]
    assert receipt["operation"] == "create"
    assert receipt["disposition"] == "READY"
    assert receipt["session_id"] and receipt["phase"] == "COMPLETE"
    assert receipt["operation_id"]
    assert not receipt.get("warning_code")
    assert any(item["session_id"] == receipt["session_id"] for item in paired_device.sessions(scenario.host))
    assert scenario.only_native_session()
    assert scenario.model.calls == 0


@pytest.mark.source_create_counter
def test_native_lifecycle_missing_workspace_fails_before_native_call(rust_scenario, rust_paired_device):
    """A missing workspace is a definitive PREFLIGHT failure with no created identity."""
    scenario, paired_device = rust_scenario, rust_paired_device
    before = len(paired_device.sessions(scenario.host))
    exit_code, envelopes = paired_device.invoke(
        "session", "create", "--host", scenario.host, "--workspace", "fixture-no-such-workspace", success=False
    )
    assert exit_code == 3
    receipt = receipt_of(envelopes[-1])
    assert receipt["disposition"] == "FAILED"
    assert receipt["reason_code"] == "WORKSPACE_NOT_FOUND"
    assert receipt["phase"] == "PREFLIGHT"
    assert receipt.get("retryable") is True
    assert receipt.get("session_id", "") == ""
    assert len(paired_device.sessions(scenario.host)) == before
    assert "fixture-no-such-workspace" not in json.dumps(receipt)
    assert scenario.native_sessions() == []
    assert scenario.source_create_calls() == scenario.model.calls == 0


@pytest.mark.source_create_counter
def test_native_lifecycle_missing_preset_fails_before_native_call(rust_scenario, rust_paired_device):
    """A missing preset is a definitive PREFLIGHT failure with no created identity."""
    scenario, paired_device = rust_scenario, rust_paired_device
    before = len(paired_device.sessions(scenario.host))
    exit_code, envelopes = paired_device.invoke(
        "session", "create", "--host", scenario.host, "--preset", "fixture-nonexistent-preset", success=False
    )
    assert exit_code == 3
    receipt = receipt_of(envelopes[-1])
    assert receipt["disposition"] == "FAILED"
    assert receipt["reason_code"] == "PRESET_NOT_FOUND"
    assert receipt["phase"] == "PREFLIGHT" and receipt["retryable"] is True
    assert receipt.get("session_id", "") == ""
    assert len(paired_device.sessions(scenario.host)) == before
    assert "fixture-nonexistent-preset" not in json.dumps(receipt)
    assert scenario.native_sessions() == []
    assert scenario.source_create_calls() == scenario.model.calls == 0


@pytest.mark.source_creation_probe
def test_native_lifecycle_attach_failure_keeps_identity_with_warning(rust_scenario, rust_paired_device):
    """The actual native Session stays usable when workspace attachment fails after creation."""
    scenario, device = rust_scenario, rust_paired_device
    workspace = native_workspace(scenario)["workspaceId"]
    assert scenario.native_sessions() == []
    facts = arm_creation_fault(scenario, "attach")
    receipt = device.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]
    assert receipt["disposition"] == "READY_WITH_WARNING"
    assert receipt["warning_code"] == "workspace_attach_failed"
    assert receipt["session_id"] and receipt["phase"] == "ATTACH"
    assert not receipt.get("retryable")
    assert json.loads(facts.read_text()) == {"attachmentEntered": True}
    assert scenario.only_native_session()
    assert [item["session_id"] for item in device.sessions(scenario.host)] == [receipt["session_id"]]


def test_native_lifecycle_empty_fork_source_fails_before_native_call(
    rust_scenario, rust_paired_device, rust_session_id
):
    """The native empty-turn guard proves the fork failed without creating a child."""
    scenario, paired_device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    before = {item["session_id"] for item in paired_device.sessions(scenario.host)}
    exit_code, envelopes = paired_device.invoke("session", "fork", parent, success=False)
    assert exit_code == 8
    receipt = receipt_of(envelopes[-1])
    assert receipt["disposition"] == "FAILED"
    assert receipt["reason_code"] == "SOURCE_NO_COMPLETE_TURN"
    assert receipt["operation"] == "fork"
    assert receipt.get("session_id", "") == ""
    assert {item["session_id"] for item in paired_device.sessions(scenario.host)} == before
    assert scenario.only_native_session() == native_parent
    assert scenario.model.calls == 0


@pytest.mark.source_creation_probe
@pytest.mark.source_fork_probe
def test_native_lifecycle_fork_attach_failure_keeps_child_identity(rust_scenario, rust_paired_device):
    """A verified native attachment failure reports both public Session identities."""
    scenario, device = rust_scenario, rust_paired_device
    workspace = native_workspace(scenario)["workspaceId"]
    parent = device.call("session", "create", "--host", scenario.host, "--workspace", workspace)["lifecycle_receipt"]["session_id"]
    native_parent = scenario.only_native_session()
    device.send_confirmed(parent, "synthetic lifecycle turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    facts = arm_fork_probe(scenario, "attached-workspace")
    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    child = receipt["session_id"]
    assert receipt["disposition"] == "READY_WITH_WARNING"
    assert receipt["warning_code"] == "workspace_attach_failed"
    assert child and child != parent and receipt["parent_session_id"] == parent
    assert receipt["phase"] == "ATTACH"
    assert json.loads(facts.read_text()) == {"entered": True, "attachFailed": True}
    assert {item["session_id"] for item in device.sessions(scenario.host)} == {parent, child}
    assert len(scenario.native_sessions()) == 2
