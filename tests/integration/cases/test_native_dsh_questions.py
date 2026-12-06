"""Native DSH integration scenarios for questions."""

from pathlib import Path
import json
import signal
import subprocess
import time

import pytest

from environment import ROOT, wait

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_question_root_probe(scenario):
    """A live root delegates to its scoped native provider and a stale caller cannot answer."""
    session = scenario.create()
    result = scenario.request("question-root-probe", sessionId=session)
    assert result == {"observed": 1, "answered": True, "absentContinued": False, "stale": "CALLER_NOT_LIVE",
                      "openEnabled": True, "claimed": 0}


def test_native_question_owned_child_probe(scenario):
    """A live Agent owned by another Agent is delegated and cannot be remotely claimed."""
    session = scenario.create()
    result = scenario.request("question-owned-child-probe", sessionId=session)
    assert result == {"owned": True, "isRoot": False, "code": "DELEGATED_CALLER", "result": "delegated", "active": 0,
                      "readCode": "unsupported_capability"}


def test_native_question_resumed_root_probe(scenario):
    """A session with child lineage resumed as a runtime root may ask a question."""
    session = scenario.create()
    result = scenario.request("question-resumed-root-probe", sessionId=session)
    assert result == {"isRoot": True, "hasParent": True, "answered": True, "answerable": 1}


def test_native_question_replaced_root_guard_probe(scenario):
    """Real native root replacement changes the guard for an isolated synthetic projection."""
    result = scenario.request("question-replaced-root-guard-probe")
    assert result == {"differentAgent": True, "stableRead": True, "changedGuard": True,
                      "continuedCode": "conflict", "openCode": "conflict", "newAnswerable": True}


def test_native_question_remote_open(scenario, paired_device):
    """A test-gated real DSH open question accepts an explicit encrypted CLI answer once."""
    session = scenario.create()
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    assert scenario.request("question-start-remote-fixture", sessionId=session)["started"]
    batches = paired_device.call("session", "question", "list", "--session", session)["batches"]
    assert len(batches) == 1 and batches[0]["answerable"] and batches[0]["phase"] == "QUESTION_OPEN"
    batch = batches[0]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    receipt = paired_device.call("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
        "--phase", batch["phase"], "--input", str(answer), "--command-id", "native-open-fixture")
    assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-result-remote-fixture", sessionId=session) == {"selected": "Yes", "pending": False}


def test_native_question_reconnect_keeps_live_handle(scenario, paired_device):
    """A new authenticated device channel sees the same still-live native question and may answer it."""
    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    first = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    second = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    assert (first["batch_id"], first["source_epoch"], first["digest"]) == (second["batch_id"], second["source_epoch"], second["digest"])
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    receipt = paired_device.call("session", "question", "answer", "--session", session, "--batch", second["batch_id"], "--epoch", second["source_epoch"],
        "--version", str(second["version"]), "--digest", second["digest"], "--phase", second["phase"], "--input", str(answer))
    assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-result-remote-fixture", sessionId=session)["selected"] == "Yes"


def test_native_question_restart_does_not_recreate_handle(scenario, paired_device):
    """After the native source restarts, a vanished open Promise is not reconstructed from cached content."""
    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    scenario.native.close()
    scenario.start_native()
    scenario.request("question-enable-remote-fixture")
    assert paired_device.call("session", "question", "list", "--session", session)["batches"] == []
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    code, result = paired_device.invoke("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
        "--phase", batch["phase"], "--input", str(answer), success=False)
    assert code != 0 and result[-1]["error"]["code"] == "conflict"


def test_native_question_adapter_reload_does_not_recreate_handle(scenario, paired_device):
    """Reloading the adapter cannot turn an earlier native Promise into a newly answerable handle."""
    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    assert scenario.request("question-reload-adapter-fixture")["reloaded"]
    assert paired_device.call("session", "question", "list", "--session", session)["batches"] == []
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    code, result = paired_device.invoke("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
        "--phase", batch["phase"], "--input", str(answer), success=False)
    assert code != 0 and result[-1]["error"]["code"] == "conflict"


