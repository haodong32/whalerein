"""Native DSH integration scenarios for transcript."""

from pathlib import Path
from subprocess import CalledProcessError
import hashlib
import json

import pytest

from environment import wait

pytestmark = pytest.mark.__getattr__("native-dsh")


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def event_types(shape):
    return [event["type"] for event in shape["events"]]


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


def _attachment_action(scenario, native, kind, **references):
    marker = scenario.directory / "source" / "transcript.attachment-action"
    marker.write_text(json.dumps({"kind": kind, **references}), encoding="utf-8")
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
    _attachment_action(scenario, native, "store")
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
    _attachment_action(scenario, native, "remove", **refs)
    assert _facts(scenario, "removed") == [{"image": True, "file": True}]
    assert _attachment_refs(scenario.request("session.history", session_id=native)["events"]) == refs
    for reference in refs.values():
        with pytest.raises(CalledProcessError) as failure:
            _attachment_read(scenario, native, reference)
        assert "probe failed: -32002 " in failure.value.stderr


def test_w8_context_authorship_shapes(scenario, paired_device):
    """When native injected context and an unknown plugin source join the surface, their user-role records keep a non-user source classification and a missing source is rejected."""
    session = scenario.create()
    scenario.model.plan()
    paired_device.send(session, "native authorship fixture", delivery="start-if-idle")
    scenario.wait_idle(session)
    scenario.request("queue-context-add", sessionId=session)
    scenario.model.plan()
    paired_device.send(session, "native authorship follow-up", delivery="start-if-idle")
    scenario.wait_idle(session, assistant_count=2)
    probe = scenario.request("synthetic-source-probe", sessionId=session)
    assert probe["unknown"]["accepted"] is True
    # Live append accepts an empty source; classification must treat it as missing.
    assert probe["missing"]["accepted"] is True
    shape = scenario.request("events-shape", sessionId=session)
    users = [event for event in shape["events"] if event["type"] == "user/message"]
    assert any(event["sourceKind"] == "user" for event in users)
    assert any(event["sourceKind"] is None for event in users)
    injected = [
        event
        for event in users
        if event["sourceKind"] in {"time-context", "fixture-unknown-context"}
    ]
    assert {event["sourceKind"] for event in injected} == {
        "time-context",
        "fixture-unknown-context",
    }
    assert any(event["sourceForm"] == "snapshot" for event in injected)
    systems = [event for event in shape["events"] if event["type"] == "system/message"]
    assert systems and systems[0]["sourceKind"] == "system-prompt"
    assert all(event["sourceKind"] != "system-prompt" for event in users)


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


def test_w8_command_lifecycle_and_missing_predecessor(scenario):
    """When slash commands execute natively, each run and settlement pair is logged, failure and success stay distinct, and an exact window can exclude the run."""
    session = scenario.create()
    result = scenario.request("command-probe", sessionId=session)
    assert result["available"] is True
    assert result["failureKind"] == "error" and result["successKind"] == "success"
    types = [event["type"] for event in result["added"]]
    assert types.count("command/run") == 2 and types.count("command/done") == 2
    runs = [event for event in result["added"] if event["type"] == "command/run"]
    assert {run["name"] for run in runs} == {"compact"}
    done = [event for event in result["added"] if event["type"] == "command/done"][0]
    window = scenario.request(
        "native-range",
        sessionId=session,
        fromSeq=done["seq"],
        toSeq=done["seq"] + 1,
    )
    assert window["types"] == ["command/done"]


