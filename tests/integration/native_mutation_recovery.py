"""Real native mutations under Rust Host journal and notification faults."""

import sqlite3
from contextlib import closing, nullcontext
from uuid import uuid4

from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt, source_operation_count
from native_queue_helpers import held_native_queue, native_user_messages, retained_native_queue


def check_fork_result_recovery(fault, rust_scenario, rust_paired_device, rust_session_id):
    """A native fork is not invoked again after its terminal Host result is lost."""
    scenario, device, parent = rust_scenario, rust_paired_device, rust_session_id
    native_parent = scenario.only_native_session()
    scenario.model.plan()
    device.send_confirmed(parent, "synthetic parent", delivery="enqueue-after-run")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)
    before = {row["session_id"] for row in device.sessions(scenario.host)}
    forks = source_operation_count(scenario, "fork")
    with fault_command_result(scenario, fault, "fork"):
        code, envelopes = device.invoke("session", "fork", parent, success=False)
    assert source_operation_count(scenario, "fork") == forks + 1
    after = {row["session_id"] for row in device.sessions(scenario.host)}
    assert before < after
    child, = after - before
    native_after = {row["sessionId"] for row in scenario.native_sessions()}
    assert native_parent in native_after and len(native_after) == 2
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        pending, = device.call("operation", "list")["pending_commands"]
        request = pending["request_id"]
    else:
        assert code == 0
        submitted = envelopes[-1]["data"]
        receipt = submitted["lifecycle_receipt"]
        assert receipt["parent_session_id"] == parent and receipt["session_id"] == child
        request = submitted["request_id"]
        forget_command_receipt(device, request)

    scenario.restart_source()
    code, envelopes = device.invoke("operation", "recover", request, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        assert code == 0 and envelopes[-1]["data"]["lifecycle_receipt"] == receipt
    assert source_operation_count(scenario, "fork") == forks + 1
    assert {row["session_id"] for row in device.sessions(scenario.host)} == after
    assert {row["sessionId"] for row in scenario.native_sessions()} == native_after
    assert scenario.model.calls == 1


def check_interrupt_result_recovery(fault, rust_scenario, rust_paired_device, rust_session_id):
    """An accepted native interrupt is not repeated when its terminal Host result is lost."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued after interrupt") as (native, [queued]):
        cancels = source_operation_count(scenario, "cancel")
        with fault_command_result(scenario, fault, "interrupt"):
            code, envelopes = device.invoke("session", "interrupt", session, success=False)
        if code == 0:
            original = envelopes[-1]["data"]
            assert original["status"] in {"host_accepted", "succeeded"}
            request = original["request_id"]
        else:
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["pending_commands"]
            request = pending["request_id"]

        terminal = None

        def recover_terminal():
            nonlocal terminal
            status, values = device.invoke("operation", "recover", request, success=False)
            if status == 0 and values[-1]["data"]["status"] == "host_accepted":
                return False
            terminal = (status, values)
            return True

        if code == 0 and original["status"] == "succeeded":
            terminal = (code, envelopes)
        else:
            wait(recover_terminal, timeout=20)
        assert source_operation_count(scenario, "cancel") == cancels + 1
        assert queued["id"] in set.union(*retained_native_queue(scenario, native))
        code, envelopes = terminal
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["status"] == "succeeded"
            command = envelopes[-1]["data"]["command_id"]
            forget_command_receipt(device, request)

        scenario.restart_source()
        assert source_operation_count(scenario, "cancel") == cancels + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0
            assert envelopes[-1]["data"]["status"] == "succeeded" and envelopes[-1]["data"]["command_id"] == command
        assert source_operation_count(scenario, "cancel") == cancels + 1


def check_model_result_recovery(fault, rust_scenario, rust_paired_device, rust_session_id):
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


def check_delivery_result_recovery(
    delivery, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native delivery survives a controlled result fault without a second user event."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert not native_user_messages(scenario, native)
    command = uuid4().hex
    prompt = "synthetic delivery"
    scenario.model.plan()
    if fault == "notification":
        scenario.owner("drop_command_reply", command_id=command)

    commit_fault = fault_command_result(scenario, fault, "send") if fault == "journal" else nullcontext()
    with commit_fault:
        code, envelopes = device.invoke(
            "session", "send", session, "--detach", "--delivery", delivery, "--operation-id", command, "--", prompt,
            success=False,
        )
        if fault == "journal":
            code, outcome = device.settle_detached_delivery(code, envelopes[-1], session, prompt, delivery)
            assert code == 7 and outcome["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["sends"]
            assert pending["operation_id"] == command
        else:
            assert code == 0
            wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
            operation = envelopes[-1]["data"]
            assert operation["operation_id"] == command
            receipt = device.confirm_detached_delivery(operation, session, prompt, delivery)
            assert receipt["command_id"] == receipt["delivery_id"] == command

    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert scenario.model.calls == 1
    assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
        expected = "admitted" if fault == "journal" else "confirmed"
        assert db.execute(
            "SELECT state FROM journal WHERE kind = 'send' AND operation_id = ?", (command,),
        ).fetchall() == [(expected,)]

    scenario.restart_source()
    code, envelopes = device.invoke("operation", "recover", command, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        recovered = envelopes[-1]["data"]["receipt"]
        assert code == 0 and recovered["command_id"] == recovered["delivery_id"] == command
    assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
    assert scenario.model.calls == 1


def check_creation_journal_failure(rust_scenario, rust_paired_device):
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


def check_creation_notification_loss(rust_scenario, rust_paired_device):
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
