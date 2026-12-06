"""Native DSH integration scenarios for models."""

import json
import shutil

import pytest

from environment import Device, http, wait
from native_app_server import native_app_server

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_model_selection_adapter(scenario):
    """Observe model selection through the isolated native DSH controller and adapter."""
    session = scenario.create()
    catalog = scenario.request("model-catalog")
    assert catalog["groups"], "Native model provider catalog is empty"
    group = catalog["groups"][0]
    assert len(group["models"]) >= 2, "Native model catalog needs two distinct fixture routes"
    selection = {"provider": group["id"], "model": group["models"][0]["id"]}
    later = {"provider": group["id"], "model": group["models"][1]["id"]}
    scenario.native.close()
    scenario.start_native()
    assert not scenario.request("state", sessionId=session)["active"]
    before = scenario.request("model-read", sessionId=session)
    assert before["pending"] is None and before["last_used"] is None
    assert before["default_is_fallback"] is True
    assert not scenario.request("state", sessionId=session)["active"]
    receipt = scenario.request("model-select", sessionId=session, selection=selection)
    assert receipt["selected"]["provider"] == selection["provider"]
    assert receipt["selected"]["model"] == selection["model"]
    assert receipt["effect_scope"] == "session_and_source_default_attempt"
    assert receipt["default_persistence"] == "unconfirmed"
    observed = scenario.request("model-read", sessionId=session)
    assert observed["pending"]["model"] == selection["model"]
    scenario.request("model-select-local", sessionId=session, selection=later)
    assert scenario.request("model-read", sessionId=session)["pending"]["model"] == later["model"]
    assert receipt["selected"]["model"] == selection["model"]


def test_native_model_selection_running_and_queued(scenario):
    """When the native model is running with a queued message, selection delegates to DSH without cancelling the run or clearing its queue."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    selection = {"provider": group["id"], "model": group["models"][0]["id"]}
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15), "Native fixture model did not start"
    scenario.request("model-queue", sessionId=session)
    before = scenario.request("state", sessionId=session)
    assert before["running"] and before["queueKnown"] and before["queueCount"] >= 1
    receipt = scenario.request("model-select", sessionId=session, selection=selection)
    assert receipt["selected"]["model"] == selection["model"]
    after = scenario.request("state", sessionId=session)
    assert after["running"] and after["queueCount"] == before["queueCount"]
    assert not scenario.model.release.is_set()
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)


def test_native_model_selection_while_approval_waits(scenario, paired_device):
    """When a native approval is pending, selecting a model preserves the pending approval and does not authorize its protected effect."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    selection = {"provider": group["id"], "model": group["models"][0]["id"]}
    scenario.model.plan("tool")
    paired_device.send(session, "native model approval fixture", delivery="start-if-idle")
    wait(lambda: bool(paired_device.approvals(session)), process=scenario.native)
    approval = paired_device.approvals(session)[0]
    receipt = scenario.request("model-select", sessionId=session, selection=selection)
    assert receipt["selected"]["model"] == selection["model"]
    assert [item["approval_id"] for item in paired_device.approvals(session)] == [approval["approval_id"]]
    assert scenario.request("effects")["count"] == 0
    paired_device.resolve("reject", approval)
    scenario.wait_idle(session)
    assert scenario.request("effects")["count"] == 0


def test_native_model_selection_background_save_failure(scenario):
    """When isolated DSH default persistence fails, an accepted session selection remains accepted without retry or rollback."""
    session = scenario.create()
    catalog = scenario.request("model-catalog")
    group = catalog["groups"][0]
    alternative = next(model for model in group["models"] if model["id"] != catalog["default_selection"]["model"])
    selection = {"provider": group["id"], "model": alternative["id"]}
    result = scenario.request("model-select-save-fails", sessionId=session, selection=selection)
    assert result["attempts"] == 1
    assert result["receipt"]["selected"]["model"] == selection["model"]
    assert result["receipt"]["default_persistence"] == "unconfirmed"
    after = scenario.request("model-read", sessionId=session)
    assert after["next"]["model"] == selection["model"]
    assert after["default_selection"] == catalog["default_selection"]


