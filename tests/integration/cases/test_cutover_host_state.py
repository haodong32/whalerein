"""Host restart preserves the paired device, question cursor and answer journal."""

from __future__ import annotations

import json
import sqlite3
from contextlib import closing

import pytest

from environment import wait
from native_question_helpers import (
    continued_page_question, guarded_answer_args, listed_page, native_answer_count, start_tool_question,
)

pytestmark = pytest.mark.chain


def _host_grant(scenario, device):
    with closing(sqlite3.connect(scenario.hub_database)) as db:
        return db.execute(
            "SELECT grant_id, public_key FROM grants WHERE device_id=? AND revoked_at IS NULL",
            (device.identity["device_id"],),
        ).fetchone()


@pytest.mark.relay_directory
@pytest.mark.timed_questions
@pytest.mark.description(
    "When the old Host artifact stops and the current artifact starts against retained state, host identity, peer pins, question pager key and Source session identity survive without re-pairing."
)
def test_cutover_retains_host_identity_pins_and_pager_key(
    rust_scenario, rust_paired_device, rust_session_id,
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first_prompt = continued_page_question(scenario, device, session, native, "first")
    second_prompt = continued_page_question(scenario, device, session, native, "second")
    first = listed_page(device, session, first_prompt)
    cursor = first["next_cursor"]
    assert cursor
    fingerprint = next(row["fingerprint"] for row in device.hosts() if row["host_id"] == scenario.host)
    peer = _host_grant(scenario, device)
    assert fingerprint and peer and all(peer)

    watcher = device.start_watch("session", "watch", session, "--timeout", "60")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        old_watch, = scenario.owner("active_watch_heads")
        scenario.plugin.close()
    finally:
        watcher.close()
    scenario.start_plugin()
    assert scenario.owner("active_watch_heads") == []
    wait(lambda: any(
        row["host_id"] == scenario.host and row["online"] for row in device.hosts()
    ), timeout=25)
    assert next(row["fingerprint"] for row in device.hosts() if row["host_id"] == scenario.host) == fingerprint
    assert _host_grant(scenario, device) == peer
    assert any(entry["session_id"] == session for entry in device.sessions(scenario.host))

    watcher = device.start_watch("session", "watch", session, "--timeout", "60")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        replacement, = scenario.owner("active_watch_heads")
        assert replacement[0] != old_watch[0]
        second = listed_page(device, session, second_prompt, cursor)
        assert second["complete"] and second["stamp"] == first["stamp"]
        assert second["batches"][0]["session_id"] == session

        # The visible generation comes before the sealed continuation. An
        # obsolete generation must tell the caller to start from page one.
        obsolete = ("A" if cursor[0] != "A" else "B") + cursor[1:]
        code, values = device.invoke("session", "question", "list", session, "--cursor", obsolete, success=False)
        assert code == 8 and values[-1]["error"]["code"] == "snapshot_required"
    finally:
        watcher.close()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
@pytest.mark.description(
    "When a settled answer is retained through the cutover, the new Host artifact recovers its original command identity without invoking the native source again."
)
def test_cutover_does_not_replay_a_settled_answer(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()

    def journal_row(command_id):
        with closing(sqlite3.connect(scenario.hub_database)) as db:
            return db.execute(
                "SELECT state, digest, grant_id FROM journal WHERE operation_id=? AND kind='answer_question'",
                (command_id,),
            ).fetchone()

    try:
        batch = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "cutover-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        receipt = device.call(*guarded_answer_args(session, batch, answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert native_answer_count(scenario, "open") == 1
        retained = journal_row(receipt["command_id"])
        assert retained and retained[0] == "confirmed"

        scenario.plugin.close()
        scenario.start_plugin()
        assert journal_row(receipt["command_id"]) == retained
        request = receipt["request_id"]
        with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
            assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request,)).rowcount == 1
        recovered = device.call("operation", "recover", request)
        assert recovered["command_id"] == receipt["command_id"]
        assert recovered["question_receipt"] == receipt["question_receipt"]
        assert native_answer_count(scenario, "open") == 1
    finally:
        scenario.model.release.set()
