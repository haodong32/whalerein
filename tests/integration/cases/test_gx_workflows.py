"""Cross-feature workflows; a passing case proves only its named variant."""

import json
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import pytest
from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count
from native_question_helpers import continued_question, guarded_answer_args, question_tool_result
from native_queue_helpers import held_native_queue, native_user_messages, retained_native_queue

pytestmark = pytest.mark.__getattr__("native-dsh")


def select_model(device, host, session):
    catalog = device.call("session", "models", "--host", host)
    group = next(group for group in catalog["groups"] if group["models"])
    model = group["models"][0]
    result = device.call("session", "model", "set", session, "--provider", group["id"], "--model", model["id"])
    assert result["status"] == "succeeded"
    assert result["model_selection"]["default_persistence"] == "unconfirmed"
    return {"provider": group["id"], "model": model["id"]}


def answer(device, directory, session, batch):
    path = directory / "gx-answer.json"
    path.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}), encoding="utf-8")
    return device.call(*guarded_answer_args(session, batch, path))


@pytest.mark.source_question_probe
def test_gx01_native_default_create_model_queue_open_answer(rust_scenario, rust_paired_device):
    """A native session flows through model selection, queued send, input wait and explicit open answer."""
    scenario, device = rust_scenario, rust_paired_device
    created = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    session = created["session_id"]
    assert created["disposition"] == "READY"
    assert any(row["session_id"] == session for row in device.sessions(scenario.host))
    select_model(device, scenario.host, session)
    native = scenario.only_native_session()
    scenario.model.plan("question-held", hold=True)
    try:
        sent = device.send_confirmed(session, "synthetic gx turn", delivery="enqueue-after-run")
        assert sent["status"] == "succeeded" and sent["delivery_id"]
        wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=15)
        observation = device.call("session", "wait", session, "--timeout", "3")
        assert observation["reason"] == "input_required" and "question" in observation["state"]["pending_input"]
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_OPEN"
        receipt = answer(device, scenario.directory, session, batch)
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
        assert scenario.request("question.list", session_id=native)["items"] == []
    finally:
        scenario.model.release.set()
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"


@pytest.mark.timed_questions
def test_gx01_native_continued_native_timeout_then_answer(rust_scenario, rust_paired_device, rust_session_id):
    """A native continued question is answered explicitly after an authoritative wait timeout."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    select_model(device, scenario.host, session)
    native = scenario.only_native_session()
    scenario.model.plan("question", hold=True)
    try:
        device.send_confirmed(session, "synthetic continued question", delivery="enqueue-after-run")
        wait(lambda: scenario.model.calls >= 2 and continued_question(scenario, native), timeout=15)
        batch, = device.call("session", "question", "list", session)["batches"]
        assert batch["phase"] == "QUESTION_CONTINUED" and batch["answerable"]
        source = scenario.request("session.wait", session_id=native, timeout_ms=300)
        observed = device.call("session", "wait", session, "--timeout", "1")
        assert observed["reason"] == source["reason"] == "timeout"
        assert observed["state"]["pending_input"] == source["state"]["pendingInput"] == []
        result = answer(device, scenario.directory, session, batch)
        assert result["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
        queued, = scenario.request("question.list", session_id=native, normalize_admission=True)["items"]
        assert queued["state"] == "reply_queued" and not queued["answerable"]
    finally:
        scenario.model.release.set()
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"


def test_gx02_native_fork_model_and_independent_history(rust_scenario, rust_paired_device, rust_session_id):
    """A native fork keeps parent and child identity and history independent after a model selection."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    selected = select_model(device, scenario.host, parent)

    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    def cached(session):
        return device.cached_recent_history_digest(scenario.host, session)

    watch_parent = device.start_watch("session", "watch", parent, "--host", scenario.host, "--timeout", "40")
    try:
        watch_parent.wait_for_baseline(parent, host=scenario.host)
        wait(lambda: cached(parent), timeout=20)
        parent_before = cached(parent)
    finally:
        watch_parent.close()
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

    watcher = device.start_watch("session", "watch", child, "--host", scenario.host, "--timeout", "40")
    try:
        watcher.wait_for_baseline(child, host=scenario.host)
        wait(lambda: cached(child), timeout=15)
        child_before = cached(child)
        assert cached(parent) == parent_before
        scenario.model.plan()
        device.send_confirmed(child, "synthetic child", delivery="enqueue-after-run")
        scenario.wait_for_assistant(native_child, count=2)

        def committed(value):
            event = value.get("data", {}).get("event", {})
            return event.get("type") == "message" and event.get("role") == "ASSISTANT"

        watcher.wait(committed, timeout=20)
        scenario.wait_for_idle(native_child)
        wait(lambda: (digest := cached(child)) and digest != child_before, timeout=15)
        assert cached(parent) == parent_before
    finally:
        watcher.close()



