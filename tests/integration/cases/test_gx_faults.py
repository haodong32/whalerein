"""GX-04 isolated encrypted mutation recovery under a Host journal fault."""

import sqlite3
import uuid
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import pytest
from environment import wait
from native_input_recovery import check_approval_result_recovery, check_question_result_recovery, check_queue_result_recovery
from native_mutation_recovery import (
    check_creation_journal_failure,
    check_creation_notification_loss,
    check_delivery_result_recovery,
    check_fork_result_recovery,
    check_interrupt_result_recovery,
    check_model_result_recovery,
)

pytestmark = pytest.mark.chain


_OPERATIONS = [
    ("create", "executeHost"), ("fork", "forkSession"), ("send", "sendUserMessage"),
    ("interrupt", "interrupt"), ("model", "selectSessionModel"),
    ("queue_edit", "updatePendingQueue"), ("queue_remove", "updatePendingQueue"),
    ("queue_promote", "updatePendingQueue"), ("question_open", "answerOpenQuestion"),
    ("question_continued", "answerContinuedQuestion"), ("approval", "resolveApproval"),
]


def _mutation_marks(operation, fault):
    marks = [pytest.mark.description(f"A native {operation} with a {fault} fault recovers without a second source mutation.")]
    if operation == "approval":
        marks.append(pytest.mark.source_approval_probe)
    elif operation.startswith("question_"):
        marks.extend((pytest.mark.timed_questions, pytest.mark.source_question_probe))
    return marks


_SIMPLE = {
    "fork": check_fork_result_recovery,
    "interrupt": check_interrupt_result_recovery,
    "model": check_model_result_recovery,
    "approval": check_approval_result_recovery,
}
_QUEUE = {"queue_edit": "edit", "queue_remove": "remove", "queue_promote": "steer"}


@pytest.mark.capture_delivery_replay
@pytest.mark.source_operation_counter
@pytest.mark.parametrize("operation,source_method,fault", [
    pytest.param(operation, source_method, fault, marks=_mutation_marks(operation, fault))
    for operation, source_method in _OPERATIONS for fault in ("journal", "notification")
])
def test_gx04_fake_mutation_recovery(operation, source_method, fault, rust_scenario, rust_paired_device, request):
    """The original recovery matrix exercises real native mutations through the Rust Host."""
    # Keep the original source_method parameter in collected IDs.
    assert (operation, source_method) in _OPERATIONS
    if operation == "create":
        recover = check_creation_journal_failure if fault == "journal" else check_creation_notification_loss
        recover(rust_scenario, rust_paired_device)
        return
    session = request.getfixturevalue("rust_session_id")
    target = (rust_scenario, rust_paired_device, session)
    if operation in _SIMPLE:
        _SIMPLE[operation](fault, *target)
    elif operation in _QUEUE:
        check_queue_result_recovery(_QUEUE[operation], fault, *target)
    elif operation == "send":
        check_delivery_result_recovery("start-if-idle", fault, *target)
    else:
        phase = {"question_open": "open", "question_continued": "continued"}[operation]
        check_question_result_recovery(phase, fault, *target)


@pytest.mark.source_create_counter
def test_gx04_fake_lost_create_receipt_recovers_same_identity(rust_scenario, rust_paired_device):
    """A dropped Rust Host result recovers the same native create receipt without reopening the source."""
    scenario, device = rust_scenario, rust_paired_device
    assert scenario.native_sessions() == [] and scenario.source_create_calls() == 0
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_suffix(".hold-create")
    gate.touch(exist_ok=False)
    with ThreadPoolExecutor(max_workers=1) as executor:
        creation = executor.submit(device.call, "session", "create", "--host", scenario.host)
        try:
            wait(lambda: "create-held" in counters.read_text().splitlines(), timeout=15, process=scenario.source_process)
            with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as journal:
                (command,), = journal.execute(
                    "SELECT operation_id FROM journal WHERE kind = 'create_session' AND state = 'admitted'"
                ).fetchall()
            scenario.owner("drop_command_reply", command_id=command)
        finally:
            gate.unlink(missing_ok=True)
        result = creation.result(timeout=40)
    wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
    receipt = result["lifecycle_receipt"]
    session = receipt["session_id"]
    assert result["status"] == "succeeded" and receipt["disposition"] == "READY" and session
    assert receipt["operation_id"] == command
    native = scenario.only_native_session()
    assert scenario.source_create_calls() == 1
    assert {row["session_id"] for row in device.sessions(scenario.host)} == {session}
    with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
        assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (result["request_id"],)).rowcount == 1
    scenario.restart_source()
    recovered = device.call("operation", "recover", result["request_id"])["lifecycle_receipt"]
    assert recovered == receipt
    assert scenario.only_native_session() == native
    assert scenario.source_create_calls() == 1 and scenario.model.calls == 0
