"""Cross-feature workflows; a passing case proves only its named variant."""

import json
import sqlite3
from pathlib import Path
import pytest
from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count

pytestmark = pytest.mark.__getattr__("native-dsh")


def enable(scenario):
    assert scenario.request("test-enable-gx")["enabled"]


def select_model(paired_device, host, session):
    catalog = paired_device.call('session', 'models', "--host", host)
    group = next(group for group in catalog["groups"] if group["models"])
    model = group["models"][0]
    result = paired_device.call('session', 'model', "set", "--session", session, "--provider", group["id"], "--model", model["id"])
    assert result["status"] == "succeeded"
    assert result["model_selection"]["default_persistence"] == "unconfirmed"
    return group["id"], model["id"]


def answer(paired_device, directory, session, batch):
    path = directory / "gx-answer.json"
    path.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    return paired_device.call('session', 'question', 'answer', "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(path))


def test_gx01_native_default_create_model_queue_open_answer(scenario, paired_device):
    """A native session flows through model selection, queued send, input wait and explicit open answer."""
    enable(scenario)
    created = paired_device.call('session', 'create', "--host", scenario.host)
    session = created["lifecycle_receipt"]["session_id"]
    assert created["lifecycle_receipt"]["disposition"] == "READY"
    assert any(row["session_id"] == session for row in paired_device.sessions(scenario.host))
    select_model(paired_device, scenario.host, session)
    scenario.model.plan()
    sent = paired_device.send_confirmed(session, "synthetic gx turn", delivery="enqueue-after-run")
    assert sent["status"] == "succeeded" and sent["delivery_id"]
    scenario.wait_idle(session)
    assert scenario.request("question-enable-remote-fixture")["enabled"]
    assert scenario.request("question-start-remote-fixture", sessionId=session)["started"]
    observation = paired_device.call('session', 'wait', session, "--timeout", "3")
    assert observation["reason"] == "input_required" and "question" in observation["state"]["pending_input"]
    batches = paired_device.call('session', 'question', 'list', "--session", session)["batches"]
    assert len(batches) == 1 and batches[0]["phase"] == "QUESTION_OPEN"
    receipt = answer(paired_device, scenario.directory, session, batches[0])
    assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
    assert scenario.request("question-result-remote-fixture", sessionId=session) == {"selected": "Yes", "pending": False}
    assert paired_device.call('session', 'wait', session, "--timeout", "3")["reason"] == "idle"


@pytest.mark.timed_questions
def test_gx01_native_continued_native_timeout_then_answer(scenario, paired_device):
    """A native continued question is answered explicitly after an authoritative wait timeout."""
    enable(scenario)
    session = paired_device.call('session', 'create', "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    paired_device.sessions(scenario.host)
    select_model(paired_device, scenario.host, session)
    scenario.model.plan("question", hold=True)
    try:
        paired_device.send_confirmed(
            session, "synthetic continued question", delivery="enqueue-after-run"
        )
        wait(lambda: scenario.request("question-projected", sessionId=session)["phases"] == ["QUESTION_CONTINUED"], timeout=15, process=scenario.native)
        batches = paired_device.call('session', 'question', 'list', "--session", session)["batches"]
        assert len(batches) == 1 and batches[0]["phase"] == "QUESTION_CONTINUED"
        native = scenario.request("native-wait", sessionId=session, timeoutMs=300)
        observed = paired_device.call('session', 'wait', session, "--timeout", "1")
        Path("/reports/gx01-continued-native-parity.json").write_text(json.dumps({"native_reason":native["reason"], "native_pending_input":native["pendingInput"], "reason":observed["reason"], "pending_input":observed["state"]["pending_input"]}))
        assert observed["reason"] == native["reason"] == "timeout"
        assert observed["state"]["pending_input"] == native["pendingInput"] == []
        Path("/reports/gx01-parity-stage.json").write_text(json.dumps({"stage":"answer"}))
        batch = batches[0]
        path = scenario.directory / "gx-answer.json"
        path.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        native_status = scenario.request("question-continued-status", sessionId=session)
        code, envelopes = paired_device.invoke('session', 'question', 'answer', "--session", session, "--batch", batch["batch_id"], "--epoch", batch["source_epoch"], "--version", str(batch["version"]), "--digest", batch["digest"], "--phase", batch["phase"], "--input", str(path), success=False)
        Path("/reports/gx01-parity-stage.json").write_text(json.dumps({"stage":"answer-result", "exit":code, "error":envelopes[-1].get("error",{}).get("code"), "layer":envelopes[-1].get("error",{}).get("layer"), "answerable":batch.get("answerable"), "unavailable":batch.get("content_unavailable"), "question_count":len(batch.get("questions",[])), "has_expected_option":any(option.get("label") == "Yes" for question in batch.get("questions",[]) for option in question.get("options",[])), "continued":native_status["continued"], "queued":native_status["queued"]}))
        assert code == 0
        result = envelopes[-1]["data"]
        Path("/reports/gx01-parity-stage.json").write_text(json.dumps({"stage":"queued-receipt", "phase":result.get("question_receipt",{}).get("phase")}))
        assert result["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        Path("/reports/gx01-parity-stage.json").write_text(json.dumps({"stage":"native-queued"}))
        assert scenario.request("question-continued-status", sessionId=session)["queued"] == 1
    finally:
        scenario.model.release.set()
    Path("/reports/gx01-parity-stage.json").write_text(json.dumps({"stage":"post-wait"}))
    assert paired_device.call('session', 'wait', session, "--timeout", "20")["reason"] == "idle"


def test_gx02_native_fork_model_and_independent_history(rust_scenario, rust_paired_device, rust_session_id):
    """A native fork keeps parent and child identity and history independent after a model selection."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    catalog = device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    selected = {"provider": group["id"], "model": group["models"][0]["id"]}
    selection = device.call(
        "session", "model", "set", parent, "--provider", selected["provider"], "--model", selected["model"],
    )
    assert selection["status"] == "succeeded" and selection["model_selection"]["default_persistence"] == "unconfirmed"

    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    device.observe_history(parent, host=scenario.host)
    device.history(parent)
    parent_before = device.cached_history_state(scenario.host, parent)
    assert parent_before[1]
    calls = scenario.model.calls

    receipt = device.call("session", "fork", parent)["lifecycle_receipt"]
    child = receipt["session_id"]
    assert receipt["parent_session_id"] == parent and child != parent
    native_sessions = {row["sessionId"]: row for row in scenario.native_sessions()}
    native_child, = set(native_sessions) - {native_parent}
    cwd = native_sessions[native_parent]["cwd"]
    assert cwd and native_sessions[native_child]["cwd"] == cwd
    settings = scenario.request("model.read", session_id=native_child)["next"]
    assert {key: settings[key] for key in selected} == selected
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]
    assert scenario.model.calls == calls

    device.observe_history(child, host=scenario.host)
    device.history(child)
    child_before = device.cached_history_state(scenario.host, child)
    assert child_before[1] and device.cached_history_state(scenario.host, parent) == parent_before
    scenario.model.plan()
    device.send_confirmed(child, "synthetic child", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_child, count=2)
    scenario.wait_for_idle(native_child)
    device.observe_history(child, host=scenario.host)
    device.history(child)
    assert device.cached_history_state(scenario.host, child) != child_before
    assert device.cached_history_state(scenario.host, parent) == parent_before


def test_gx03_native_queue_edit_remove_promote_interrupt_and_wait(scenario, paired_device):
    """Native queue controls remain distinct from interrupt and a direct idle steer."""
    def stage(value):
        Path("/reports/gx03-stage.json").write_text(json.dumps({"stage": value}))
    stage("enable")
    enable(scenario)
    session = paired_device.call('session', 'create', "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    paired_device.sessions(scenario.host)
    stage("plan")
    scenario.model.plan(hold=True)
    try:
        stage("start")
        paired_device.send(session, "synthetic active", delivery="enqueue-after-run")
        assert scenario.model.started.wait(timeout=15)
        stage("enqueue")
        for _ in range(4):
            pending = paired_device.send(session, "synthetic pending", delivery="enqueue-after-run")
            paired_device.confirm_detached_delivery(
                pending, session, "synthetic pending", "enqueue-after-run"
            )
        stage("queue_available")
        assert scenario.request("queue-read", sessionId=session)["available"]
        paired_device.sessions(scenario.host)
        stage("initial_queue")
        initial = paired_device.call('session', 'queue', "list", "--session", session)
        ids = [item["item_id"] for item in initial["items"]]
        assert len(ids) == 4 and len(set(ids)) == 4
        stage("edit")
        edit = paired_device.call('session', 'queue', "edit", "--session", session, "--item", ids[0], "replacement fixture")
        assert edit["command"]["status"] == "succeeded"
        stage("changed_read")
        changed = paired_device.call('session', 'queue', "list", "--session", session)
        assert [item["item_id"] for item in changed["items"]] == ids
        assert scenario.request("queue-read", sessionId=session)["items"][0]["fixtureText"]
        stage("remove")
        removed = paired_device.call('session', 'queue', "remove", "--session", session, "--item", ids[1])
        assert removed["command"]["status"] == "succeeded"
        stage("remaining_read")
        remaining = paired_device.call('session', 'queue', "list", "--session", session)
        assert [item["item_id"] for item in remaining["items"]] == [ids[0], ids[2], ids[3]]
        stage("promote")
        promoted = paired_device.call('session', 'queue', "steer", "--session", session, "--item", ids[2])
        assert promoted["command"]["status"] == "succeeded"
        stage("interrupt")
        before_interrupt = scenario.request("events", sessionId=session)["types"].count("user/message")
        interruption = paired_device.interrupt(session)
        assert interruption["status"] in ("host_accepted", "succeeded")
        if interruption["status"] == "host_accepted":
            # Admission is not completion; query the same durable command until
            # a terminal receipt proves the native interrupt has finished.
            def interrupt_completed():
                code, envelopes = paired_device.invoke('operation', 'recover', interruption["request_id"], success=False)
                if code != 0:
                    raise AssertionError("interrupt recovery did not confirm success")
                status = envelopes[-1]["data"]["status"]
                assert status in ("host_accepted", "succeeded")
                return status == "succeeded"
            stage("interrupt_recovery")
            wait(interrupt_completed, timeout=15)
        stage("retention")
        current = paired_device.call('session', 'queue', "list", "--session", session)
        still_queued = {item["item_id"] for item in current["items"]} if current["available"] else set()
        seen = scenario.request("events", sessionId=session)["types"].count("user/message")
        assert ids[0] in still_queued or ids[3] in still_queued or seen > before_interrupt
    finally:
        scenario.model.release.set()
    stage("wait_idle")
    assert paired_device.call('session', 'wait', session, "--timeout", "20")["reason"] == "idle"
    stage("direct_steer")
    scenario.model.plan()
    direct = paired_device.send(session, "synthetic idle steer", delivery="steer")
    paired_device.confirm_detached_delivery(direct, session, "synthetic idle steer", "steer")
    assert paired_device.call('session', 'wait', session, "--timeout", "20")["reason"] == "idle"


def test_gx03_native_interrupt_acceptance_requires_confirmation(scenario, paired_device):
    """A deliberately held native interrupt remains accepted until its original command is confirmed."""
    enable(scenario)
    session = paired_device.call('session', 'create', "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    paired_device.sessions(scenario.host)
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    queued = paired_device.call('session', 'queue', "list", "--session", session)["items"]
    assert len(queued) == 1
    assert scenario.request("gx-hold-interrupt")["armed"]
    released = False
    try:
        code, values = paired_device.invoke("session", "interrupt", session, success=False)
        assert code == 7 and values[-1]["error"]["code"] == "unknown"
        wait(lambda: scenario.request("gx-held-interrupt-status")["entered"], timeout=10)
        pending = paired_device.call("operation", "list")["pending_commands"]
        assert len(pending) == 1 and pending[0]["host_id"] == scenario.host
        receipt = pending[0]

        def journal_status():
            with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
                row = db.execute("SELECT status FROM commands WHERE device_id=? AND command_id=?", (paired_device.identity["device_id"], receipt["command_id"])).fetchone()
                return row[0] if row else None
        assert journal_status() == "accepted"
        assert scenario.request("gx-release-interrupt")["released"]
        released = True
        wait(lambda: journal_status() == "succeeded", timeout=15)
        def confirmed():
            code, envelopes = paired_device.invoke('operation', 'recover', receipt["request_id"], success=False)
            assert code == 0
            return envelopes[-1]["data"]["status"] == "succeeded"
        wait(confirmed, timeout=15)
        current = paired_device.call('session', 'queue', "list", "--session", session)
        seen = scenario.request("events", sessionId=session)["types"].count("user/message")
        assert any(item["item_id"] == queued[0]["item_id"] for item in current["items"]) or seen > 1
    finally:
        scenario.model.release.set()
        if not released:
            try:
                scenario.request("gx-release-interrupt")
            except RuntimeError:
                pass


@pytest.mark.source_operation_counter
def test_gx04_native_creation_journal_failure_remains_unknown(rust_scenario, rust_paired_device):
    """A native create with a failed Host journal remains unknown after restart and is never repeated."""
    scenario, device = rust_scenario, rust_paired_device
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    count = source_operation_count(scenario, "create")
    with fault_command_result(scenario, "journal", "create_session"):
        code, values = device.invoke("session", "create", "--host", scenario.host, success=False)
    assert code == 7 and values[-1]["error"]["code"] == "unknown"
    pending, = device.call("operation", "list")["pending_commands"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before < after and len(after - before) == 1
    native = scenario.only_native_session()
    assert source_operation_count(scenario, "create") == count + 1
    scenario.restart_source()
    code, values = device.invoke("operation", "recover", pending["request_id"], success=False)
    assert code == 7 and values[-1]["error"]["code"] == "unknown"
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert scenario.only_native_session() == native
    assert source_operation_count(scenario, "create") == count + 1
    assert scenario.model.calls == 0


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
def test_gx04_native_lost_creation_notification_recovers_identity(rust_scenario, rust_paired_device):
    """A dropped native creation notification is recovered with its actual identity and no second session."""
    scenario, device = rust_scenario, rust_paired_device
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    count = source_operation_count(scenario, "create")
    with fault_command_result(scenario, "notification", "create_session"):
        result = device.call("session", "create", "--host", scenario.host)
    session = result["lifecycle_receipt"]["session_id"]
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before < after and after - before == {session}
    native = scenario.only_native_session()
    assert source_operation_count(scenario, "create") == count + 1
    forget_command_receipt(device, result["request_id"])
    scenario.restart_source()
    recovered = device.call("operation", "recover", result["request_id"])
    assert recovered["lifecycle_receipt"] == result["lifecycle_receipt"]
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert scenario.only_native_session() == native
    assert source_operation_count(scenario, "create") == count + 1
    assert scenario.model.calls == 0
