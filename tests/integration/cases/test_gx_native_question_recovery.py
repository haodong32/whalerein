"""GX-04 native question response recovery across isolated result faults."""

import json
import sqlite3
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager

import pytest
from environment import wait

from cases.test_native_dsh_questions import (
    continued_question,
    guarded_answer_args,
    question_tool_result,
)

pytestmark = pytest.mark.__getattr__("native-dsh")


@contextmanager
def fail_terminal_question_commit(scenario):
    # Fail after native admission. Keep the original intent durable so
    # recovery can distinguish an unproven result from an unissued command.
    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=rw", uri=True)) as db:
        db.execute("""
            CREATE TRIGGER fixture_question_commit_fault BEFORE UPDATE OF state ON journal
            WHEN NEW.kind = 'answer_question' AND NEW.state = 'confirmed'
            BEGIN SELECT RAISE(ABORT, 'fixture question journal failure'); END
        """)
        try:
            yield
        finally:
            db.execute("DROP TRIGGER fixture_question_commit_fault")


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


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.parametrize("phase,fault", [
    pytest.param(phase, fault, marks=pytest.mark.description(
        f"A native {phase} answer under {fault} recovers without another source answer."
    ))
    for phase in ("open", "continued") for fault in ("journal", "notification")
])
def test_gx04_native_question_answers_recover_without_replay(
    phase, fault, rust_scenario, rust_paired_device, rust_session_id,
):
    """A native answer remains single-shot when Host terminal persistence or notification fails."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    source_count = scenario.directory / "source" / "question-probe.answer-calls"

    def count_answer_calls():
        return source_count.read_text().splitlines().count(phase) if source_count.exists() else 0

    scenario.model.plan("question-held" if phase == "open" else "question", hold=True)
    device.send_confirmed(session, "synthetic question recovery", delivery="start-if-idle")
    try:
        if phase == "open":
            wait(lambda: scenario.request("question.list", session_id=native)["items"], timeout=15)
        else:
            wait(lambda: scenario.model.calls >= 2 and continued_question(scenario, native), timeout=15)
        batch, = device.call("session", "question", "list", session)["batches"]
        expected_phase = "QUESTION_OPEN" if phase == "open" else "QUESTION_CONTINUED"
        assert batch["answerable"] and batch["phase"] == expected_phase
        answer = scenario.directory / "gx-question-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        command = "gx-question-answer"
        args = (*guarded_answer_args(session, batch, answer), "--command-id", command)
        before = count_answer_calls()
        if fault == "journal":
            with fail_terminal_question_commit(scenario):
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
        assert count_answer_calls() == before + 1
        with closing(sqlite3.connect(scenario.hub_database)) as db:
            assert db.execute("SELECT state FROM journal WHERE kind = 'answer_question'").fetchall() == [
                ("admitted" if fault == "journal" else "confirmed",),
            ]

        scenario.model.release.set()
        scenario.restart_source()
        assert count_answer_calls() == before + 1
        code, envelopes = device.invoke("operation", "recover", request, success=False)
        if fault == "journal":
            assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
        else:
            assert code == 0 and envelopes[-1]["data"]["command_id"] == command
            assert envelopes[-1]["data"]["question_receipt"] == receipt["question_receipt"]
        assert count_answer_calls() == before + 1
    finally:
        scenario.model.release.set()
