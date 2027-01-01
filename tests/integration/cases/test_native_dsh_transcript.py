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
    assistant = _assistant(history)
    blocks = assistant["blocks"]
    assert [block["type"] for block in blocks] == ["reasoning", "text"]
    assert [digest(block["text"]) for block in blocks] == [
        digest("native reasoning"), digest("native fixture response"),
    ]
    # RFC v1 history carries no request-header record; the configured reasoning
    # effort is proven by the committed reasoning block (and the native
    # reasoning-delta frame below) rather than a request header.
    frames = _facts(scenario, "frames")
    reasoning = next(frame for frame in frames if frame["kind"] == "reasoning-delta")
    text = next(frame for frame in frames if frame["kind"] == "text-delta")
    assert reasoning["index"] != text["index"]
    assert {frame["block"] for frame in frames if frame["block"]} == {"reasoning", "text"}
    assert "native reasoning" not in json.dumps(frames) and "fixture response" not in json.dumps(frames)


def _source_turn(scenario, device, session, kind="text"):
    """Wait for a native turn to commit before inspecting normalized history."""
    native_id = scenario.only_native_session()
    scenario.model.plan(kind)
    device.send_confirmed(session, "synthetic transcript turn", delivery="start-if-idle")

    def assistant_messages():
        return [message for message in _history(scenario, native_id) if message["role"] == "assistant"]

    wait(lambda: bool(assistant_messages()), timeout=35)
    # An assistant message can commit before the enclosing turn finishes.
    scenario.wait_for_idle(native_id)
    return _history(scenario, native_id)


def _history(scenario, native_id):
    return scenario.request("session.history", session_id=native_id)["messages"]


def _assistant(history):
    assistant, = [message for message in history if message["role"] == "assistant"]
    return assistant


def _attachments(history):
    """Committed attachments, including tool results nested in tool_activity."""
    attachments = []
    for message in history:
        for block in message.get("blocks", ()):
            if block.get("type") == "attachment":
                attachments.append(block)
            elif block.get("type") == "tool_activity":
                attachments.extend(
                    part for part in block.get("result", ()) if part.get("type") == "attachment"
                )
    return attachments


def _attachment_refs(history):
    """The committed image and file attachments, keyed by their normalized kind."""
    attachments = _attachments(history)
    assert len(attachments) == 2
    image = next(block for block in attachments if block["media_type"].startswith("image/"))
    file = next(block for block in attachments if not block["media_type"].startswith("image/"))
    assert image["available"] and image["native"]["bytes"] > 0
    assert file["available"] and file["native"]["bytes"] > 0
    return {"image": image, "file": file}


def _attachment_read(scenario, native, attachment):
    """Read one normalized attachment through the native reference it carries."""
    return scenario.request("fixture.read-attachment", session_id=native, attachment_ref=attachment["native"])


@pytest.mark.source_transcript_probe
def test_w8_tool_result_attachment_hot_and_cold(rust_scenario, rust_paired_device, rust_session_id):
    """Stored image and exact file bytes resolve from hot and cold native history."""
    scenario = rust_scenario
    native = scenario.only_native_session()
    hot = _attachment_refs(_source_turn(scenario, rust_paired_device, rust_session_id, "tool-attachment"))
    assert hot["image"]["media_type"] == "image/png"
    assert scenario.request("session.state", session_id=native)["state"]["active"]
    image = _attachment_read(scenario, native, hot["image"])
    assert image["media_type"] == "image/png" and image["bytes"] == hot["image"]["native"]["bytes"] > 0
    file = _attachment_read(scenario, native, hot["file"])
    assert file["bytes"] == hot["file"]["native"]["bytes"] > 0
    assert file["digest"] == digest("whalerein native fixture file bytes")
    scenario.restart_source()
    assert not scenario.request("session.state", session_id=native)["state"]["active"]
    cold = _attachment_refs(_history(scenario, native))
    assert cold == hot
    assert _attachment_read(scenario, native, cold["image"]) == image
    assert _attachment_read(scenario, native, cold["file"]) == file
