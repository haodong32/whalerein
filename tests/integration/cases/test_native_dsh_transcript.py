"""Native DSH integration scenarios for transcript."""

from subprocess import CalledProcessError
import hashlib
import json

import pytest

from environment import wait
from native_history_helpers import public_cut_facts, public_history_page

pytestmark = pytest.mark.__getattr__("native-dsh")


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def _facts(scenario, kind):
    return [
        json.loads(line)
        for line in (scenario.directory / "source" / f"transcript.{kind}").read_text(encoding="utf-8").splitlines()
    ]


@pytest.mark.native_reasoning
@pytest.mark.source_transcript_probe
def test_w8_reasoning_interleaved_blocks(rust_scenario, rust_paired_device, rust_session_id):
    """Native reasoning and text keep their original block order and distinct stream indices."""
    scenario = rust_scenario
    history = _source_turn(scenario, rust_paired_device, rust_session_id, "interleaved")
    header = _source_events(history, "request/header")[-1]["data"]["header"]["config"]
    assert header["reasoningEffort"] == "high" and header.get("thinking") is None
    assistant = _source_events(history, "assistant/message")[-1]["data"]
    blocks = assistant["message"]["content"]
    assert [block["type"] for block in blocks] == ["reasoning", "text"]
    assert [digest(block["text"]) for block in blocks] == [
        digest("native reasoning"), digest("native fixture response"),
    ]
    assert not assistant.get("interrupted")
    frames = _facts(scenario, "frames")
    reasoning = next(frame for frame in frames if frame["kind"] == "reasoning-delta")
    text = next(frame for frame in frames if frame["kind"] == "text-delta")
    assert reasoning["index"] != text["index"]
    assert {frame["block"] for frame in frames if frame["block"]} == {"reasoning", "text"}
    assert "native reasoning" not in json.dumps(frames) and "fixture response" not in json.dumps(frames)


def _source_turn(scenario, device, session, kind="text"):
    """Wait for a native turn to commit before inspecting the App Server log."""
    native_id = scenario.only_native_session()
    scenario.model.plan(kind)
    device.send_confirmed(session, "synthetic transcript turn", delivery="start-if-idle")

    def history():
        return scenario.request("session.history", session_id=native_id)["events"]

    wait(lambda: any(event["type"] == "turn/end" for event in history()), timeout=35)
    return history()


def _source_events(history, kind):
    return [event for event in history if event["type"] == kind]


def test_w8_reasoning_disabled_is_text_only(rust_scenario, rust_paired_device, rust_session_id):
    """A turn with reasoning disabled commits only a text block."""
    history = _source_turn(rust_scenario, rust_paired_device, rust_session_id)
    header = _source_events(history, "request/header")[-1]["data"]["header"]["config"]
    assert header["reasoningEffort"] == "off"
    assert header.get("thinking") is None
    blocks = _source_events(history, "assistant/message")[-1]["data"]["message"]["content"]
    assert [block["type"] for block in blocks] == ["text"]
    assert digest(blocks[0]["text"]) == digest("native fixture response")


@pytest.mark.source_transcript_probe
def test_w8_block_end_correction_is_authoritative(rust_scenario):
    """The pinned native assembler takes corrected block-end text and ignores later deltas."""
    result, = _facts(rust_scenario, "assembler")
    assert result["corrected"] == [{"type": "text", "textDigest": digest("native corrected block")}]
    assert result["ordered"] == [
        {"type": "reasoning", "textDigest": digest("native reasoning")},
        {"type": "text", "textDigest": digest("native answer")},
    ]


