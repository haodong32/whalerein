"""QMQ model lifecycle: no-op reselection, session isolation, observed model and retry guidance."""

import json

import pytest

pytestmark = pytest.mark.chain


def _alternative(device, host):
    catalog = device.call("session", "models", "--host", host)
    fallback = catalog["default_selection"]
    assert fallback
    return next(
        (group["id"], model["id"])
        for group in catalog["groups"]
        for model in group["models"]
        if (group["id"], model["id"]) != (fallback["provider"], fallback["model"])
    )


def _count(scenario, event):
    facts = scenario.directory / "source" / "model-facts"
    return sum(json.loads(line)["event"] == event for line in facts.read_text().splitlines())


@pytest.mark.source_model_probe("counts")
@pytest.mark.description("Re-selecting the effective next model sends no second indistinguishable command.")
def test_model_reselection_is_a_noop(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    provider, model = _alternative(device, scenario.host)
    before = _count(scenario, "select-model")
    args = ("session", "model", "set", session, "--provider", provider, "--model", model)
    first = device.call(*args)
    selected = first["model_selection"]["selected"]
    assert selected["model"] == model
    assert _count(scenario, "select-model") == before + 1
    effort = ["--effort", selected["effort"]] if selected.get("effort") else []
    second = device.call(*args, *effort)
    assert second["noop"] is True and second["selection"]["model"] == model
    assert device.call("operation", "list")["pending_commands"] == []
    assert _count(scenario, "select-model") == before + 1


@pytest.mark.source_model_probe("save-failure")
@pytest.mark.description("A per-session model does not overwrite another session when the source-default save fails.")
def test_model_selection_is_isolated_between_sessions(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, first = rust_scenario, rust_paired_device, rust_session_id
    second = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    assert first != second
    fallback = device.call("session", "model", "get", second)["default_selection"]
    provider, model = _alternative(device, scenario.host)
    result = device.call("session", "model", "set", first, "--provider", provider, "--model", model)
    assert result["model_selection"]["default_persistence"] == "unconfirmed"
    other = device.call("session", "model", "get", second)
    assert other["next"] is None and other["pending"] is None
    assert other["default_is_fallback"] is True
    assert other["default_selection"] == fallback
    own = device.call("session", "model", "get", first)
    assert own["next"]["model"] == model and own["default_is_fallback"] is False
    assert _count(scenario, "save-attempt") == 1


@pytest.mark.description("After model set the next turn reports the new model as observed, not only a receipt echo.")
def test_model_next_turn_observes_the_selected_model(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    provider, model = _alternative(device, scenario.host)
    device.call("session", "model", "set", session, "--provider", provider, "--model", model)
    scenario.model.plan()
    device.send_confirmed(session, "synthetic model turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native_id)
    scenario.wait_for_idle(native_id)
    observed = device.call("session", "model", "get", session)
    assert observed["last_used"]["model"] == model
    assert observed["pending"] is None
    assert observed["next"]["model"] == model


@pytest.mark.source_model_probe("counts")
@pytest.mark.description("Model get for an unknown session is not_found/exit 3 and reads no source model.")
def test_model_get_unknown_session_is_not_found(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device = rust_scenario, rust_paired_device
    missing = "f" * 32
    assert missing != rust_session_id
    before = _count(scenario, "read-model")
    code, values = device.invoke("session", "model", "get", missing, success=False)
    assert code == 3 and values[-1]["error"]["code"] == "not_found"
    assert values[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": missing}}
    assert "empty" not in values[-1]["error"]["message"].lower()
    assert _count(scenario, "read-model") == before


@pytest.mark.source_model_probe("provider-failure")
@pytest.mark.description("An incomplete catalog explains a rejected provider and whether retrying is safe.")
def test_model_incomplete_catalog_set_failure_explains_retry(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    catalog = device.call("session", "models", "--host", scenario.host)
    assert catalog["complete"] is False
    assert catalog["failures"] == [
        {"id": "fixture-bad-provider", "name": "Fixture failure", "code": "unavailable"}
    ]
    code, values = device.invoke(
        "session", "model", "set", session, "--provider", "fixture-bad-provider",
        "--model", "fixture-model", success=False,
    )
    message = values[-1]["error"]["message"]
    assert code == 2 and values[-1]["error"]["code"] == "invalid_argument"
    assert "no change was made" in message
    assert "retry only after" in message
    assert "whalerein session models" in message
    assert device.call("session", "model", "get", session)["next"] is None
    provider, model = _alternative(device, scenario.host)
    outcome = device.call("session", "model", "set", session, "--provider", provider, "--model", model)
    assert outcome["model_selection"]["default_persistence"] == "unconfirmed"
