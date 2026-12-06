"""Guarded native queue, approval and question recovery assertions."""

import json
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

from environment import wait
from native_command_recovery_helpers import fault_command_result, forget_command_receipt
from native_question_helpers import guarded_answer_args, native_answer_count, question_tool_result, start_tool_question
from native_queue_helpers import held_native_queue, queue_journal_state, queue_update_count


def check_queue_result_recovery(
    action, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """An accepted native queue mutation is never reissued after Host result recovery."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued prompt") as (native, [queued]):
        item = queued["id"]
        count = queue_update_count(scenario)
        options = ("replacement fixture",) if action == "edit" else ()
        kind = {"edit": "queue_edit", "remove": "queue_remove", "steer": "queue_promote"}[action]
        with fault_command_result(scenario, fault, kind):
            code, envelopes = device.invoke("session", "queue", action, session, "--item", item, *options, success=False)
        assert queue_update_count(scenario) == count + 1
        items = scenario.request("queue.read", session_id=native)["items"]
        if action == "remove":
            assert items == []
        else:
            edited, = items
            assert edited["id"] == item and edited["rpcId"] == queued["rpcId"]
            if action == "edit":
                assert edited["content"] == [{"type": "text", "text": "replacement fixture"}]
            else:
                assert edited["placement"] == "steering"

        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
            pending, = device.call("operation", "list")["pending_commands"]
            request, command = pending["request_id"], pending["command_id"]
            assert queue_journal_state(scenario, command) == [("admitted",)]
        else:
            assert code == 0
            receipt = envelopes[-1]["data"]["command"]
            request, command = receipt["request_id"], receipt["command_id"]
            assert queue_journal_state(scenario, command) == [("confirmed",)]
            # Force the CLI to recover from the Host instead of its confirmed cache entry.
            with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
                assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request,)).rowcount == 1

        scenario.restart_source()
        assert queue_update_count(scenario) == count + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["command_id"] == command
        assert queue_update_count(scenario) == count + 1


def assert_question_result(scenario, native, phase, batch):
    if phase == "open":
        assert question_tool_result(scenario, native)["answers"] == [
            {"id": "q1", "selected": ["Yes"]},
        ]
        assert scenario.request("question.list", session_id=native)["items"] == []
    else:
        items = scenario.request("question.list", session_id=native, normalize_admission=True)["items"]
        queued, = items
        assert queued["state"] == "reply_queued" and not queued["answerable"]
        assert queued["version"] > batch["version"]


def check_question_result_recovery(
    phase, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native answer remains single-shot when Host terminal persistence or notification fails."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        batch = start_tool_question(scenario, device, session, native, phase)
        answer = scenario.directory / "gx-question-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        command = "gx-question-answer"
        args = (*guarded_answer_args(session, batch, answer), "--command-id", command)
        before = native_answer_count(scenario, phase)
        if fault == "journal":
            with fault_command_result(scenario, fault, "answer_question"):
                code, envelopes = device.invoke(*args, success=False)
                assert_question_result(scenario, native, phase, batch)
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
            pending = device.call("operation", "list")["pending_commands"]
            assert len(pending) == 1
            request, receipt = pending[0]["request_id"], None
        else:
            scenario.owner("drop_command_reply", command_id=command)
            with ThreadPoolExecutor(max_workers=1) as executor:
                answer_result = executor.submit(device.invoke, *args, success=False)
                wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
                assert_question_result(scenario, native, phase, batch)
                code, envelopes = answer_result.result(timeout=60)
            assert code == 0
            receipt = envelopes[-1]["data"]
            expected = "QUESTION_SETTLED" if phase == "open" else "QUESTION_REPLY_QUEUED"
            assert receipt["question_receipt"] == {"batch_id": batch["batch_id"], "phase": expected}
            assert receipt["command_id"] == command
            request = receipt["request_id"]
            with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
                assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request,)).rowcount == 1
        assert native_answer_count(scenario, phase) == before + 1
        with closing(sqlite3.connect(scenario.hub_database)) as db:
            assert db.execute("SELECT state FROM journal WHERE kind = 'answer_question'").fetchall() == [
                ("admitted" if fault == "journal" else "confirmed",),
            ]

        scenario.model.release.set()
        scenario.restart_source()
        assert native_answer_count(scenario, phase) == before + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["command_id"] == command
            assert envelopes[-1]["data"]["question_receipt"] == receipt["question_receipt"]
        assert native_answer_count(scenario, phase) == before + 1
    finally:
        scenario.model.release.set()


def check_approval_result_recovery(fault, scenario, device, session):
    """A settled native approval has one protected effect across Host recovery."""
    native = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    assert scenario.approval_facts() == []
    args = (
        "session", "approval", "approve", approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]),
    )
    with fault_command_result(scenario, fault, "approve"):
        code, envelopes = device.invoke(*args, success=False)
    scenario.wait_for_idle(native)
    original_effect = [{"decision": "allowed-once", "effect": True}]
    assert scenario.approval_facts() == original_effect
    assert device.approvals(session) == []
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        pending, = device.call("operation", "list")["pending_commands"]
        request_id, command_id = pending["request_id"], pending["command_id"]
    else:
        assert code == 0
        receipt = envelopes[-1]["data"]
        assert receipt["status"] == "succeeded"
        request_id, command_id = receipt["request_id"], receipt["command_id"]
        forget_command_receipt(device, request_id)
    # Keep the same DSH instance, as the original fault affects the Host
    # journal and result path. Its native effect tally stays live across recovery.
    scenario.plugin.close()
    scenario.start_plugin()
    code, envelopes = device.invoke("operation", "recover", request_id, success=False)
    if fault == "journal":
        assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    else:
        assert code == 0 and envelopes[-1]["data"]["status"] == "succeeded"
        assert envelopes[-1]["data"]["command_id"] == command_id
    assert scenario.approval_facts() == original_effect
    assert device.approvals(session) == []