def test_native_question_remote_cancel_releases_claim(scenario, paired_device):
    """CLI cancellation releases a held actual DSH wait claim without answering or hiding the live question."""
    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    scenario.request("question-hold-native-claim")
    command_id = "native-open-cancel-fixture"
    process = subprocess.Popen(paired_device.args("session", 'question', 'answer', "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer), "--command-id", command_id), cwd=ROOT, env=paired_device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 1, timeout=15, process=scenario.native)
        process.send_signal(signal.SIGINT)
        output, _ = process.communicate(timeout=30)
        result = json.loads(output.strip())
        assert process.returncode == 7 and result["error"]["code"] == "unknown"
        assert command_id in result["error"]["message"]
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 0, timeout=5, process=scenario.native)
        assert scenario.request("question-restore-native-claim")["restored"]
        current = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
        assert current["batch_id"] == batch["batch_id"]
        receipt = paired_device.call("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
            "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
            "--phase", batch["phase"], "--input", str(answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert scenario.request("question-result-remote-fixture", sessionId=session)["selected"] == "Yes"
    finally:
        if process.poll() is None:
            process.kill(); process.communicate(timeout=5)


def test_native_question_cancel_scopes_cancellation_to_the_owner(scenario, paired_device):
    """A foreign device cannot cancel a held answer, and the owner's next command releases its own claim without settling."""
    from environment import Device, http

    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    second = Device(scenario.directory / "cancel-second-device")
    invitation = scenario.create_invitation()
    second.pair(invitation["pairingUri"])
    assert second.identity["device_id"] != paired_device.identity["device_id"]
    assert second.call("host", "list")["hosts"]
    scenario.request("question-hold-native-claim")
    command_id = "native-cancel-command-fixture"
    process = subprocess.Popen(paired_device.args("session", 'question', 'answer', "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer), "--command-id", command_id), cwd=ROOT, env=paired_device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 1, timeout=15, process=scenario.native)
        assert second.call("session", "question", "cancel", "--session", session, "--command", command_id)["cancellation_requested"] is False
        assert scenario.request("question-native-claim-status")["held"] == 1
        assert paired_device.call("session", "question", "cancel", "--session", session, "--command", command_id)["cancellation_requested"] is True
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 0, timeout=15, process=scenario.native)
        output, _ = process.communicate(timeout=30)
        # The exact failure code depends on how the source surfaces the abort;
        # what must hold is that the cancelled answer never settled the question.
        assert process.returncode != 0 and "QUESTION_SETTLED" not in output
        assert paired_device.call("session", "question", "cancel", "--session", session, "--command", command_id)["cancellation_requested"] is False
        assert scenario.request("question-restore-native-claim")["restored"]
        current = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
        assert current["batch_id"] == batch["batch_id"]
        receipt = paired_device.call("session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
            "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"],
            "--phase", batch["phase"], "--input", str(answer), "--command-id", "native-cancel-after")
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert scenario.request("question-result-remote-fixture", sessionId=session)["selected"] == "Yes"
    finally:
        if process.poll() is None:
            process.kill(); process.communicate(timeout=5)


def test_native_question_abrupt_client_exit_releases_by_request_expiry(scenario, paired_device):
    """A killed client leaves no answer; an unobservable disconnect releases its claim by the existing request deadline."""
    session = scenario.create()
    scenario.request("question-enable-remote-fixture")
    scenario.request("question-start-remote-fixture", sessionId=session)
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    scenario.request("question-hold-native-claim")
    process = subprocess.Popen(paired_device.args("session", 'question', 'answer', "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer), "--command-id", "native-killed-fixture"), cwd=ROOT, env=paired_device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 1, timeout=15, process=scenario.native)
        process.kill(); process.communicate(timeout=5)
        time.sleep(0.25)
        early_held = scenario.request("question-native-claim-status")["held"]
        Path("/reports/question-abrupt-client-diagnostic.json").write_text(json.dumps({"held_after_250ms": early_held}))
        wait(lambda: scenario.request("question-native-claim-status")["held"] == 0, timeout=35, process=scenario.native)
        result = scenario.request("question-result-remote-fixture", sessionId=session)
        assert result == {"selected": "", "pending": True}
    finally:
        if process.poll() is None:
            process.kill(); process.communicate(timeout=5)


@pytest.mark.source_question_probe
@pytest.mark.parametrize("kind", [
    pytest.param("plan-review", marks=pytest.mark.description("A native plan review preserves its detail and exact selected option label.")),
    pytest.param("approval", marks=pytest.mark.description("A blocking native approval without a wait retains decision context and exact selected label.")),
])
def test_native_question_context_probe(rust_scenario, rust_paired_device, rust_session_id, kind):
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic question context", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({"kind": kind}))
        scenario.request("session.state", session_id=native)

        def questions():
            return scenario.request("question.list", session_id=native)["items"]

        wait(questions, timeout=10)
        batch, = questions()
        question, = batch["questions"]
        assert question["intent"]["kind"] == kind and batch["state"] == "open"
        assert question["detail"] == "Fixture detail" and question["header"] == "Fixture header"
        assert question["options"][1]["description"] == "Deny fixture"
        if kind == "approval":
            assert question["intent"]["display"]["question"]["en"] == "Fixture display"
        reply = scenario.request(
            "question.answer", question_id=batch["question_id"], guard=batch["guard"],
            answer={"answers": [{"id": question["id"], "selected": ["Deny"]}]},
        )
        assert reply["outcome"] == "confirmed"
        facts = source / "question-probe.facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"selected": "Deny", "localCalls": 1, "localAborted": 1, "nativeClaims": 0}
        assert questions() == []
    finally:
        scenario.model.release.set()


@pytest.mark.source_wait_probe
def test_native_question_stale_handle_cannot_capture_later_request(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """A stale native handle cannot answer a new request reusing the call ID."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    pending = source / "wait-probe.reused-question"
    result = source / "wait-probe.question-answer"
    scenario.model.plan(hold=True)

    def questions():
        return scenario.request("question.list", session_id=native)["items"]

    def ask():
        pending.touch(exist_ok=False)
        scenario.request("session.state", session_id=native)
        wait(questions, timeout=10)
        question, = questions()
        return question

    def answer(question, label):
        return scenario.request(
            "question.answer", question_id=question["question_id"], guard=question["guard"],
            answer={"answers": [{"id": question["questions"][0]["id"], "selected": [label]}]},
        )["outcome"]

    try:
        device.send_confirmed(session, "synthetic question scope turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        first = ask()
        assert answer(first, "Yes") == "confirmed"
        wait(result.is_file, timeout=5)
        assert json.loads(result.read_text()) == "Yes"
        result.unlink()

        second = ask()
        assert second["call_id"] == first["call_id"]
        assert second["question_id"] != first["question_id"]
        assert second["guard"] != first["guard"]
        assert answer(first, "Yes") == "already_resolved"
        assert not result.is_file() and questions() == [second]
        assert answer(second, "No") == "confirmed"
        wait(result.is_file, timeout=5)
        assert json.loads(result.read_text()) == "No"
        assert questions() == []
    finally:
        scenario.model.release.set()


def test_native_question_deadline_after_claim(scenario):
    """A deadline reached during actual native attachWait prevents remote settlement and releases its claim."""
    session = scenario.create()
    result = scenario.request("question-deadline-probe", sessionId=session)
    assert result == {"code": "expired", "definitive": True, "selected": "No", "nativeClaims": 0, "claimed": 0}


def test_native_question_claim_probe(scenario):
    """An actual timed wait claim is tracked by source scope and released to the next native provider."""
    session = scenario.create()
    result = scenario.request("question-claim-probe", sessionId=session)
    assert result == {"own": 1, "other": 0, "after": 0, "localCalls": 1,
                      "events": ["requested", "released"], "answered": True, "releasedAgain": False}


@pytest.mark.parametrize("winner", [
    pytest.param("local", marks=pytest.mark.description("When the local provider answers first, the native result is local and a late remote answer is rejected.")),
    pytest.param("remote", marks=pytest.mark.description("When the remote provider answers first, the native result settles once and its native wait claim is released.")),
    pytest.param("expiry", marks=pytest.mark.description("When no provider answers, native timeout continues and the stale remote handle is rejected.")),
    pytest.param("cancel", marks=pytest.mark.description("When the native caller cancels, the pending remote handle is removed without an answer.")),
    pytest.param("disconnect", marks=pytest.mark.description("When the remote claimant disconnects before submitting, its native claim releases and the local provider can answer.")),
    pytest.param("simultaneous", marks=pytest.mark.description("When two remote submissions race a local provider, at most one native answer is accepted and all claims are released.")),
])
def test_native_question_open_race_probe(scenario, winner):
    """The actual native waterfall lets the first of local and remote answer once without holding the local provider."""
    session = scenario.create()
    result = scenario.request("question-open-race-probe", sessionId=session, config={"winner": winner})
    assert result["localCalls"] == result["providerHops"] == 1 and result["active"] == result["claimed"] == 0
    if winner == "local":
        assert result["selected"] == "No" and result["lateCode"] == "conflict"
    elif winner == "remote":
        assert result["selected"] == "Yes" and result["phase"] == "QUESTION_SETTLED"
    elif winner == "expiry":
        assert result["pending"] and result["lateCode"] == "conflict"
    elif winner == "cancel":
        assert result["code"] == "ASK_ABORTED"
    elif winner == "disconnect":
        assert result["selected"] == "No" and result["lateCode"] == "unavailable" and result["actualClaims"] == 0
    else:
        assert (result["selected"], result["successes"]) in {("Yes", 1), ("No", 0)}


def continued_question(scenario, native):
    items = scenario.request("question.list", session_id=native)["items"]
    if len(items) == 1 and items[0]["state"] == "continued":
        return items[0]
    return None


def continued_answer_params(batch):
    question, = batch["questions"]
    assert question["id"] == "q1" and batch["answerable"]
    return {
        "question_id": batch["question_id"], "guard": batch["guard"],
        "answer": {"answers": [{"id": "q1", "selected": ["Yes"]}]},
        "admission_receipt": True,
    }


@pytest.mark.timed_questions
def test_native_question_continued_probe(rust_scenario, rust_paired_device, rust_session_id):
    """A timed native question is discovered from the projection and a guarded answer is queued."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question")
    device.send_confirmed(rust_session_id, "synthetic continued question", delivery="start-if-idle")
    wait(lambda: continued_question(scenario, native), timeout=15)
    batch = continued_question(scenario, native)
    reply = scenario.request("question.answer", **continued_answer_params(batch))
    assert reply["outcome"] == "reply_queued"


@pytest.mark.timed_questions
@pytest.mark.parametrize("order", [
    pytest.param("legacy-first", marks=pytest.mark.description("A live untimed question followed by a timed question retains native order.")),
    pytest.param("timed-first", marks=pytest.mark.description("A timed continued question followed by a live untimed question retains native order.")),
])
def test_native_question_mixed_order(scenario, order):
    session = scenario.create()
    if order == "legacy-first":
        assert scenario.request("question-mixed-start", sessionId=session)["started"]
    scenario.model.plan("question")
    scenario.request("start", sessionId=session)
    if order == "timed-first":
        wait(lambda: scenario.request("question-projected", sessionId=session)["phases"] == ["QUESTION_CONTINUED"], timeout=15, process=scenario.native)
        assert scenario.request("question-mixed-start", sessionId=session)["started"]
    expected = ["legacy", "q1"] if order == "legacy-first" else ["q1", "legacy"]
    wait(lambda: scenario.request("question-mixed-observe", sessionId=session)["ids"] == expected, timeout=15, process=scenario.native)
    assert scenario.request("question-mixed-release", sessionId=session)["released"]


@pytest.mark.timed_questions
def test_native_question_stale_open_after_continuation(rust_scenario, rust_paired_device, rust_session_id):
    """The native timeout retires the open handle while leaving its continuation answerable."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question-long")
    device.send_confirmed(rust_session_id, "synthetic question becoming continued", delivery="start-if-idle")

    def open_questions():
        items = scenario.request("question.list", session_id=native)["items"]
        return [item for item in items if item["state"] == "open"]

    wait(open_questions, timeout=10)
    previous, = open_questions()
    wait(lambda: continued_question(scenario, native), timeout=10)
    pending = continued_question(scenario, native)
    assert pending["call_id"] == previous["call_id"] and pending["question_id"] != previous["question_id"]
    assert pending["guard"] != previous["guard"] and pending["answerable"]
    reply = scenario.request(
        "question.answer", question_id=previous["question_id"], guard=previous["guard"],
        answer={"answers": [{"id": "q1", "selected": ["Yes"]}]},
    )
    assert reply["outcome"] == "already_resolved"
    assert continued_question(scenario, native) == pending


@pytest.mark.timed_questions
def test_native_question_continued_admission(rust_scenario, rust_paired_device, rust_session_id):
    """A continued reply stays queued before native admission and duplicate replies are refused."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic held continued question", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        batch = continued_question(scenario, native)
        params = continued_answer_params(batch)
        assert scenario.request("question.answer", **params)["outcome"] == "reply_queued"
        assert continued_question(scenario, native) == batch
        with pytest.raises(subprocess.CalledProcessError, match="returned non-zero exit status") as error:
            scenario.request("question.answer", **params)
        assert "probe failed: -32003 " in error.value.stderr
        assert continued_question(scenario, native) == batch
    finally:
        scenario.model.release.set()
    wait(lambda: not scenario.request("question.list", session_id=native)["items"], timeout=15)
    history = scenario.request("session.history", session_id=native)
    assert sum(
        event["type"] == "user/message" and event["data"].get("source", {}).get("kind") == "user-question-reply"
        for event in history["events"]
    ) == 1


@pytest.mark.timed_questions
@pytest.mark.parametrize("shape", [
    pytest.param("unknown", marks=pytest.mark.description("Native continued answer is probed with a label not offered in its single-select question.")),
    pytest.param("duplicate", marks=pytest.mark.description("Native continued answer is probed with a repeated selected label.")),
    pytest.param("multiple", marks=pytest.mark.description("Native continued answer is probed with two labels in a single-select question.")),
    pytest.param("custom", marks=pytest.mark.description("Native continued answer is probed with a custom-only response.")),
])
@pytest.mark.source_question_probe
def test_native_question_answer_shape_probe(rust_scenario, rust_paired_device, rust_session_id, shape):
    """The native continued-answer service accepts input from the local provider."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic local continued shape", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        pending = continued_question(scenario, native)
        (source / "question-probe.continued-answer").write_text(shape)
        scenario.request("session.state", session_id=native)
        facts = source / "question-probe.continued-facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"accepted": True}
        assert continued_question(scenario, native) == pending
    finally:
        scenario.model.release.set()
    wait(lambda: not scenario.request("question.list", session_id=native)["items"], timeout=15)


@pytest.mark.parametrize("shape,count,custom", [
    pytest.param("unknown", 1, False, marks=pytest.mark.description("Native open answer accepts a provider-selected label not offered by its question.")),
    pytest.param("duplicate", 2, False, marks=pytest.mark.description("Native open answer accepts a provider's repeated selected label.")),
    pytest.param("multiple", 2, False, marks=pytest.mark.description("Native open answer accepts two labels from a single-select question.")),
    pytest.param("approval-custom", 0, True, marks=pytest.mark.description("Native blocking approval service accepts a provider's custom answer shape.")),
])
@pytest.mark.source_question_probe
def test_native_question_open_answer_shape_probe(rust_scenario, rust_paired_device, rust_session_id, shape, count, custom):
    """The native local provider can return the source's original answer shape."""
    scenario, device = rust_scenario, rust_paired_device
    native = scenario.only_native_session()
    source = scenario.directory / "source"
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(rust_session_id, "synthetic local question provider", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        (source / "question-probe.ask").write_text(json.dumps({"shape": shape}))
        scenario.request("session.state", session_id=native)
        facts = source / "question-probe.facts"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text()) == {"accepted": True, "selectedCount": count, "customPresent": custom}
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.parametrize("shape,selected,custom", [
    pytest.param("unknown", ["Unknown"], None, id="unknown", marks=pytest.mark.description("A remote open answer preserves an unoffered native-accepted label.")),
    pytest.param("duplicate", ["Yes", "Yes"], None, id="duplicate", marks=pytest.mark.description("A remote open answer preserves repeated selected labels accepted by native DSH.")),
    pytest.param("multiple", ["Yes", "No"], None, id="multiple", marks=pytest.mark.description("A remote open answer preserves multiple selected labels accepted by native DSH.")),
    pytest.param("custom", [], "Fixture custom", id="custom", marks=pytest.mark.description("A remote open answer preserves native custom-only text.")),
])
@pytest.mark.source_question_probe
def test_native_question_remote_answer_shape_roundtrip(
    rust_scenario, rust_paired_device, rust_session_id, shape, selected, custom,
):
    """An encrypted ordinary answer reaches the native provider with its original labels and order."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    values = [{"id": "q1", "selected": selected}]
    if custom is not None:
        values[0]["custom"] = custom
    try:
        facts = scenario.start_question(
            device, session, [{"id": "q1", "question": "Fixture",
                               "options": [{"label": "Yes"}, {"label": "No"}]}], values,
        )
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": selected, "custom": custom}]}))
        receipt = device.call(*guarded_answer_args(session, batch, answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
def test_native_question_continued_replaced_root(scenario, paired_device):
    """A real continued native question cannot be answered using its previous runtime owner's guard."""
    assert scenario.request("question-enable-continued-subclass-fixture")["enabled"]
    session = scenario.request("question-managed-root-create")["sessionId"]
    scenario.model.plan("question", hold=True)
    scenario.request("start", sessionId=session)
    wait(lambda: scenario.model.calls >= 2, timeout=15, process=scenario.native)
    wait(lambda: scenario.request("question-projected", sessionId=session)["phases"] == ["QUESTION_CONTINUED"], timeout=5, process=scenario.native)
    old = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    reread = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    assert old["digest"] == reread["digest"] and old["version"] == reread["version"]
    scenario.model.release.set()
    wait(lambda: scenario.request("state", sessionId=session).get("running") is False, timeout=15, process=scenario.native)
    assert scenario.request("question-managed-root-replace", sessionId=session)["replaced"]
    new = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    assert new["answerable"] and new["digest"] != old["digest"] and new["version"] > old["version"]
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    def args(batch):
        return ["session", "question", "answer", "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"],
                "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer)]
    code, result = paired_device.invoke(*args(old), success=False)
    assert code == 8 and result[-1]["error"]["code"] == "conflict"
    assert paired_device.call(*args(new))["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"


def guarded_answer_args(session, batch, answer):
    return (
        "session", "question", "answer", "--session", session, "--batch", batch["batch_id"],
        "--epoch", batch["source_epoch"], "--version", str(batch["version"]),
        "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer),
    )


@pytest.mark.timed_questions
def test_native_question_continued_remote_without_projection_override(rust_scenario, rust_paired_device, rust_session_id):
    """The encrypted client reports the actual admission of the native continued answer."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(session, "synthetic remote continuation", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        native_batch = continued_question(scenario, native)
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        assert batch["phase"] == "QUESTION_CONTINUED" and batch["answerable"]
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        args = guarded_answer_args(session, batch, answer)
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        queued, = device.call("session", "question", "list", "--session", session)["batches"]
        assert queued["batch_id"] == batch["batch_id"]
        assert queued["phase"] == "QUESTION_REPLY_QUEUED" and not queued["answerable"]
        assert queued["version"] > batch["version"] and queued["digest"] != batch["digest"]
        code, result = device.invoke(*args, success=False)
        assert code == 2 and result[-1]["error"]["code"] == "invalid_argument"
        assert "not answerable" in result[-1]["error"]["message"]
        with pytest.raises(subprocess.CalledProcessError) as duplicate:
            scenario.request("question.answer", **continued_answer_params(native_batch))
        assert "probe failed: -32003 " in duplicate.value.stderr
    finally:
        scenario.model.release.set()
    wait(lambda: device.call("session", "question", "list", "--session", session)["batches"] == [], timeout=15)


def test_native_question_two_remote_providers_and_reused_call(scenario, paired_device):
    """Two encrypted devices race one native question, then an old guard cannot capture its successor."""
    from environment import Device, http
    directory = scenario.directory / "second-question-device"
    directory.mkdir()
    second = Device(directory)
    invitation = scenario.create_invitation()
    second.pair(invitation["pairingUri"])
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    session = scenario.create()
    paired_device.sessions(scenario.host)
    second.sessions(scenario.host)
    assert scenario.request("question-race-encrypted-start", sessionId=session)["started"]
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    other_batch = second.call("session", "question", "list", "--session", session)["batches"][0]
    assert other_batch["batch_id"] == batch["batch_id"] and other_batch["digest"] == batch["digest"]
    answer = scenario.directory / "remote-race-answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    def args(b):
        return ["session", "question", "answer", "--session", session, "--batch", b["batch_id"], "--epoch", b["source_epoch"],
                "--version", str(b["version"]), "--digest", b["digest"], "--phase", b["phase"], "--input", str(answer)]
    processes = []
    for device in (paired_device, second):
        process = subprocess.Popen(device.args("--yes", *args(batch)), cwd=ROOT,
            env=device.env(),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        processes.append(process)
    results = []
    try:
        for process in processes:
            stdout, _ = process.communicate(timeout=30)
            results.append((process.returncode, json.loads(stdout.strip())))
    finally:
        for process in processes:
            if process.poll() is None:
                process.kill(); process.communicate(timeout=5)
    assert sum(code == 0 for code, _ in results) == 1
    assert next(value for code, value in results if code == 0)["data"]["question_receipt"]["phase"] == "QUESTION_SETTLED"
    actual = scenario.request("question-race-encrypted-result", sessionId=session)
    assert actual == {
        "selected": "Yes", "pending": False}
    assert scenario.request("question-race-encrypted-start", sessionId=session)["started"]
    fresh = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    assert fresh["batch_id"] != batch["batch_id"]
    code, stale = paired_device.invoke(*args(batch), success=False)
    assert code != 0 and stale[-1]["error"]["code"] in ("conflict", "not_found")
    assert paired_device.call(*args(fresh))["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-race-encrypted-result", sessionId=session) == {
        "selected": "Yes", "pending": False}


def test_native_question_invalid_remote_answers_do_not_settle(scenario, paired_device):
    """Invalid question IDs and value types never settle a real native open request."""
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    session = scenario.create()
    assert scenario.request("question-start-remote-fixture", sessionId=session)["started"]
    batch = paired_device.call("session", "question", "list", "--session", session)["batches"][0]
    answer = scenario.directory / "invalid-question-answer.json"
    args = ["session", "question", "answer", "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"],
            "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(answer)]
    for answers in [[], [{"id": "other", "selected": []}], [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
                    [{"id": "q1", "selected": [123]}], [{"id": "q1", "selected": [], "custom": 123}]]:
        answer.write_text(json.dumps({"answers": answers}))
        code, result = paired_device.invoke(*args, success=False)
        assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
        current = paired_device.call("session", "question", "list", "--session", session)["batches"]
        assert len(current) == 1 and current[0]["batch_id"] == batch["batch_id"] and current[0]["answerable"]
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    assert paired_device.call(*args)["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-result-remote-fixture", sessionId=session) == {"selected": "Yes", "pending": False}


@pytest.mark.source_question_probe
def test_native_question_stale_remote_guards_do_not_settle(rust_scenario, rust_paired_device, rust_session_id):
    """Stale epoch, version, and digest fail before a real native open question settles."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    values = [{"id": "q1", "selected": ["Yes"]}]
    try:
        facts = scenario.start_question(device, session, [{
            "id": "q1", "question": "Fixture", "options": [{"label": "Yes"}],
        }], values)
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        assert batch["answerable"] and batch["phase"] == "QUESTION_OPEN"
        answer = scenario.directory / "stale-question-answer.json"
        answer.write_text(json.dumps({"answers": values}))
        bad_digest = ("0" if batch["digest"][0] != "0" else "1") + batch["digest"][1:]
        for changes in [{"source_epoch": "stale-epoch"}, {"version": batch["version"] + 1}, {"digest": bad_digest}]:
            code, result = device.invoke(*guarded_answer_args(session, {**batch, **changes}, answer), success=False)
            assert code == 8 and result[-1]["error"]["code"] == "conflict"
            current, = device.call("session", "question", "list", "--session", session)["batches"]
            assert current == batch and not facts.exists()
        assert device.call(*guarded_answer_args(session, batch, answer))["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
    finally:
        scenario.model.release.set()


@pytest.mark.source_question_probe
def test_native_question_multiple_answers_are_atomic_and_preserve_labels(rust_scenario, rust_paired_device, rust_session_id):
    """A native multi-question batch rejects partial answers and preserves explicit multiple selections."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    prompts = [
        {"id": "q1", "question": "First fixture", "multiSelect": True,
         "options": [{"label": "A"}, {"label": "B"}, {"label": "C"}]},
        {"id": "q2", "question": "Second fixture", "options": [{"label": "Yes"}, {"label": "No"}]},
    ]
    values = [{"id": "q2", "selected": ["No"], "custom": "Fixture custom"}, {"id": "q1", "selected": ["C", "A"]}]
    try:
        facts = scenario.start_question(device, session, prompts, values)
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        assert [(q["id"], q["multi_select"]) for q in batch["questions"]] == [("q1", True), ("q2", False)]
        answer = scenario.directory / "multiple-native-answer.json"
        args = guarded_answer_args(session, batch, answer)
        for rejected in [
            [{"id": "q1", "selected": ["A", "C"]}],
            [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
            [{"id": "q1", "selected": []}, {"id": "other", "selected": []}],
        ]:
            answer.write_text(json.dumps({"answers": rejected}))
            code, result = device.invoke(*args, success=False)
            assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
            current, = device.call("session", "question", "list", "--session", session)["batches"]
            assert current == batch and not facts.exists()
        answer.write_text(json.dumps({"answers": values}))
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_SETTLED"
        wait(facts.is_file, timeout=5)
        assert json.loads(facts.read_text())["answersMatch"]
        assert device.call("session", "question", "list", "--session", session)["batches"] == []
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
def test_native_question_multiple_continued_answers_are_atomic(rust_scenario, rust_paired_device, rust_session_id):
    """An incomplete or ill-scoped answer queues nothing. A valid batch queues once in submitted order."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("question-multiple", hold=True)
    try:
        device.send_confirmed(session, "synthetic multiple continued questions", delivery="start-if-idle")
        wait(lambda: scenario.model.calls >= 2, timeout=15)
        wait(lambda: continued_question(scenario, native), timeout=5)
        raw = continued_question(scenario, native)
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        assert [(q["id"], q["multi_select"]) for q in batch["questions"]] == [("q1", True), ("q2", False)]
        answer = scenario.directory / "multiple-continued-answer.json"
        args = guarded_answer_args(session, batch, answer)
        for values in [
            [{"id": "q1", "selected": ["A"]}],
            [{"id": "q1", "selected": []}, {"id": "q1", "selected": []}],
            [{"id": "q1", "selected": []}, {"id": "other", "selected": []}],
        ]:
            answer.write_text(json.dumps({"answers": values}))
            code, result = device.invoke(*args, success=False)
            assert code != 0 and result[-1]["error"]["code"] == "invalid_argument"
            assert continued_question(scenario, native) == raw
            assert scenario.request("session.state", session_id=native)["state"]["queue"] == []
        values = [{"id": "q2", "selected": ["No"], "custom": "Fixture custom"}, {"id": "q1", "selected": ["B", "A"]}]
        answer.write_text(json.dumps({"answers": values}))
        assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        assert continued_question(scenario, native) == raw
        entry, = scenario.request("session.state", session_id=native)["state"]["queue"]
        queued_answer = json.loads(entry["content"][0]["text"])
        assert queued_answer["answers"] == values
    finally:
        scenario.model.release.set()
    wait(lambda: device.call("session", "question", "list", "--session", session)["batches"] == [], timeout=15)
