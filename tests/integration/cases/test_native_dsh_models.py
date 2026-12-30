"""Native DSH integration scenarios for models."""


import pytest


pytestmark = pytest.mark.__getattr__("native-dsh")


def _efforts(model):
    """Advertised reasoning efforts in either RFC v1 or native catalog spelling."""
    efforts = model.get("efforts")
    if efforts is None:
        efforts = (model.get("reasoning") or {}).get("efforts")
    return [effort if isinstance(effort, str) else effort["id"] for effort in efforts or ()]


def test_model_extra_native_explicit_effort(rust_scenario, rust_session_id):
    """An advertised native effort appears in both the selection receipt and the projection."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    group, *_ = scenario.request("model.list")["groups"]
    model = next(model for model in group["models"] if _efforts(model))
    selection = {
        "provider": group["id"],
        "model": model["id"],
        "effort": _efforts(model)[0],
    }
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["selected"]["effort"] == selection["effort"]
    assert scenario.request("model.read", session_id=session)["next"]["effort"] == selection["effort"]
