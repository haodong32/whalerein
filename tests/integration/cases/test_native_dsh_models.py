"""Native DSH integration scenarios for models."""

import json

import pytest


pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_model_selection_adapter(rust_scenario, rust_paired_device, rust_session_id):
    """Read a cold model selection passively and verify the consequences of two selections."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    group, *_ = scenario.request("model.list")["groups"]
    first, second, *_ = group["models"]
    scenario.restart_source()
    assert not scenario.request("session.state", session_id=session)["state"]["active"]
    before = scenario.request("model.read", session_id=session)
    assert before["pending"] is None and before["last_used"] is None
    assert before["default_is_fallback"] is True
    remote = rust_paired_device.call("session", "model", "get", rust_session_id)
    assert remote["pending"] is None and remote["last_used"] is None
    assert remote["default_is_fallback"] is True
    assert remote["default_selection"]["model"] == before["default_selection"]["model"]
    assert not scenario.request("session.state", session_id=session)["state"]["active"]

    receipt = scenario.request("model.select", session_id=session, provider=group["id"], model=first["id"])
    assert receipt["selected"]["provider"] == group["id"]
    assert receipt["selected"]["model"] == first["id"]
    assert receipt["effect_scope"] == "session_and_source_default_attempt"
    assert receipt["default_persistence"] == "unconfirmed"
    assert scenario.request("model.read", session_id=session)["pending"]["model"] == first["id"]
    later = scenario.request("model.select", session_id=session, provider=group["id"], model=second["id"])
    assert later["selected"]["model"] == second["id"]
    assert scenario.request("model.read", session_id=session)["pending"]["model"] == second["id"]
    remote = rust_paired_device.call("session", "model", "get", rust_session_id)
    assert remote["pending"]["model"] == second["id"] and remote["last_used"] is None
    assert receipt["selected"]["model"] == first["id"]


def _alternative_native_model(request):
    catalog = request("model.list")
    default = catalog["default_selection"]
    assert default
    return next(
        {"provider": group["id"], "model": model["id"]}
        for group in catalog["groups"]
        for model in group["models"]
        if (group["id"], model["id"]) != (default["provider"], default["model"])
    )


def _model_facts(scenario):
    path = scenario.directory / "source" / "model-facts"
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


@pytest.mark.source_model_probe("catalog-only")
def test_native_remote_model_catalog_only(rust_scenario, rust_paired_device, rust_session_id):
    """A catalog-only native Host refuses model reads and writes at capability admission."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    catalog = device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    for args in [
        ("session", "model", "get", session),
        ("session", "model", "set", session, "--provider", group["id"], "--model", group["models"][0]["id"]),
    ]:
        code, envelopes = device.invoke(*args, success=False)
        assert code != 0 and envelopes[-1]["error"]["code"] == "unsupported_capability"
    assert _model_facts(scenario) == []
    assert scenario.model.calls == 0


def test_model_extra_native_explicit_effort(rust_scenario, rust_session_id):
    """An advertised native effort appears in both the selection receipt and the projection."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    group, *_ = scenario.request("model.list")["groups"]
    model = next(model for model in group["models"] if model.get("reasoning", {}).get("efforts"))
    selection = {
        "provider": group["id"],
        "model": model["id"],
        "effort": model["reasoning"]["efforts"][0]["id"],
    }
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["selected"]["effort"] == selection["effort"]
    assert scenario.request("model.read", session_id=session)["next"]["effort"] == selection["effort"]


def first_native_model(request):
    group = request("model.list")["groups"][0]
    return {"provider": group["id"], "model": group["models"][0]["id"]}

