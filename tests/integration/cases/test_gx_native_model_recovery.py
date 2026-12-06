"""GX-04 native model selection recovery across result faults."""

import json

import pytest
from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("fault", [
    pytest.param("journal", marks=pytest.mark.description("A native model selection with failed journal remains unknown without another selection.")),
    pytest.param("notification", marks=pytest.mark.description("A native model selection with lost notification recovers the original receipt without another selection.")),
])
def test_gx04_native_model_recovery_without_replay(fault, rust_scenario, rust_paired_device, rust_session_id):
    """A native model selection preserves its uncertain or confirmed result across restart without replay."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    catalog = device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if len(group["models"]) >= 2)
    first, second = group["models"][:2]
    selections = source_operation_count(scenario, "select-model")
    with fault_command_result(scenario, fault, "set_model"):
        code, envelopes = device.invoke(
            "session", "model", "set", session, "--provider", group["id"], "--model", first["id"], success=False,
        )
    assert source_operation_count(scenario, "select-model") == selections + 1
    assert scenario.request("model.read", session_id=native)["next"]["model"] == first["id"]
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        pending, = device.call("operation", "list")["pending_commands"]
        request = pending["request_id"]
    else:
        assert code == 0
        submitted = envelopes[-1]["data"]
        receipt = submitted["model_selection"]
        assert receipt["selected"]["model"] == first["id"]
        assert receipt["default_persistence"] == "unconfirmed"
        request = submitted["request_id"]
        forget_command_receipt(device, request)

    scenario.restart_source()
    assert source_operation_count(scenario, "select-model") == selections + 1
    if fault == "notification":
        scenario.request("model.select", session_id=native, provider=group["id"], model=second["id"])
        assert scenario.request("model.read", session_id=native)["next"]["model"] == second["id"]
    count = source_operation_count(scenario, "select-model")
    code, envelopes = device.invoke("operation", "recover", request, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        assert code == 0 and envelopes[-1]["data"]["model_selection"] == receipt
        assert scenario.request("model.read", session_id=native)["next"]["model"] == second["id"]
    assert source_operation_count(scenario, "select-model") == count


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.source_model_probe("save-failure")
def test_native_model_failed_default_save_is_not_retried_after_restart(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """A failed native default save is attempted once despite command replay and Host restart."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    default = scenario.request("model.list")["default_selection"]
    catalog = device.call("session", "models", "--host", scenario.host)
    provider, model = next(
        (group["id"], entry["id"])
        for group in catalog["groups"]
        for entry in group["models"]
        if (group["id"], entry["id"]) != (default["provider"], default["model"])
    )
    facts = scenario.directory / "source" / "model-facts"

    def save_facts():
        return [json.loads(line) for line in facts.read_text(encoding="utf-8").splitlines()]

    before = source_operation_count(scenario, "select-model")
    receipt = device.call("session", "model", "set", session, "--provider", provider, "--model", model)
    assert receipt["status"] == "succeeded"
    assert receipt["model_selection"]["default_persistence"] == "unconfirmed"
    wait(lambda: save_facts() == [{"event": "save-attempt"}], timeout=10)
    selected = scenario.request("model.read", session_id=native)
    assert selected["next"]["model"] == model
    assert selected["default_selection"] == default
    assert source_operation_count(scenario, "select-model") == before + 1

    scenario.restart_source()
    command = receipt["command_id"]
    status, replay = scenario.delivery_replay.replay(command)
    assert status in (200, 202) and replay["commandId"] == command
    forget_command_receipt(device, receipt["request_id"])
    recovered = device.call("operation", "recover", receipt["request_id"])
    assert recovered["model_selection"] == receipt["model_selection"]
    assert source_operation_count(scenario, "select-model") == before + 1
    assert save_facts() == []
    assert scenario.request("model.read", session_id=native)["default_selection"] == default
