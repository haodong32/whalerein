"""Native DSH integration scenarios for models."""

import json
import shutil
from concurrent.futures import ThreadPoolExecutor
from subprocess import CalledProcessError

import pytest

from environment import Device, http, wait
from native_app_server import native_app_server
from native_question_helpers import guarded_answer_args, question_tool_result, start_tool_question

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


def test_native_model_selection_running_and_queued(rust_scenario, rust_paired_device, rust_session_id):
    """When the native model is running with a queued message, selection leaves the run and queue intact."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    selection = first_native_model(scenario.request)
    scenario.model.plan(hold=True)
    try:
        rust_paired_device.send_confirmed(rust_session_id, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15), "Native fixture model did not start"
        queued = scenario.request("session.send", session_id=session, mode="queue", content="synthetic queued turn")
        assert queued["outcome"] == "accepted"

        def state():
            return scenario.request("session.state", session_id=session)["state"]

        wait(lambda: bool(state().get("queue")), timeout=10)
        before = state()
        assert before["running"] and len(before["queue"]) == 1
        receipt = scenario.request("model.select", session_id=session, **selection)
        assert receipt["selected"]["model"] == selection["model"]
        after = state()
        assert after["running"] and after["queue"] == before["queue"]
        assert not scenario.model.release.is_set()
    finally:
        scenario.model.release.set()
    assert len(scenario.wait_for_assistant(session, count=2)) == 2
    scenario.wait_for_idle(session)


@pytest.mark.source_approval_probe
def test_native_model_selection_while_approval_waits(rust_scenario, rust_paired_device, rust_session_id):
    """When a native approval is pending, selection leaves its guard and protected effect untouched."""
    scenario, device = rust_scenario, rust_paired_device
    session = scenario.only_native_session()
    approval = scenario.start_approval(device, rust_session_id)
    selection = first_native_model(scenario.request)
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["selected"]["model"] == selection["model"]
    assert device.approvals(rust_session_id) == [approval]
    assert scenario.approval_facts() == []
    device.resolve("reject", approval)
    scenario.wait_for_idle(session)
    assert scenario.approval_facts() == [{"decision": "rejected", "effect": False}]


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


@pytest.mark.source_model_probe("save-failure")
def test_native_model_selection_background_save_failure(rust_scenario, rust_session_id):
    """A failed native default save leaves the accepted session selection intact."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    default = scenario.request("model.list")["default_selection"]
    selection = _alternative_native_model(scenario.request)
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["selected"]["model"] == selection["model"]
    assert receipt["default_persistence"] == "unconfirmed"
    observed = scenario.request("model.read", session_id=session)
    assert observed["next"]["model"] == selection["model"]
    assert observed["default_selection"] == default
    assert _model_facts(scenario) == [{"event": "save-attempt"}]


def test_native_model_selection_while_user_question_waits(
    rust_scenario, rust_paired_device, rust_session_id
):
    """When a real DSH user question is awaiting an answer, model selection leaves it pending."""
    scenario, device = rust_scenario, rust_paired_device
    session = scenario.only_native_session()
    scenario.model.plan("question-held")
    device.send_confirmed(rust_session_id, "synthetic question and model turn", delivery="start-if-idle")

    def questions():
        return scenario.request("question.list", session_id=session)["items"]

    wait(questions, timeout=20)
    question, = questions()
    assert question["state"] == "open"
    selection = first_native_model(scenario.request)
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["selected"]["model"] == selection["model"]
    assert questions() == [question]
    outcome = scenario.request(
        "question.answer", question_id=question["question_id"], guard=question["guard"],
        answer={"answers": [{"id": question["questions"][0]["id"], "selected": ["Yes"]}]},
    )
    assert outcome["outcome"] == "confirmed"
    scenario.wait_for_idle(session)
    assert questions() == []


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


