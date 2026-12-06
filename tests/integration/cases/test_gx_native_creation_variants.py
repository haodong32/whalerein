"""GX-01 native creation placement and identity variants through explicit answering."""

from pathlib import Path

import pytest

from environment import wait
from native_creation_helpers import native_creation_facts, native_workspace, public_session_ids
from native_question_helpers import question_tool_result
from test_gx_workflows import answer, select_model

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_creation_probe
@pytest.mark.source_question_probe
@pytest.mark.parametrize("placement", [
    pytest.param("cwd", marks=pytest.mark.description("A remote explicit directory participates in model, queue, wait and open-answer flow.")),
    pytest.param("workspace", marks=pytest.mark.description("A remote workspace and preset participate in model, queue, wait and open-answer flow.")),
    pytest.param("reuse", marks=pytest.mark.description("A reused blank identity participates in model, queue, wait and open-answer flow.")),
])
def test_gx01_native_creation_placement_open_workflow(placement, rust_scenario, rust_paired_device):
    """Carry an actual native session identity through all enabled GX-01 open-answer stages."""
    scenario, device = rust_scenario, rust_paired_device
    args = ["session", "create", "--host", scenario.host]
    previous = None
    if placement == "cwd":
        directory = scenario.directory / "gx-explicit-directory"
        assert not directory.exists()
        args += ["--cwd", str(directory)]
    elif placement == "workspace":
        source = native_workspace(scenario)
        args += ["--workspace", source["workspaceId"], "--preset", source["presetId"]]
    else:
        previous = device.call(*args)["lifecycle_receipt"]["session_id"]
        prior_native = scenario.only_native_session()
        args += ["--session-id", previous]
    created = device.call(*args)["lifecycle_receipt"]
    session = created["session_id"]
    native = scenario.only_native_session()
    assert created["disposition"] == "READY" and session
    if previous is not None:
        assert session == previous and native == prior_native
    if placement == "cwd":
        row, = scenario.native_sessions()
        assert directory.is_dir() and Path(row["cwd"]).resolve() == directory.resolve()
    if placement == "workspace":
        facts, = native_creation_facts(scenario)
        assert facts["sessionId"] == native and facts["attached"] and facts["presetId"] == source["presetId"]
    assert session in public_session_ids(device, scenario)

    select_model(device, scenario.host, session)
    scenario.model.plan()
    sent = device.send_confirmed(session, "synthetic gx variant", delivery="enqueue-after-run")
    assert sent["status"] == "succeeded" and sent["delivery_id"]
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)

    scenario.model.plan("question-held", hold=True)
    try:
        device.send_confirmed(session, "synthetic open question", delivery="enqueue-after-run")
        wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=15)
        observed = device.call("session", "wait", session, "--timeout", "3")
        assert observed["reason"] == "input_required" and "question" in observed["state"]["pending_input"]
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_OPEN" and batch["answerable"]
        receipt = answer(device, scenario.directory, session, batch)
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"