@pytest.mark.source_transcript_probe
def test_w8_tool_parallel_out_of_order_and_failure(rust_scenario, rust_paired_device, rust_session_id):
    """Parallel native tool effects overlap while the source commits their results in model order."""
    scenario = rust_scenario
    history = _source_turn(scenario, rust_paired_device, rust_session_id, "tool-parallel")
    calls = {event["data"]["name"]: event["data"]["callId"] for event in _source_events(history, "tool/call")}
    assert set(calls) == {"native_fixture_parallel_a", "native_fixture_parallel_b"}
    results = _source_events(history, "tool/result")
    assert len(results) == 2
    first, second = [event["data"]["message"] for event in results]
    assert first["source"]["callId"] == calls["native_fixture_parallel_a"] and not first.get("isError")
    assert second["source"]["callId"] == calls["native_fixture_parallel_b"] and second["isError"]
    overlap = {row["tool"]: row for row in _facts(scenario, "tools")}
    assert set(overlap) == {"a", "b"}
    assert overlap["a"]["started"] <= overlap["b"]["started"] < overlap["a"]["finished"]
    assert _source_events(history, "assistant/message")[-1]["seq"] > results[-1]["seq"]
    frames = _facts(scenario, "frames")
    assert any(frame["kind"] == "tool-call-delta" for frame in frames)
    assert not any("progress" in event["type"] for event in history)
    assert "native fixture failure" not in json.dumps({"overlap": overlap, "frames": frames})


def _attachment_refs(history):
    tool, = _source_events(history, "tool/result")
    content = tool["data"]["message"]["content"]
    return {block["type"]: block["attachment"] for block in content if block["type"] in ("image", "file")}


def _attachment_read(scenario, native, reference):
    return scenario.request("fixture.read-attachment", session_id=native, attachment_ref=reference)


def _transcript_action(scenario, native, kind, **fields):
    marker = scenario.directory / "source" / "transcript.action"
    marker.write_text(json.dumps({"kind": kind, **fields}), encoding="utf-8")
    scenario.request("session.state", session_id=native)


@pytest.mark.source_transcript_probe
def test_w8_tool_result_attachment_hot_and_cold(rust_scenario, rust_paired_device, rust_session_id):
    """Stored image and exact file bytes resolve from hot and cold native history."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    hot = _attachment_refs(_source_turn(scenario, rust_paired_device, rust_session_id, "tool-attachment"))
    assert set(hot) == {"image", "file"}
    assert scenario.request("session.state", session_id=native)["state"]["active"]
    image = _attachment_read(scenario, native, hot["image"])
    assert image["media_type"] == "image/png" and image["bytes"] == hot["image"]["bytes"] > 0
    file = _attachment_read(scenario, native, hot["file"])
    assert file["bytes"] == hot["file"]["bytes"] > 0
    assert file["digest"] == digest("whalerein native fixture file bytes")
    scenario.restart_source()
    assert not scenario.request("session.state", session_id=native)["state"]["active"]
    cold = _attachment_refs(scenario.request("session.history", session_id=native)["events"])
    assert cold == hot
    assert _attachment_read(scenario, native, cold["image"]) == image
    assert _attachment_read(scenario, native, cold["file"]) == file


@pytest.mark.source_transcript_probe
def test_w8_attachment_empty_and_exact_file(rust_scenario, rust_session_id):
    """A native empty file has no nonempty chunks; another file reads back byte-identical."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    _transcript_action(scenario, native, "store")
    refs, = _facts(scenario, "stored")
    empty = _attachment_read(scenario, native, refs["empty"])
    assert refs["empty"]["bytes"] == empty["bytes"] == empty["chunks"] == 0
    assert empty["digest"] == digest("")
    exact = _attachment_read(scenario, native, refs["exact"])
    assert exact["bytes"] == refs["exact"]["bytes"] == len(b"native exact fixture bytes")
    assert exact["chunks"] > 1 and exact["digest"] == digest("native exact fixture bytes")


