"""QMQ question lifecycle: phases, pagination cursors, content budgets and reads."""

import pytest

pytestmark = pytest.mark.chain


@pytest.mark.source_question_probe
@pytest.mark.description("Question content with Unicode, newlines and tabs round-trips without loss.")
def test_question_unicode_content_round_trips(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    text = "第一行\n第二行\t😀 café  "
    try:
        scenario.start_question(device, session, [{"id": "q1", "question": text, "options": [{"label": "Yes"}]}])
        batch, = device.call("session", "question", "list", "--session", session)["batches"]
        question, = batch["questions"]
        assert question["id"] == "q1" and question["question"] == text
        assert len(text.encode("utf-8")) > len(text)
    finally:
        scenario.model.release.set()


@pytest.mark.description("Adding or answering a batch mid-pagination never turns a valid cursor into a conflict.")
@pytest.mark.relay_directory
def test_question_pagination_survives_source_changes(scenario, paired_device, session_id):
    scenario.dsh.process.control("request_question_pages", session_id=session_id)
    first = paired_device.call("session", "question", "list", "--session", session_id)
    assert len(first["batches"]) == 1 and first["next_cursor"]
    cursor = first["next_cursor"]

    # A new batch appears after the delivered anchor.
    scenario.dsh.process.control("append_question_page", session_id=session_id, text="third")
    second = paired_device.call("session", "question", "list", "--session", session_id, "--cursor", cursor)
    assert len(second["batches"]) == 1 and second["next_cursor"]
    third = paired_device.call("session", "question", "list", "--session", session_id, "--cursor", second["next_cursor"])
    assert len(third["batches"]) == 1 and not third["next_cursor"]

    # The delivered anchor is answered/removed: the recorded successor resumes.
    scenario.dsh.process.control("remove_question_page", session_id=session_id, text="first")
    resumed = paired_device.call("session", "question", "list", "--session", session_id, "--cursor", cursor)
    assert len(resumed["batches"]) == 1
    assert resumed["batches"][0]["phase"] == "QUESTION_CONTINUED"
    assert resumed["next_cursor"]


@pytest.mark.description("A question pagination cursor continues paging across a Host restart.")
@pytest.mark.relay_directory
def test_question_pagination_cursor_survives_plugin_restart(scenario, paired_device, session_id):
    scenario.dsh.process.control("request_question_pages", session_id=session_id)
    first = paired_device.call("session", "question", "list", "--session", session_id)
    assert first["next_cursor"]
    # The pager key is persisted in the Host state store; a restarted plugin
    # must authenticate the old cursor instead of reporting a conflict.
    scenario.plugin.close()
    scenario.start_plugin()
    second = paired_device.call("session", "question", "list", "--session", session_id, "--cursor", first["next_cursor"])
    assert len(second["batches"]) == 1
    assert second["batches"][0]["batch_id"] != first["batches"][0]["batch_id"]


@pytest.mark.description("An online Host without question support exits 9 while an offline Host exits 5.")
def test_question_read_distinguishes_unsupported_from_offline(scenario, paired_device, session_id):
    paired_device.sessions(scenario.host)
    assert scenario.dsh.process.control("set_questions_enabled", session_id=session_id, text=False)
    code, values = paired_device.invoke("session", "question", "list", "--session", session_id, success=False)
    assert code == 9
    assert values[-1]["error"]["code"] == "unsupported_capability"
    # Restoring support proves the previous failure was the capability, not a
    # connectivity problem.
    assert scenario.dsh.process.control("set_questions_enabled", session_id=session_id, text=True)
    assert paired_device.call("session", "question", "list", "--session", session_id)["batches"] == []
    # An offline Host is a separate, retryable class.
    scenario.plugin.close()
    code, values = paired_device.invoke("session", "question", "list", "--session", session_id, success=False)
    assert code == 5
    assert values[-1]["error"]["code"] == "host_offline"
