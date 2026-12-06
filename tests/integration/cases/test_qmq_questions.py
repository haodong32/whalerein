"""QMQ question lifecycle: phases, pagination cursors, content budgets and reads."""

import json

import pytest
from environment import wait

from cases.test_native_dsh_questions import guarded_answer_args

pytestmark = pytest.mark.chain


@pytest.mark.source_question_probe
@pytest.mark.description("Question content with Unicode, newlines and tabs round-trips without loss.")
def test_question_unicode_content_round_trips(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    text = "第一行\n第二行\t😀 café  "
    try:
        scenario.start_question(device, session, [{"id": "q1", "question": text, "options": [{"label": "Yes"}]}])
        batch, = device.call("session", "question", "list", session)["batches"]
        question, = batch["questions"]
        assert question["id"] == "q1" and question["question"] == text
        assert len(text.encode("utf-8")) > len(text)
    finally:
        scenario.model.release.set()


def continued_page_question(scenario, device, session, native, name, padding=21_000):
    # Two real projected batches exceed the Host's content budget, while each
    # one still fits a page and the source RPC response remains below its limit.
    prompt = f"{name} " + "x" * padding
    scenario.model.plan("question", question_prompt=prompt, tool_call_id=f"page-fixture-{name}")
    device.send_confirmed(session, "synthetic question page", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    wait(
        lambda: any(
            item["state"] == "continued" and item["call_id"] == f"page-fixture-{name}"
            for item in scenario.request("question.list", session_id=native)["items"]
        ),
        timeout=15,
    )
    scenario.wait_for_idle(native)
    return prompt


def listed_page(device, session, prompt, cursor=None):
    args = ("session", "question", "list", session)
    page = device.call(*args, "--cursor", cursor) if cursor else device.call(*args)
    batch, = page["batches"]
    question, = batch["questions"]
    assert batch["phase"] == "QUESTION_CONTINUED" and batch["answerable"]
    assert question["question"] == prompt
    return page


@pytest.mark.description("Adding or answering a batch mid-pagination never turns a valid cursor into a conflict.")
@pytest.mark.timed_questions
@pytest.mark.relay_directory
def test_question_pagination_survives_source_changes(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first_prompt = continued_page_question(scenario, device, session, native, "first")
    second_prompt = continued_page_question(scenario, device, session, native, "second")
    first = listed_page(device, session, first_prompt)
    cursor = first["next_cursor"]
    assert cursor and not first["complete"]

    third_prompt = continued_page_question(scenario, device, session, native, "third")
    second = listed_page(device, session, second_prompt, cursor)
    assert second["next_cursor"] and not second["complete"]
    third = listed_page(device, session, third_prompt, second["next_cursor"])
    assert not third.get("next_cursor") and third["complete"]
    assert third["stamp"] == second["stamp"] != first["stamp"]

    answer = scenario.directory / "page-answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    args = guarded_answer_args(session, first["batches"][0], answer)
    assert device.call(*args)["question_receipt"]["phase"] == "QUESTION_REPLY_QUEUED"
    # Drive the Agent to process the reply and prove the source really removed
    # the delivered anchor before asking the Host to resume the old cursor.
    scenario.model.plan()
    device.send_confirmed(session, "synthetic settle page", delivery="enqueue-after-run")
    wait(
        lambda: len(scenario.request("question.list", session_id=native)["items"]) == 2,
        timeout=15,
    )
    resumed = listed_page(device, session, second_prompt, cursor)
    assert resumed["batches"][0]["batch_id"] == second["batches"][0]["batch_id"]
    assert resumed["next_cursor"] and resumed["stamp"] != second["stamp"]


@pytest.mark.description("A question pagination cursor continues paging across a Host restart.")
@pytest.mark.timed_questions
@pytest.mark.relay_directory
def test_question_pagination_cursor_survives_plugin_restart(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first_prompt = continued_page_question(scenario, device, session, native, "first")
    second_prompt = continued_page_question(scenario, device, session, native, "second")
    first = listed_page(device, session, first_prompt)
    cursor = first["next_cursor"]
    assert cursor

    # Hold the App Server and Host identity constant while discarding the
    # entire Rust Host process and its in-memory state.
    scenario.plugin.close()
    scenario.start_plugin()
    second = listed_page(device, session, second_prompt, cursor)
    assert second["complete"] and second["stamp"] == first["stamp"]
    assert second["batches"][0]["batch_id"] != first["batches"][0]["batch_id"]
    other = scenario.pair("other-client")
    assert listed_page(other, session, first_prompt)["batches"] == first["batches"]
    midpoint = len(cursor) // 2
    changed = "A" if cursor[midpoint] != "A" else "B"
    tampered = cursor[:midpoint] + changed + cursor[midpoint + 1:]
    for reader, token in [(other, cursor), (device, tampered)]:
        code, envelopes = reader.invoke("session", "question", "list", session, "--cursor", token, success=False)
        assert code == 2 and envelopes[-1]["error"]["code"] == "invalid_argument"


@pytest.mark.source_model_probe("questions-unavailable")
@pytest.mark.description("An online Host without question support exits 9 while an offline Host exits 5.")
def test_question_read_distinguishes_unsupported_from_offline(rust_scenario, rust_paired_device, rust_session_id):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    assert device.sessions(scenario.host)
    args = ("session", "question", "list", session)
    code, values = device.invoke(*args, success=False)
    assert code == 9 and values[-1]["error"]["code"] == "unsupported_capability"

    # Reattach the same profile with native projections available. The
    # restarted App Server now advertises its question methods.
    (scenario.directory / "source" / "model-facts.enable-projections").touch(exist_ok=False)
    scenario.restart_source()
    assert device.call(*args)["batches"] == []

    scenario.plugin.close()
    code, values = device.invoke(*args, success=False)
    assert code == 5 and values[-1]["error"]["code"] == "host_offline"