@pytest.mark.source_transcript_probe
def test_w8_attachment_deleted_source_fails_closed(rust_scenario, rust_paired_device, rust_session_id):
    """Deleting the committed attachment blobs leaves their references unreadable."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    refs = _attachment_refs(_source_turn(scenario, rust_paired_device, rust_session_id, "tool-attachment"))
    assert set(refs) == {"image", "file"}
    assert all(_attachment_read(scenario, native, ref)["bytes"] > 0 for ref in refs.values())
    _transcript_action(scenario, native, "remove", **refs)
    assert _facts(scenario, "removed") == [{"image": True, "file": True}]
    assert _attachment_refs(scenario.request("session.history", session_id=native)["events"]) == refs
    for reference in refs.values():
        with pytest.raises(CalledProcessError) as failure:
            _attachment_read(scenario, native, reference)
        assert "probe failed: -32002 " in failure.value.stderr


@pytest.mark.source_transcript_probe
def test_w8_context_authorship_shapes(rust_scenario, rust_paired_device, rust_session_id):
    """Native context retains its source metadata and never becomes publicly authored text."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    _source_turn(scenario, device, session)
    _transcript_action(scenario, native, "context-inbox")
    device.send_confirmed(session, "synthetic follow-up", delivery="start-if-idle")
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    _transcript_action(scenario, native, "context-history")
    history = scenario.request("session.history", session_id=native)["events"]
    authors = [event["data"].get("source", {}) for event in _source_events(history, "user/message")]
    assert {"user", "fixture-unknown-context", None} <= {author.get("kind") for author in authors}
    assert any(author.get("kind") == "time-context" and author.get("form") == "snapshot" for author in authors)
    systems = _source_events(history, "system/message")
    assert systems and systems[0]["data"]["message"]["source"]["kind"] == "system-prompt"
    assert all(author.get("kind") != "system-prompt" for author in authors)

    public = device.history(session)["messages"]
    omissions = [block for message in public if message["role"] == "NOTICE" for block in message["blocks"]]
    assert omissions
    if "synthetic unclassified context" in json.dumps(public) or "synthetic time context" in json.dumps(public):
        pytest.fail("Unauthored native content escaped the public transcript", pytrace=False)


def test_w8_max_tokens_turn_notice(rust_scenario, rust_paired_device, rust_session_id):
    """A provider output cap commits the partial response with the native max-tokens reason."""
    history = _source_turn(rust_scenario, rust_paired_device, rust_session_id, "max-tokens")
    end = _source_events(history, "turn/end")[-1]["data"]
    assert end["reason"]["kind"] == "max-tokens"
    blocks = _source_events(history, "assistant/message")[-1]["data"]["message"]["content"]
    assert [block["type"] for block in blocks] == ["text"]
    assert digest(blocks[0]["text"]) == digest("native fixture partial")


def test_w8_model_retry_lifecycle(rust_scenario, rust_paired_device, rust_session_id):
    """A retryable provider failure records the retry and commits one final assistant response."""
    history = _source_turn(rust_scenario, rust_paired_device, rust_session_id, "retry")
    scheduled, = _source_events(history, "llm/retry")
    started, = _source_events(history, "llm/retry-started")
    retry = scheduled["data"]
    assert retry["retry"] == started["data"]["retry"] == 1
    assert retry["retryId"] == started["data"]["retryId"]
    assert retry["mode"] == "normal" and retry["maxRetries"] >= 1
    assert retry["delayMs"] > 0 and retry["failure"]["code"]
    assert started["seq"] > scheduled["seq"]
    assistant, = _source_events(history, "assistant/message")
    assert assistant["seq"] > started["seq"]
    assert _source_events(history, "turn/end")[-1]["data"]["reason"]["kind"] == "completed"


def _command_history(scenario, native, *, turns=0):
    facts_file = scenario.directory / "source" / "transcript.commands"
    _transcript_action(scenario, native, "compact", turns=turns)
    wait(facts_file.is_file, timeout=95, process=scenario.source_process)
    facts, = _facts(scenario, "commands")
    assert facts["seeded"] == turns * 6 and facts["failure"] == "error" and facts["success"] == "success"
    page = scenario.request("session.history", session_id=native, after_seq=facts["before"], limit=100)
    assert not page["has_more"]
    records = page["events"]
    runs = _source_events(records, "command/run")
    finished = _source_events(records, "command/done")
    assert [event["data"]["name"] for event in runs] == ["compact", "compact"]
    assert len(finished) == 2
    assert runs[0]["seq"] < finished[0]["seq"] < runs[1]["seq"] < finished[1]["seq"]
    return records


def _exact_native_event(scenario, native, sequence):
    page = scenario.request(
        "session.history", session_id=native, after_seq=sequence - 1, through_seq=sequence, limit=1,
    )
    assert not page["has_more"]
    event, = page["events"]
    assert event["seq"] == sequence
    return event