def test_native_model_selection_while_user_question_waits(scenario):
    """When a real DSH user question is awaiting an answer, model selection leaves that question pending and unanswered."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    selection = {"provider": group["id"], "model": group["models"][0]["id"]}
    assert scenario.request("model-question-start", sessionId=session)["pending"]
    receipt = scenario.request("model-select", sessionId=session, selection=selection)
    assert receipt["selected"]["model"] == selection["model"]
    assert scenario.request("model-question-state")["state"] == "pending"
    scenario.request("model-question-answer")
    wait(lambda: scenario.request("model-question-state")["state"] == "answered", process=scenario.native)


def test_native_remote_model_catalog_only(scenario, paired_device):
    """A catalog-only native Host rejects remote reads and writes before invoking their source methods."""
    session = scenario.create()
    assert scenario.request("test-model-catalog-only")["enabled"]
    paired_device.sessions(scenario.host)
    catalog = paired_device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    for args in [("session", "model", "get", "--session", session),
                 ("session", "model", "set", "--session", session, "--provider", group["id"], "--model", group["models"][0]["id"])]:
        code, envelopes = paired_device.invoke(*args, success=False)
        assert code != 0 and envelopes[-1]["error"]["code"] == "unsupported_capability"
    assert scenario.request("test-model-catalog-only-counts") == {"read": 0, "select": 0}


def test_native_remote_model_catalog_provider_failure_is_redacted(scenario, paired_device):
    """A remote catalog preserves healthy native providers and hides an injected provider diagnostic."""
    assert scenario.request("test-enable-gx")["enabled"]
    assert scenario.request("test-model-provider-failure-arm")["armed"]
    code, envelopes = paired_device.invoke("session", "models", "--host", scenario.host, success=False)
    assert code == 0
    catalog = envelopes[-1]["data"]
    assert any(group["models"] for group in catalog["groups"])
    assert catalog["complete"] is False
    assert catalog["failures"] == [{"id": "fixture-bad-provider", "name": "Fixture failure", "code": "unavailable"}]
    assert "fixture-provider-private-diagnostic" not in json.dumps(envelopes)


def test_native_remote_model_revoked_device_cannot_reach_source(scenario, paired_device):
    """After revocation, remote model operations cannot reach the native source."""
    session = scenario.create()
    assert scenario.request("test-enable-gx")["enabled"]
    assert scenario.request("test-model-counts-enable")["enabled"]
    paired_device.sessions(scenario.host)
    catalog = paired_device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    before = scenario.request("test-model-counts")
    attempts = [("session", "models", "--host", scenario.host), ("session", "model", "get", "--session", session),
                ("session", "model", "set", "--session", session, "--provider", group["id"], "--model", group["models"][0]["id"])]
    stale_devices = []
    for index in range(len(attempts)):
        directory = scenario.directory / f"stale-native-model-{index}"
        directory.mkdir()
        stale = Device(directory)
        shutil.copytree(paired_device.instance_dir, stale.instance_dir)
        stale.identity = paired_device.identity
        stale_devices.append(stale)
    with scenario.fixture_bearer(paired_device) as bearer:
        paired_device.revoke()
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)
    for stale, args in zip(stale_devices, attempts, strict=True):
        code, _ = stale.invoke(*args, success=False)
        assert code != 0
    assert scenario.request("test-model-counts") == before


def test_native_remote_model_selection_preserves_open_question(scenario, paired_device):
    """A remote native model selection preserves a pending question without answering it."""
    session = scenario.create()
    assert scenario.request("test-enable-gx")["enabled"]
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    assert scenario.request("question-start-remote-fixture", sessionId=session)["started"]
    paired_device.sessions(scenario.host)
    before = paired_device.call("session", "question", "list", "--session", session)["batches"]
    assert len(before) == 1 and before[0]["phase"] == "QUESTION_OPEN"
    catalog = paired_device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    receipt = paired_device.call("session", "model", "set", "--session", session,
                                 "--provider", group["id"], "--model", group["models"][0]["id"])
    assert receipt["status"] == "succeeded"
    after = paired_device.call("session", "question", "list", "--session", session)["batches"]
    assert len(after) == 1
    assert (after[0]["batch_id"], after[0]["source_epoch"], after[0]["digest"], after[0]["phase"]) == (
        before[0]["batch_id"], before[0]["source_epoch"], before[0]["digest"], before[0]["phase"])
    answer = scenario.directory / "model-question-answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    batch = after[0]
    settled = paired_device.call("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
        "--phase", batch["phase"], "--input", str(answer))
    assert settled["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-result-remote-fixture", sessionId=session) == {"selected": "Yes", "pending": False}


def test_native_remote_model_selection_preserves_pending_approval(scenario, paired_device):
    """Remote native model selection leaves a running tool approval pending and unauthorized."""
    session = scenario.create()
    assert scenario.request("test-enable-gx")["enabled"]
    scenario.model.plan("tool")
    paired_device.send(session, "synthetic model approval fixture", delivery="start-if-idle")
    wait(lambda: bool(paired_device.approvals(session)), process=scenario.native)
    approval = paired_device.approvals(session)[0]
    before = scenario.request("state", sessionId=session)
    current = paired_device.call("session", "model", "get", "--session", session)["next"] or {}
    effective = (current.get("provider"), current.get("model"))
    catalog = paired_device.call("session", "models", "--host", scenario.host)
    provider, model = next(
        (group["id"], entry["id"])
        for group in catalog["groups"]
        for entry in group["models"]
        if (group["id"], entry["id"]) != effective
    )
    receipt = paired_device.call(
        "session", "model", "set", "--session", session, "--provider", provider, "--model", model
    )
    assert receipt["status"] == "succeeded"
    selected = receipt["model_selection"]["selected"]
    assert (selected["provider"], selected["model"]) == (provider, model)
    after = scenario.request("state", sessionId=session)
    assert after["pendingInputCount"] == before["pendingInputCount"]
    assert [item["approval_id"] for item in paired_device.approvals(session)] == [approval["approval_id"]]
    assert scenario.request("effects")["count"] == 0
    paired_device.resolve("reject", approval)
    scenario.wait_idle(session)
    assert scenario.request("effects")["count"] == 0


def test_native_remote_model_selection_preserves_gateway_pending_input(scenario, paired_device):
    """A native owner event stream holds a forwarded user question while remote model selection runs."""
    session = scenario.create()
    assert scenario.request("test-enable-gx")["enabled"]
    assert scenario.request("test-model-owner-open") == {"ready": True, "live": True}
    try:
        assert scenario.request("test-model-gateway-question-start", sessionId=session)["started"]
        wait(lambda: scenario.request("state", sessionId=session)["pendingInputCount"] > 0,
             timeout=15, process=scenario.native)
        before = scenario.request("state", sessionId=session)
        assert scenario.request("test-model-gateway-pending", sessionId=session)["events"] == ["user-questions/request"]
        catalog = paired_device.call("session", "models", "--host", scenario.host)
        group = next(group for group in catalog["groups"] if group["models"])
        receipt = paired_device.call("session", "model", "set", "--session", session,
                                     "--provider", group["id"], "--model", group["models"][0]["id"])
        assert receipt["status"] == "succeeded"
        after = scenario.request("state", sessionId=session)
        assert after["pendingInputCount"] == before["pendingInputCount"]
        assert scenario.request("test-model-gateway-pending", sessionId=session)["events"] == ["user-questions/request"]
        assert scenario.request("effects")["count"] == 0
    finally:
        scenario.request("test-model-owner-close")


def test_model_extra_native_explicit_effort(scenario):
    """When an advertised native reasoning effort is selected, the adapter preserves that exact effort in the receipt and projection."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    model = next(model for model in group["models"] if model["efforts"])
    selection = {"provider": group["id"], "model": model["id"], "effort": model["efforts"][0]["id"]}
    receipt = scenario.request("model-select", sessionId=session, selection=selection)
    assert receipt["selected"]["effort"] == selection["effort"]
    assert scenario.request("model-read", sessionId=session)["next"]["effort"] == selection["effort"]