def test_gx03_native_queue_edit_remove_promote_interrupt_and_wait(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """Native queue controls remain distinct from interrupt and a direct idle steer."""
    run_gx03_queue_workflow(
        rust_scenario, rust_paired_device, rust_session_id, rust_scenario.only_native_session(),
    )


def run_gx03_queue_workflow(scenario, device, session, native):
    with held_native_queue(scenario, device, session, *("synthetic pending",) * 4, native=native) as (_, queued):
        ids = [item["id"] for item in queued]
        initial = device.call("session", "queue", "list", session)
        assert [item["item_id"] for item in initial["items"]] == ids and len(set(ids)) == 4
        edit = device.call("session", "queue", "edit", session, "--item", ids[0], "replacement fixture")
        assert edit["command"]["status"] == "succeeded"
        edited = scenario.request("queue.read", session_id=native)["items"]
        assert [item["id"] for item in edited] == ids
        assert edited[0]["content"] == [{"type": "text", "text": "replacement fixture"}]
        removed = device.call("session", "queue", "remove", session, "--item", ids[1])
        assert removed["command"]["status"] == "succeeded"
        remaining = device.call("session", "queue", "list", session)["items"]
        assert [item["item_id"] for item in remaining] == [ids[0], ids[2], ids[3]]
        promoted = device.call("session", "queue", "steer", session, "--item", ids[2])
        assert promoted["command"]["status"] == "succeeded"
        changed = scenario.request("queue.read", session_id=native)["items"]
        assert next(item for item in changed if item["id"] == ids[2])["placement"] == "steering"
        interruption = device.interrupt(session)
        assert interruption["status"] in {"host_accepted", "succeeded"}
        if interruption["status"] == "host_accepted":
            wait(
                lambda: device.call("operation", "recover", interruption["request_id"])["status"] == "succeeded",
                timeout=15,
            )
        retained = set.union(*retained_native_queue(scenario, native))
        assert {ids[0], ids[2], ids[3]} <= retained and ids[1] not in retained
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"
    scenario.model.plan()
    steer = device.send_confirmed(session, "synthetic idle steer", delivery="steer")
    assert device.call("session", "wait", session, "--timeout", "20")["reason"] == "idle"
    assert steer["delivery_id"] in {message["source"]["rpcId"] for message in native_user_messages(scenario, native)}


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
def test_gx03_native_interrupt_acceptance_requires_confirmation(rust_scenario, rust_paired_device, rust_session_id):
    """A deliberately held native interrupt remains admitted until its original command is confirmed."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_name("source-counters.hold-cancel")
    with held_native_queue(scenario, device, session, "synthetic pending") as (native, [queued]):
        commands = []
        scenario.delivery_replay.before_next_command(commands.append)
        gate.touch(exist_ok=False)
        with ThreadPoolExecutor(max_workers=1) as executor:
            operation = executor.submit(device.invoke, "session", "interrupt", session, success=False)
            try:
                wait(lambda: "cancel-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=12)
                command, = commands
                pending, = device.call("operation", "list")["pending_commands"]
                assert pending["host_id"] == scenario.host and pending["command_id"] == command
                with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
                    assert db.execute(
                        "SELECT state FROM journal WHERE operation_id = ? AND kind = 'interrupt'",
                        (command,),
                    ).fetchall() == [("admitted",)]
                assert not operation.done()
                assert scenario.request("session.state", session_id=native)["state"]["running"]
            finally:
                gate.unlink(missing_ok=True)
            code, values = operation.result(timeout=25)
        assert code == 0
        confirmed = values[-1]["data"]
        assert confirmed["command_id"] == command and confirmed["status"] in {"host_accepted", "succeeded"}
        if confirmed["status"] == "succeeded":
            forget_command_receipt(device, pending["request_id"])
        recovered = device.call("operation", "recover", pending["request_id"])
        assert recovered["status"] == "succeeded" and recovered["command_id"] == command
        assert queued["id"] in set.union(*retained_native_queue(scenario, native))
        assert source_operation_count(scenario, "cancel") == 1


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