@pytest.mark.source_transcript_probe
def test_w8_command_lifecycle_and_missing_predecessor(rust_scenario, rust_session_id):
    """Native slash-command settlement can be read without its preceding run."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    history = _command_history(scenario, native)
    done, *_ = _source_events(history, "command/done")
    assert _exact_native_event(scenario, native, done["seq"])["type"] == "command/done"


@pytest.mark.relay_directory
@pytest.mark.source_transcript_probe
@pytest.mark.source_history_gate
def test_w8_fixed_cut_history_beyond_former_tail(rust_scenario, rust_paired_device, rust_session_id):
    """Native and encrypted history traverse beyond the former 5,000-event tail at a fixed cut."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("bulk-tools")
    label = "native long history turn"
    assert scenario.request("fixture.source-turns", session_id=native, turns=30, label=label) == {"turns": 30}
    first = scenario.request("fixture.history-facts", session_id=native, limit=500)
    cut = first["head"]
    assert first["records"] > 0 and first["newest"] == cut and cut > 5_000
    # The 5,000-event check includes tool and control records. Request fewer
    # visible messages than there are user turns to force a public continuation.
    page_messages = 50
    cli_first = public_history_page(device, session, messages=page_messages)
    assert cli_first["source"] == "online"
    assert cli_first["messages"]
    assert not cli_first["complete"]
    assert cli_first["continuation"]

    for start in (0, 4_990, cut - 9):
        window = scenario.request(
            "session.history", session_id=native, after_seq=start - 1, through_seq=start + 9, limit=10,
        )
        assert [event["seq"] for event in window["events"]] == list(range(start, start + 10))
        assert not window["has_more"]

    gate = scenario.hold_history_reads()
    try:
        cancelled = scenario.request("fixture.cancel-history", session_id=native, through_seq=cut, limit=200)
        assert cancelled == {"aborted": True}
    finally:
        gate.unlink(missing_ok=True)

    later = "native long history append"
    scenario.model.plan("bulk-tools")
    receipt = device.send_confirmed(session, later, delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    scenario.wait_for_idle(native)
    assert scenario.model.calls == 2
    appended = scenario.request("session.history", session_id=native, after_seq=cut, limit=500)["events"]
    user, = [row["data"] for row in appended if row["type"] == "user/message"
             and row["data"].get("source", {}).get("kind") == "user"]
    assert user["source"]["rpcId"] == receipt["delivery_id"]
    assert any(row["type"] == "assistant/message" for row in appended)
    assert appended[-1]["type"] == "turn/end"
    native_page = {"limit": 10, "pages": 100}
    frozen = scenario.request("fixture.history-facts", session_id=native, through_seq=cut, **native_page)
    assert frozen["complete"] and frozen["oldest"] == 0 and frozen["newest"] == cut
    assert frozen["records"] == cut + 1 and frozen["max_page_bytes"] < frozen["staged_bytes"]
    moving = scenario.request("fixture.history-facts", session_id=native, **native_page)
    assert moving["complete"] and moving["oldest"] == 0 and moving["newest"] > cut
    assert moving["records"] == moving["newest"] + 1

    identities, prompts = public_cut_facts(device, session, cli_first, messages=page_messages)
    assert identities
    assert {digest(f"{label} {index}") for index in range(30)} <= prompts
    assert digest(later) not in prompts

    scenario.restart_source()
    assert not scenario.request("session.state", session_id=native)["state"]["active"]
    cold = scenario.request("fixture.history-facts", session_id=native, **native_page)
    assert cold == moving


def test_w8_interrupted_prefix_shape(rust_scenario, rust_paired_device, rust_session_id):
    """An interrupted turn commits the delivered prefix and an explicit aborted end."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    scenario.model.plan(hold=True)
    watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "45")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        device.send_confirmed(session, "synthetic interrupted turn", delivery="start-if-idle")
        watcher.wait(lambda value: value.get("data", {}).get("event", {}).get("type") == "preview",
                     timeout=18)
        device.interrupt(session)
        scenario.wait_for_idle(native_id)
    finally:
        scenario.model.release.set()
        watcher.close()
    history = scenario.request("session.history", session_id=native_id)["events"]
    assistant = _source_events(history, "assistant/message")[-1]["data"]
    assert assistant["interrupted"] is True
    blocks = assistant["message"]["content"]
    assert [block["type"] for block in blocks] == ["text"]
    assert digest(blocks[0]["text"].rstrip()) == digest("native")
    assert _source_events(history, "turn/end")[-1]["data"]["reason"]["kind"] == "aborted"


def test_w8_abandoned_attempt_shape(rust_scenario, rust_paired_device, rust_session_id):
    """A truncated stream keeps the failed native attempt without fabricating a committed message."""
    history = _source_turn(rust_scenario, rust_paired_device, rust_session_id, "attempt-error")
    attempts = _source_events(history, "assistant/attempt")
    assert attempts
    assert attempts[0]["data"]["stream"]
    hashes = {
        digest(block["text"])
        for event in _source_events(history, "assistant/message")
        for block in event["data"]["message"]["content"]
        if block["type"] == "text"
    }
    assert digest("native partial") not in hashes
    assert _source_events(history, "turn/end")[-1]["data"]["reason"]["kind"] in {"completed", "error"}


@pytest.mark.native_compaction
@pytest.mark.source_transcript_probe
def test_w8_compaction_lifecycle_and_missing_summary(rust_scenario, rust_paired_device, rust_session_id):
    """Native compaction logs its lifecycle and replacement, with exact reads for each."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    _source_turn(scenario, rust_paired_device, rust_session_id)
    records = _command_history(scenario, native, turns=400)
    started, = _source_events(records, "compaction/start")
    summary, = _source_events(records, "compaction/summary")
    ended, = _source_events(records, "compaction/end")
    assert started["seq"] < summary["seq"] < ended["seq"]
    assert summary["data"]["summary"] and summary["data"]["shadowedSeqs"]
    replacement, = [
        event for event in _source_events(records, "user/message")
        if isinstance(event.get("surfaceOp"), dict) and event["surfaceOp"].get("op") == "replace"
    ]
    assert _exact_native_event(scenario, native, replacement["seq"])["type"] == "user/message"
    assert _exact_native_event(scenario, native, summary["seq"])["type"] == "compaction/summary"


@pytest.mark.source_transcript_probe
def test_w8_cold_history_continuations(rust_scenario, rust_session_id):
    """Cold native history uses bounded continuations with complete coverage."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    scenario.model.plan("bulk-tools", bulk_calls=2)
    assert scenario.request(
        "fixture.source-turns", session_id=native, turns=520, label="native cold continuation turn",
    ) == {"turns": 520}
    hot = scenario.request("fixture.history-facts", session_id=native, limit=500, pages=100)
    assert hot["complete"] and hot["oldest"] == 0 and hot["records"] == hot["newest"] + 1 > 5_000
    scenario.restart_source()
    assert not scenario.request("session.state", session_id=native)["state"]["active"]
    first = scenario.request("fixture.history-facts", session_id=native, limit=500)
    assert first["records"] > 0 and not first["complete"] and first["head"] == hot["head"]
    cold = scenario.request("fixture.history-facts", session_id=native, limit=500, pages=100)
    assert cold == hot and cold["pages"] >= 2
    assert cold["max_page_bytes"] < cold["staged_bytes"]


def test_w8_send_reply_ownership(rust_scenario, rust_paired_device, rust_session_id):
    """An encrypted send keeps its delivery id on the native user message and a separate assistant identity."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    scenario.model.plan()
    receipt = device.send_confirmed(session, "synthetic reply ownership turn", delivery="start-if-idle")
    assert receipt["message_id"] == receipt["delivery_id"]
    delivery_id = receipt["delivery_id"]
    scenario.wait_for_assistant(native_id)
    scenario.wait_for_idle(native_id)
    history = scenario.request("session.history", session_id=native_id)["events"]
    user, = [
        event for event in _source_events(history, "user/message")
        if event["data"].get("source", {}).get("rpcId") == delivery_id
    ]
    assert user["data"]["id"] and user["data"]["id"] != delivery_id
    assistant, = _source_events(history, "assistant/message")
    assert assistant["seq"] > user["seq"]
    response = assistant["data"]
    assert response["message"]["id"] not in {"", delivery_id, user["data"]["id"]}
    assert response["message"]["source"]["provider"] and response["message"]["source"]["model"]
    assert isinstance(response["turn"], int) and response["turn"] >= 1
    assert isinstance(response["step"], int) and response["step"] >= 1