@pytest.mark.source_model_probe("provider-failure")
def test_native_remote_model_catalog_provider_failure_is_redacted(rust_scenario, rust_paired_device):
    """A remote catalog preserves healthy providers and redacts a failed provider's diagnostic."""
    code, envelopes = rust_paired_device.invoke(
        "session", "models", "--host", rust_scenario.host, success=False,
    )
    assert code == 0
    catalog = envelopes[-1]["data"]
    assert any(group["models"] for group in catalog["groups"])
    assert catalog["complete"] is False
    assert catalog["failures"] == [{"id": "fixture-bad-provider", "name": "Fixture failure", "code": "unavailable"}]
    assert "fixture-provider-private-diagnostic" not in json.dumps(envelopes)


@pytest.mark.source_model_probe("counts")
def test_native_remote_model_revoked_device_cannot_reach_source(
    rust_scenario, rust_paired_device, rust_session_id
):
    """After revocation, remote model operations cannot reach the native source."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    catalog = device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    before = _model_facts(scenario)
    attempts = [
        ("session", "models", "--host", scenario.host),
        ("session", "model", "get", session),
        ("session", "model", "set", session, "--provider", group["id"], "--model", group["models"][0]["id"]),
    ]
    stale_devices = []
    for index in range(len(attempts)):
        stale = Device(scenario.directory / f"stale-native-model-{index}")
        shutil.copytree(device.instance_dir, stale.instance_dir)
        stale.identity = device.identity
        stale_devices.append(stale)
    with scenario.fixture_bearer(device) as bearer:
        device.revoke()
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)
    for stale, args in zip(stale_devices, attempts, strict=True):
        code, _ = stale.invoke(*args, success=False)
        assert code != 0
    assert _model_facts(scenario) == before


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_native_remote_model_selection_preserves_open_question(rust_scenario, rust_paired_device, rust_session_id):
    """A remote native model selection preserves a pending question without answering it."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        before = start_tool_question(scenario, device, session, native, "open")
        selection = _alternative_native_model(scenario.request)
        receipt = device.call(
            "session", "model", "set", session,
            "--provider", selection["provider"], "--model", selection["model"],
        )
        assert receipt["status"] == "succeeded"
        assert receipt["model_selection"]["selected"]["model"] == selection["model"]
        after, = device.call("session", "question", "list", session)["batches"]
        for field in ("batch_id", "source_epoch", "digest", "version", "phase"):
            assert after[field] == before[field]
        assert after["answerable"]
        answer = scenario.directory / "model-question-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}), encoding="utf-8")
        settled = device.call(*guarded_answer_args(session, after, answer))
        assert settled["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.source_approval_probe
def test_native_remote_model_selection_preserves_pending_approval(
    rust_scenario, rust_paired_device, rust_session_id
):
    """Remote native model selection leaves the running tool approval pending."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)

    def state():
        return scenario.request("session.state", session_id=native_id)["state"]

    before = state()
    assert before["running"]
    current = device.call("session", "model", "get", session)["next"] or {}
    catalog = device.call("session", "models", "--host", scenario.host)
    provider, model = next(
        (group["id"], entry["id"])
        for group in catalog["groups"]
        for entry in group["models"]
        if (group["id"], entry["id"]) != (current.get("provider"), current.get("model"))
    )
    receipt = device.call(
        "session", "model", "set", session, "--provider", provider, "--model", model
    )
    assert receipt["status"] == "succeeded"
    selection = receipt["model_selection"]
    assert (selection["selected"]["provider"], selection["selected"]["model"]) == (provider, model)
    assert selection["default_persistence"] == "unconfirmed"
    after = state()
    assert after["running"]
    assert len(after.get("pendingInput") or []) == len(before.get("pendingInput") or [])
    assert device.approvals(session) == [approval]
    assert scenario.approval_facts() == []
    device.resolve("reject", approval)
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "rejected", "effect": False}]


@pytest.mark.source_question_probe
def test_native_remote_model_selection_preserves_gateway_pending_input(rust_scenario, rust_paired_device, rust_session_id):
    """Remote model selection leaves a question with its original native provider."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        facts = scenario.start_question(device, session, None)
        original, = scenario.request("question.list", session_id=native)["items"]
        remote, = device.call("session", "question", "list", session)["batches"]
        assert original["state"] == "open" and remote["phase"] == "QUESTION_OPEN"

        selection = _alternative_native_model(scenario.request)
        receipt = device.call(
            "session", "model", "set", session,
            "--provider", selection["provider"], "--model", selection["model"],
        )
        assert receipt["status"] == "succeeded"
        selected = receipt["model_selection"]["selected"]
        assert {field: selected[field] for field in selection} == selection
        native_model = scenario.request("model.read", session_id=native)["next"]
        assert {field: native_model[field] for field in selection} == selection
        assert scenario.request("question.list", session_id=native)["items"] == [original]
        assert device.call("session", "question", "list", session)["batches"] == [remote]
        assert not facts.exists()
        assert not facts.with_suffix(".answer-calls").exists()

        answer = scenario.directory / "model-selection-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": remote["questions"][0]["id"], "selected": ["Deny"]}]}))
        settled = device.call(*guarded_answer_args(session, remote, answer))["question_receipt"]
        assert settled["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"selected": "Deny", "localCalls": 1, "localAborted": 1, "nativeClaims": 0}
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()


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


def test_model_extra_native_concurrent_local_change(rust_scenario, rust_session_id):
    """Concurrent local App Server clients each receive their own selection receipt."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    group, *_ = scenario.request("model.list")["groups"]
    first, second, *_ = group["models"]
    choices = [first["id"], second["id"]]

    def select(model):
        return scenario.request("model.select", session_id=session, provider=group["id"], model=model)

    with ThreadPoolExecutor(max_workers=2) as executor:
        receipts = list(executor.map(select, choices))
    assert [result["selected"]["model"] for result in receipts] == choices
    assert scenario.request("model.read", session_id=session)["next"]["model"] in choices


@pytest.mark.source_model_probe("provider-failure")
def test_model_extra_native_catalog_provider_failure(rust_scenario):
    """The App Server conveys partial catalog availability using public provider facts."""
    catalog = rust_scenario.request("model.list")
    assert any(group["models"] for group in catalog["groups"])
    assert catalog["complete"] is False
    assert catalog["failures"] == [{"id": "fixture-bad-provider", "name": "Fixture failure", "code": "unavailable"}]
    assert "fixture-provider-private-diagnostic" not in json.dumps(catalog)


def test_model_extra_native_unavailable_route_and_invalid_effort(rust_scenario, rust_session_id):
    """An unavailable route or invalid effort leaves the previous native selection intact."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    before = scenario.request("model.read", session_id=session)
    selections = [
        {"provider": "fixture-unavailable", "model": "fixture-unavailable"},
        {**first_native_model(scenario.request), "effort": "fixture-invalid-effort"},
    ]
    for selection in selections:
        with pytest.raises(CalledProcessError) as failure:
            scenario.request("model.select", session_id=session, **selection)
        assert any(f"probe failed: {code} " in failure.value.stderr for code in (-32012, -32602))
        assert scenario.request("model.read", session_id=session)["next"] == before["next"]
        assert scenario.model.calls == 0


@pytest.mark.source_model_probe("save-observe")
def test_model_native_default_save_observed(rust_scenario, rust_session_id):
    """An unconfirmed selection receipt can precede a proven native default save."""
    scenario = rust_scenario
    session = scenario.only_native_session()
    selection = _alternative_native_model(scenario.request)
    receipt = scenario.request("model.select", session_id=session, **selection)
    assert receipt["default_persistence"] == "unconfirmed"
    wait(lambda: len(_model_facts(scenario)) >= 2, timeout=10)
    assert _model_facts(scenario) == [
        {"event": "save-attempt"},
        {"event": "save-complete", **selection},
    ]
    observed = scenario.request("model.read", session_id=session)
    assert observed["next"]["model"] == selection["model"]
    assert observed["default_selection"]["model"] == selection["model"]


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
