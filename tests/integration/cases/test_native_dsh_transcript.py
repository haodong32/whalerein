"""Native DSH integration scenarios for transcript."""

import hashlib
import json

import pytest

from environment import wait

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