def test_model_extra_native_concurrent_local_change(scenario):
    """When local and adapter selections race, each native receipt names its own choice and the later observation reflects a native outcome without rollback."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    assert len(group["models"]) >= 2
    first = {"provider": group["id"], "model": group["models"][0]["id"]}
    second = {"provider": group["id"], "model": group["models"][1]["id"]}
    result = scenario.request("model-select-concurrent", sessionId=session, selection=first, otherSelection=second)
    assert result["remote"]["selected"]["model"] == first["model"]
    assert result["local"]["selected"]["model"] == second["model"]
    observed = scenario.request("model-read", sessionId=session)
    assert observed["next"]["model"] in {first["model"], second["model"]}


def test_model_extra_native_catalog_provider_failure(scenario):
    """When one injected native model provider fails, healthy routes remain visible and its private error is replaced with a stable availability code."""
    catalog = scenario.request("model-catalog-provider-failure")
    assert catalog["groups"] and catalog["groups"][0]["models"]
    assert catalog["complete"] is False
    assert catalog["failures"] == [{"id": "fixture-bad-provider", "name": "Fixture failure", "code": "unavailable"}]
    assert "fixture-provider-private-diagnostic" not in str(catalog)


def test_model_extra_native_unavailable_route_and_invalid_effort(scenario):
    """When native model selection rejects an unavailable route or invalid effort, the adapter exposes a sanitized uncertain outcome and leaves the observed selection unchanged."""
    session = scenario.create()
    group = scenario.request("model-catalog")["groups"][0]
    model = group["models"][0]
    before = scenario.request("model-read", sessionId=session)
    selections = [
        {"provider": "fixture-unavailable", "model": "fixture-unavailable"},
        {"provider": group["id"], "model": model["id"], "effort": "fixture-invalid-effort"},
    ]
    for selection in selections:
        result = scenario.request("model-select-outcome", sessionId=session, selection=selection)
        assert result["accepted"] is False
        assert result["code"] in {"unavailable", "invalid_argument"}
        assert result["definitive"] is False
        assert scenario.request("model-read", sessionId=session)["next"] == before["next"]


def test_model_native_default_save_observed(scenario):
    """When isolated DSH persists a changed model default, the session receipt remains unconfirmed while native save completion changes the source default."""
    session = scenario.create()
    catalog = scenario.request("model-catalog")
    group = catalog["groups"][0]
    alternative = next(model for model in group["models"] if model["id"] != catalog["default_selection"]["model"])
    selection = {"provider": group["id"], "model": alternative["id"]}
    result = scenario.request("model-select-save-observe", sessionId=session, selection=selection)
    assert result["attempts"] == 1
    assert result["receipt"]["default_persistence"] == "unconfirmed"
    assert result["persisted"]["provider"] == selection["provider"]
    assert result["persisted"]["model"] == selection["model"]
    assert scenario.request("model-read", sessionId=session)["next"]["model"] == selection["model"]


def first_native_model(request):
    group = request("model.list")["groups"][0]
    return {"provider": group["id"], "model": group["models"][0]["id"]}


def test_model_native_selection_does_not_prompt(native_app_server, tmp_path):
    """When selecting an idle native session model, the App Server does not start an assistant model request."""
    start, _, request, model = native_app_server
    with start():
        session = request("session.create", cwd=str(tmp_path))["session_id"]
        selection = first_native_model(request)
        before = model.calls
        receipt = request("model.select", session_id=session, **selection)
        assert receipt["selected"]["model"] == selection["model"]
        assert model.calls == before
        assert not request("session.state", session_id=session)["state"]["running"]


def test_model_native_cold_unknown_queue_selection(native_app_server, tmp_path):
    """When native cold session state has no live inbox observation, model selection delegates to DSH and returns its acceptance."""
    start, _, request, model = native_app_server
    with start():
        session = request("session.create", cwd=str(tmp_path))["session_id"]
        selection = first_native_model(request)
    with start():
        before = request("session.state", session_id=session)["state"]
        assert not before["active"] and before["queue"] is None
        calls = model.calls
        receipt = request("model.select", session_id=session, **selection)
        assert receipt["selected"]["model"] == selection["model"]
        assert model.calls == calls