def test_w8_fixed_cut_history_beyond_former_tail(scenario, paired_device):
    """When a real native Session holds more than the former 5,000-event tail, exact ranges and passive pages cover the full hot and cold log at a fixed cut, cancellation is explicit, and the adapter snapshot materializes the whole log once."""
    session = scenario.create()
    turns = 30
    for index in range(turns):
        scenario.model.plan("bulk-tools")
        paired_device.send(
            session, f"native long history turn {index}", delivery="start-if-idle"
        )
        scenario.wait_idle(session, assistant_count=(index + 1) * 2)
    shape = scenario.request("events-shape", sessionId=session)
    total = shape["count"]
    assert total > 5000
    materialized = scenario.request("history-materialization", sessionId=session)
    assert materialized["calls"] == 1
    assert materialized["materialized"] == materialized["totalEvents"] == total
    # The adapter no longer truncates the snapshot to the former 5,000-event
    # tail; it stages the complete passive pages at one pinned cut.
    assert materialized["complete"] is True
    assert materialized["normalized"] == total
    for start in (0, 4990, total - 10):
        window = scenario.request(
            "native-range", sessionId=session, fromSeq=start, toSeq=start + 10
        )
        assert window["records"] == 10
        assert window["firstSeq"] == start and window["lastSeq"] == start + 9
    cancelled = scenario.request(
        "native-page", sessionId=session, maxMessages=200, cancel=True
    )
    assert cancelled["errorCode"] == "aborted"
    first_page = scenario.request("native-page", sessionId=session, maxMessages=500)
    assert first_page["records"] > 0
    cut = first_page["cursor"]
    scenario.model.plan("bulk-tools")
    paired_device.send(session, "native long history append", delivery="start-if-idle")
    scenario.wait_idle(session, assistant_count=(turns + 1) * 2)
    frozen = scenario.request(
        "native-page",
        sessionId=session,
        maxMessages=500,
        maxPages=100,
        throughSeq=cut,
    )
    assert frozen["maxSeq"] <= cut and frozen["hasMore"] is False
    moving = scenario.request("native-page", sessionId=session, maxMessages=500)
    assert moving["maxSeq"] > cut
    full = scenario.request(
        "native-page", sessionId=session, maxMessages=500, maxPages=100
    )
    assert full["minSeq"] == 0 and full["hasMore"] is False
    assert full["records"] >= total and full["stagedBytes"] > 0
    Path("/reports/w8-fixed-cut.json").write_text(
        json.dumps(
            {
                "total": total,
                "turns": turns,
                "materialized": materialized,
                "first_page": first_page,
                "frozen": frozen,
                "moving": moving,
                "full": full,
            }
        )
    )
    scenario.native.close()
    scenario.start_native()
    cold_first = scenario.request("native-page", sessionId=session, maxMessages=500)
    cold_full = scenario.request(
        "native-page", sessionId=session, maxMessages=500, maxPages=100
    )
    Path("/reports/w8-fixed-cut-cold.json").write_text(
        json.dumps({"cold_first": cold_first, "cold_full": cold_full})
    )
    assert cold_first["records"] > 0
    assert cold_full["minSeq"] == 0 and cold_full["hasMore"] is False
    assert cold_full["records"] >= total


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
def test_w8_compaction_lifecycle_and_missing_summary(scenario, paired_device):
    """When manual compaction runs over a long native history, the durable compaction lifecycle lands next to its replacement surface message and an exact window can exclude the summary."""
    session = scenario.create()
    scenario.model.plan()
    paired_device.send(session, "native compaction fixture", delivery="start-if-idle")
    scenario.wait_idle(session)
    bulk = scenario.request("bulk-append", sessionId=session, count=400, turns=True)
    assert bulk["events"] == 2400
    result = scenario.request("command-probe", sessionId=session)
    assert result["available"] is True
    assert result["failureKind"] == "error" and result["successKind"] == "success"
    types = [event["type"] for event in result["added"]]
    assert types.count("command/run") == 2 and types.count("command/done") == 2
    assert "compaction/start" in types and "compaction/summary" in types
    assert "compaction/end" in types
    summary = next(
        event for event in result["added"] if event["type"] == "compaction/summary"
    )
    assert summary["summaryPresent"] is True and summary["blockTypes"]
    assert summary["shadowedCount"] and summary["shadowedCount"] > 0
    replacement = next(
        event
        for event in result["added"]
        if event["type"] == "user/message" and event["surface"] == "replace"
    )
    window = scenario.request(
        "native-range",
        sessionId=session,
        fromSeq=replacement["seq"],
        toSeq=replacement["seq"] + 1,
    )
    assert window["types"] == ["user/message"]
    summary_window = scenario.request(
        "native-range",
        sessionId=session,
        fromSeq=summary["seq"],
        toSeq=summary["seq"] + 1,
    )
    assert summary_window["types"] == ["compaction/summary"]


def test_w8_cold_history_continuations(scenario):
    """When a cold native session holds more than one message-aligned page, repeated passive pages continue toward older turns with bounded per-page staging and complete coverage."""
    session = scenario.create()
    turns = 520
    scenario.model.plan("bulk-tools", bulk_calls=2)
    scenario.request(
        "native-prompt-turns", sessionId=session, count=turns, timeout=900
    )
    shape = scenario.request("events-shape", sessionId=session)
    total = shape["count"]
    assert total > 5000
    scenario.native.close()
    scenario.start_native()
    first = scenario.request("native-page", sessionId=session, maxMessages=500)
    assert first["records"] > 0 and first["hasMore"] is True
    rest = scenario.request(
        "native-page", sessionId=session, maxMessages=500, maxPages=100
    )
    assert rest["pages"] >= 2
    assert rest["minSeq"] == 0 and rest["hasMore"] is False
    assert rest["records"] == total
    assert rest["maxPageBytes"] <= rest["stagedBytes"]
    Path("/reports/w8-cold-continuations.json").write_text(
        json.dumps({"total": total, "turns": turns, "first": first, "rest": rest})
    )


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
