"""Independent CLI journeys through the real Linux product stack."""

import base64
import hashlib
import json
import os
import re
import shlex
import signal
import shutil
import subprocess
from pathlib import Path
import pytest

from environment import Device, ROOT, wait
from fixture_outcomes import FixtureOutcomeError
from journey_helpers import PairingInterruption
from native_history_helpers import observe_cached_window, wait_for_cached_window
from native_queue_helpers import held_native_queue, native_user_messages, queue_update_count
from native_question_helpers import (
    continued_page_question, guarded_answer_args, held_native_answer, native_answer_count,
    question_tool_result, start_tool_question,
)

pytestmark = pytest.mark.chain


@pytest.mark.timed_questions
def test_continued_question(rust_scenario, rust_paired_device, rust_session_id):
    """A guarded explicit answer crosses the encrypted chain once and reports queued admission."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        batch = start_tool_question(scenario, device, session, native, "continued")
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        result = device.call(*guarded_answer_args(session, batch, answer))
        assert result["question_receipt"] == {"batch_id": batch["batch_id"], "phase": "QUESTION_REPLY_QUEUED"}
        queued, = scenario.request("question.list", session_id=native, normalize_admission=True)["items"]
        assert queued["state"] == "reply_queued"
    finally:
        scenario.model.release.set()
    wait(lambda: device.call("session", "question", "list", session)["batches"] == [], timeout=15)


@pytest.mark.timed_questions
def test_open_question(rust_scenario, rust_paired_device, rust_session_id):
    """An explicit guarded open answer crosses the encrypted chain and reports a settled receipt."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        batch = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        result = device.call(*guarded_answer_args(session, batch, answer))
        assert result["question_receipt"] == {"batch_id": batch["batch_id"], "phase": "QUESTION_SETTLED"}
        assert device.call("session", "question", "list", session)["batches"] == []
        assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_open_question_client_cancel(rust_scenario, rust_paired_device, rust_session_id):
    """An interrupted CLI explicitly cancels its in-flight open answer and leaves the question available."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    command_id = "fixture-cancel-command"
    with held_native_answer(scenario, device, session, command_id) as (process, held, _, _, batch, native):
        process.send_signal(signal.SIGINT)
        output, _ = process.communicate(timeout=30)
        assert process.returncode == 7
        error = json.loads(output.strip())["error"]
        assert error["code"] == "unknown" and command_id in error["message"]
        wait(lambda: not held.exists(), timeout=5)
        current, = device.call("session", "question", "list", session)["batches"]
        assert current == batch
        pending, = scenario.request("question.list", session_id=native)["items"]
        assert pending["state"] == "open"


def test_invitation_directory_discloses_display_metadata_before_pairing(rust_scenario):
    """A valid invitation can discover the Host display name and OS family without creating a grant."""
    import urllib.parse

    from environment import http

    scenario = rust_scenario
    invitation = scenario.create_invitation()
    token = urllib.parse.parse_qs(urllib.parse.urlparse(invitation["pairingUri"]).query)["token"][0]
    directory = http(f"/v1/hosts/{scenario.host}/directory", token=token)
    assert directory["hostId"] == scenario.host
    assert directory["displayName"], "HostReady carried no display name"
    assert directory["osFamily"] == "Linux"
    # The directory read is not consumption: the same invitation still pairs.
    device = scenario.pair("directory-device", invitation=invitation["pairingUri"])
    assert device.sessions(scenario.host) == []


def test_self_status_answers_from_the_live_host(rust_scenario, rust_paired_device):
    """Service admission loss preserves the exact grant for a Host-authenticated status check."""
    import sqlite3
    from contextlib import closing

    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]
    grant = scenario.active_grant(device_id)
    assert grant and any(host["host_id"] == scenario.host for host in device.hosts())
    assert device.has_secret("device-identity")

    # Remove only the case-owned Access credential. The device retains its
    # signing identity, and the Rust Host still owns the original grant.
    with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as db, db:
        removed = db.execute("DELETE FROM device_credentials WHERE device_id=?", (device_id,))
        assert removed.rowcount > 0

    def observed_status(expected):
        # Session admission runs the authenticated bootstrap check after an
        # Access rejection. The read-only Host directory deliberately skips it.
        code, values, stderr = device.invoke_captured(
            "--verbose", "session", "list", "--host", scenario.host, success=False,
        )
        if code != 4:
            return False
        assert values[-1]["error"]["code"] in {"revoked", "unauthorized", "forbidden"}
        # Core emits this stage only after verifying the paired Host's pin,
        # the exact grant and the fresh challenge in the encrypted response.
        for line in stderr.splitlines():
            if not line.startswith("{"):
                continue
            event = json.loads(line)
            if event.get("stage") == "self_status" and event.get("outcome") == expected:
                return True
        return False

    wait(lambda: observed_status("grant_active"), timeout=25)
    assert scenario.active_grant(device_id) == grant
    scenario.revoke_from_host(device)
    wait(lambda: not scenario.active_grant(device_id), timeout=25)
    wait(lambda: observed_status("grant_revoked"), timeout=25)
    assert device.has_secret("device-identity")


@pytest.mark.relay_directory
@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_question_payload_pages_and_oversized_detail(rust_scenario, rust_paired_device, rust_session_id):
    """Large complete question pages keep every batch and oversized detail is explicitly unavailable."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    prompts = [
        continued_page_question(scenario, device, session, native, name, padding=9 * 1024 * 1024)
        for name in ("first", "second")
    ]
    args = ("session", "question", "list", session)
    first = device.call(*args)
    assert first["next_cursor"] and not first["complete"]
    second = device.call(*args, "--cursor", first["next_cursor"])
    assert not second["next_cursor"] and second["complete"]
    assert second["stamp"] == first["stamp"]
    batches = set()
    for page, expected in zip((first, second), prompts, strict=True):
        batch, = page["batches"]
        question, = batch["questions"]
        assert not batch["content_unavailable"] and batch["answerable"]
        assert hashlib.sha256(question["question"].encode()).digest() == hashlib.sha256(expected.encode()).digest()
        batches.add(batch["batch_id"])
    assert len(batches) == 2

    # A separate real source session still has a visible guard when the
    # encrypted relay cannot carry the entire question detail.
    other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    source = scenario.request("session.list", summary_only=True)["items"]
    native_other, = {item["sessionId"] for item in source} - {native}
    continued_page_question(scenario, device, other, native_other, "oversized", padding=17 * 1024 * 1024)
    page = device.call("session", "question", "list", other)
    batch, = page["batches"]
    assert page["complete"] and not page["next_cursor"]
    assert batch["content_unavailable"] and not batch["answerable"] and batch["questions"] == []
    answer = scenario.directory / "answer.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": []}]}))
    code, result = device.invoke(*guarded_answer_args(other, batch, answer), success=False)
    assert code == 5 and result[-1]["error"]["code"] == "payload_too_large"
    pending, = scenario.request("question.list", session_id=native_other, defer_content=True)["items"]
    assert pending["state"] == "continued" and pending["answerable"]
    assert native_answer_count(scenario, "continued") == 0


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_question_answer_replay_across_plugin_restart(rust_scenario, rust_paired_device, rust_session_id):
    """Repeated and changed-digest question controls never invoke the source a second time, even after Host restart."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        batch = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        receipt = device.call(*guarded_answer_args(session, batch, answer))
        assert receipt["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert native_answer_count(scenario, "open") == 1
        status, replay = scenario.replay_command(device)
        assert status in (200, 202) and replay["commandId"] == receipt["command_id"]
        assert scenario.replay_command(device, changed=True)[0] == 409
        scenario.plugin.close()
        scenario.start_plugin()
        status, replay = scenario.replay_command(device)
        assert status in (200, 202) and replay["commandId"] == receipt["command_id"]
        assert native_answer_count(scenario, "open") == 1
    finally:
        scenario.model.release.set()


def test_pair(rust_scenario):
    """When an unpaired device accepts a valid invitation, its host-bound credentials authorize a session query."""
    import sqlite3

    scenario = rust_scenario
    device = scenario.pair()
    assert device.identity["device_id"]
    assert any(
        host.get("host_id", host.get("hostId")) == scenario.host
        for host in device.hosts()
    ), "Pairing did not authorize the invited host"
    assert device.sessions(scenario.host) == []
    # The Host grant identity crosses the real COMMIT ack and is durable on
    # both sides: Access keeps the confirmed outcome for retries and the Host's
    # peer row keeps the same committed grant. The session query above proves
    # the channel installed for that grant.
    with sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"]) as connection:
        access_grant = connection.execute(
            "SELECT grant_id, host_confirmed FROM pairing_outcomes WHERE device_id=?",
            (device.identity["device_id"],),
        ).fetchone()
    host_grant = scenario.active_grant(device.identity["device_id"])
    assert access_grant is not None and access_grant[1] == 1, "Access did not keep the confirmed outcome"
    assert host_grant, "Host did not store the committed grant"
    assert access_grant[0] == host_grant, "Access outcome and Host grant disagree"
    assert re.fullmatch(r"[0-9a-f]{32}", host_grant)


def test_hosts(rust_scenario, rust_paired_device):
    """When a device is paired with a connected host, hosts lists that host as online."""
    assert any(
        host["host_id"] == rust_scenario.host and host["online"]
        for host in rust_paired_device.hosts()
    )


def test_sessions(rust_scenario, rust_paired_device, rust_session_id):
    """When a paired device queries a host containing a session, the result includes that
    session ID.
    """
    assert any(
        session["session_id"] == rust_session_id
        for session in rust_paired_device.sessions(rust_scenario.host)
    )


def test_model_selection(rust_scenario, rust_paired_device, rust_session_id):
    """An idle native selection reports unconfirmed default persistence and never prompts the model."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    catalog = device.call("session", "models", "--host", scenario.host)
    fallback = catalog["default_selection"]
    provider, model = next(
        (group["id"], model["id"])
        for group in catalog["groups"]
        for model in group["models"]
        if (group["id"], model["id"]) != (fallback["provider"], fallback["model"])
    )
    before = scenario.request("session.history", session_id=native)
    assert device.call("session", "model", "get", session)["pending"] is None
    receipt = device.call(
        "session", "model", "set", session, "--provider", provider, "--model", model,
    )
    assert receipt["status"] == "succeeded"
    assert receipt["model_selection"]["default_persistence"] == "unconfirmed"
    assert device.call("session", "model", "get", session)["pending"]["model"] == model
    assert scenario.request("model.read", session_id=native)["pending"]["model"] == model
    code, values = device.invoke(
        "session", "model", "set", session, "--provider", "invalid", "--model", "invalid",
        success=False,
    )
    assert code != 0 and values[-1]["error"]["code"] == "invalid_argument"
    assert device.call("session", "model", "get", session)["pending"]["model"] == model
    # DSH writes model-selection metadata even when no conversation starts.
    after = scenario.request("session.history", session_id=native)
    messages = {"user/message", "assistant/message", "turn/start"}
    assert [event["seq"] for event in after["events"] if event["type"] in messages] == [
        event["seq"] for event in before["events"] if event["type"] in messages
    ]
    assert scenario.model.calls == 0


def test_wait_query(rust_scenario, rust_paired_device, rust_session_id):
    """Native idle and running waits report typed state and both timeout exit policies."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    idle = device.call("session", "wait", session, "--timeout", "3")
    assert idle["reason"] == "idle" and not idle["state"]["running"]
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running wait", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        for strict, expected in [(False, 0), (True, 7)]:
            args = ["session", "wait", session, "--timeout", "2"]
            if strict:
                args.append("--fail-on-timeout")
            exit_code, values = device.invoke(*args, success=False)
            assert exit_code == expected
            assert values[-1]["data"]["reason"] == "timeout"
            assert values[-1]["data"]["state"]["running"]
    finally:
        scenario.model.release.set()


@pytest.mark.source_wait_probe
def test_wait_oversized_result_recovers_over_encrypted_chain(rust_scenario, rust_paired_device, rust_session_id):
    """An oversized native response fails explicitly and the next encrypted wait observes idle."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "synthetic wait output", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    marker = scenario.directory / "source" / "wait-probe.oversized-output"
    marker.touch(exist_ok=False)
    code, values = device.invoke("session", "wait", session, "--timeout", "15", success=False)
    assert code != 0 and values[-1]["error"]["code"] == "payload_too_large"
    assert values[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": session}}
    assert not marker.exists()
    assert device.call("session", "wait", session, "--timeout", "15")["reason"] == "idle"


def test_session_create(rust_scenario, rust_paired_device):
    """A host-scoped create returns its source-owned identity without sending a prompt."""
    scenario, device = rust_scenario, rust_paired_device
    assert scenario.native_sessions() == []
    result = device.call("session", "create", "--host", scenario.host)
    assert result["status"] == "succeeded"
    receipt = result["lifecycle_receipt"]
    assert receipt["operation"] == "create" and receipt["disposition"] == "READY"
    identity = receipt["session_id"]
    assert identity and any(item["session_id"] == identity for item in device.sessions(scenario.host))
    history = scenario.request("session.history", session_id=scenario.only_native_session())
    assert not {"user/message", "assistant/message", "turn/start"}.intersection(
        event["type"] for event in history["events"]
    )
    assert scenario.model.calls == 0


@pytest.mark.source_create_counter
def test_session_create_offline_is_rejected_without_queueing(rust_scenario, rust_paired_device, rust_session_id):
    """An offline create fails before any native change and leaves the session inventory unchanged."""
    scenario, device = rust_scenario, rust_paired_device
    before = {item["session_id"] for item in device.sessions(scenario.host)}
    assert rust_session_id in before
    source_before = scenario.native_sessions()
    creates = scenario.source_create_calls()
    scenario.access.close()
    code, values = device.invoke("session", "create", "--host", scenario.host, success=False)
    assert code != 0 and values[-1]["error"]["code"] in ("unavailable", "host_offline", "not_paired")
    scenario.start_access()
    wait(lambda: any(row["host_id"] == scenario.host and row["online"] for row in device.hosts()), timeout=25)
    assert {item["session_id"] for item in device.sessions(scenario.host)} == before
    assert scenario.native_sessions() == source_before
    assert scenario.source_create_calls() == creates


def test_session_fork_without_complete_turn(rust_scenario, rust_paired_device, rust_session_id):
    """A source with no completed turn rejects a fork without creating a child."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    before = {item["session_id"] for item in device.sessions(scenario.host)}
    code, envelopes = device.invoke("session", "fork", session, success=False)
    assert code == 8 and envelopes[-1]["error"]["code"] == "conflict"
    receipt = envelopes[-1]["data"]["lifecycle_receipt"]
    assert receipt["disposition"] == "FAILED"
    assert receipt["phase"] == "NATIVE" and receipt["reason_code"] == "SOURCE_NO_COMPLETE_TURN"
    assert receipt["reconcile_key"] == session and scenario.only_native_session() == native
    assert {item["session_id"] for item in device.sessions(scenario.host)} == before


def is_native_user_input(event):
    # DSH also records runtime, skill and time context as user/message events.
    return event["type"] == "user/message" and event["data"].get("source", {}).get("kind") == "user"


def test_session_fork(rust_scenario, rust_paired_device, rust_session_id):
    """Forking a completed native turn returns separate identities and the same committed conversation."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    parent = scenario.only_native_session()
    device.send_confirmed(session, "synthetic fork fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(parent)
    scenario.wait_for_idle(parent)

    def conversation(native):
        kinds = {"user/message", "assistant/message"}
        events = scenario.request("session.history", session_id=native)["events"]
        return [item for item in events if item["type"] in kinds]

    source = conversation(parent)
    assert sum(map(is_native_user_input, source)) == 1
    assert sum(item["type"] == "assistant/message" for item in source) == 1
    result = device.call("session", "fork", session)
    receipt = result["lifecycle_receipt"]
    assert receipt["operation"] == "fork" and receipt["parent_session_id"] == session
    child = receipt["session_id"]
    assert child != session and {session, child} <= {item["session_id"] for item in device.sessions(scenario.host)}
    native_child, = {item["sessionId"] for item in scenario.native_sessions()} - {parent}
    inherited = conversation(native_child)
    assert [item["type"] for item in inherited] == [item["type"] for item in source]

    def fingerprint(events):
        payloads = [(item["type"], item.get("data")) for item in events]
        return hashlib.sha256(json.dumps(payloads, sort_keys=True).encode()).digest()

    assert fingerprint(inherited) == fingerprint(source) == fingerprint(conversation(parent))
    assert not scenario.request("session.state", session_id=native_child)["state"]["running"]


@pytest.mark.source_model_probe("counts")
def test_model_extra_chain_revoked_device_cannot_reach_source(rust_scenario, rust_paired_device, rust_session_id):
    """A Host-revoked device cannot reach its source's catalog, reads or selection."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    catalog = device.call("session", "models", "--host", scenario.host)
    group = next(group for group in catalog["groups"] if group["models"])
    facts = scenario.directory / "source" / "model-facts"
    before = facts.read_bytes()
    attempts = [
        ("session", "models", "--host", scenario.host),
        ("session", "model", "get", "--session", session),
        ("session", "model", "set", "--session", session, "--provider", group["id"], "--model", group["models"][0]["id"]),
    ]
    stale_devices = []
    for index in range(len(attempts)):
        stale = Device(scenario.directory / f"stale-model-device-{index}")
        shutil.copytree(device.instance_dir, stale.instance_dir)
        stale.identity = device.identity
        stale_devices.append(stale)
    scenario.revoke_from_host(device)
    wait(device.cli_access_denied, timeout=25)
    for stale, args in zip(stale_devices, attempts, strict=True):
        code, _ = stale.invoke(*args, success=False)
        assert code != 0
    assert facts.read_bytes() == before


def test_send(rust_scenario, rust_paired_device, rust_session_id):
    """A detached CLI send eventually records one user message in the native session."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    submission = device.send(session, "synthetic detached fixture")
    assert submission["receipt"]["status"] in ("received", "host_accepted", "succeeded")
    device.confirm_detached_delivery(submission, session, "synthetic detached fixture", None)
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    events = scenario.request("session.history", session_id=native)["events"]
    assert sum(map(is_native_user_input, events)) == 1


def test_tail(rust_scenario, rust_paired_device, rust_session_id):
    """A native watch delivers only new scoped messages with the original authorship metadata."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    stale = device.send_confirmed(session, "stale fixture message", delivery="start-if-idle")
    stale_reply, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    sibling, = {row["sessionId"] for row in scenario.native_sessions()} - {native}
    watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "40")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(device, scenario.host, session, (stale["delivery_id"], stale_reply["data"]["message"]["id"]))
        device.send_confirmed(other, "other session fixture message", delivery="start-if-idle")
        scenario.wait_for_assistant(sibling)
        scenario.wait_for_idle(sibling)
        prompt = "selected fixture message — 你好"
        receipt = device.send_confirmed(session, prompt, delivery="start-if-idle")
        scenario.wait_for_assistant(native, count=2)
        scenario.wait_for_idle(native)
        source = scenario.request("session.history", session_id=native)["events"]
        user, = [row for row in source if row["type"] == "user/message"
                 and row["data"].get("source", {}).get("rpcId") == receipt["delivery_id"]]
        assistant = next(row for row in reversed(source) if row["type"] == "assistant/message")
        ids = (receipt["delivery_id"], assistant["data"]["message"]["id"])
        watcher.wait(lambda value: value.get("data", {}).get("event", {}).get("message_id") == ids[1])
        messages = [value.get("data", {}).get("event", {}) for value in watcher.values]
        committed = [event for event in messages if event.get("type") == "message" and event.get("role") in {"USER", "ASSISTANT"}]
        assert [message["message_id"] for message in committed] == list(ids)
        assert [message["role"] for message in committed] == ["USER", "ASSISTANT"]
        assert user["time"] > 0 and assistant["time"] > 0
        assert committed[0]["authored_at_unix_ms"] > 0
        assert committed[0]["authored_at_unix_ms"] == user["time"]
        assert committed[1]["authored_at_unix_ms"] > 0
        assert committed[1]["authored_at_unix_ms"] == assistant["time"]
        expected_contents = (user["data"]["content"], assistant["data"]["message"]["content"])
        for event, content in zip(committed, expected_contents, strict=True):
            assert event["session"] == {"host_id": scenario.host, "session_id": session}
            assert [block["text"] for block in event["blocks"] if block["type"] == "text"] == [
                block["text"] for block in content if block["type"] == "text"
            ]
    finally:
        watcher.close()
    cached = device.call("session", "history", session, "--cache")
    assert set(ids) <= {message["message_id"] for message in cached["messages"]}


@pytest.mark.source_approval_probe
@pytest.mark.parametrize(
    "decision",
    [
        pytest.param(
            "approve",
            marks=pytest.mark.description(
                "When a valid pending approval is approved, DSH records the approved decision and removes it from pending approvals."
            ),
        ),
        pytest.param(
            "reject",
            marks=pytest.mark.description(
                "When a valid pending approval is rejected, DSH records the rejected decision and removes it from pending approvals."
            ),
        ),
    ],
)
def test_approval(decision, rust_scenario, rust_paired_device, rust_session_id):
    """Resolves the pending approval to the requested decision."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    assert device.approvals(session) == [approval]
    assert approval["session_id"] == session
    assert device.resolve(decision, approval)["status"] in ("host_accepted", "succeeded")
    scenario.wait_for_idle(native)
    expected = "allowed-once" if decision == "approve" else "rejected"
    assert scenario.approval_facts() == [{"decision": expected, "effect": decision == "approve"}]
    assert device.approvals(session) == []


def test_interrupt(rust_scenario, rust_paired_device, rust_session_id):
    """The acknowledged interrupt ends exactly the held native turn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic chain interrupt", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        receipt = device.interrupt(session)
        assert receipt["status"] in ("host_accepted", "succeeded")
        scenario.wait_for_idle(native)
        history = scenario.request("session.history", session_id=native)["events"]
        turn, = [event["data"] for event in history if event["type"] == "turn/end"]
        assert turn["reason"]["kind"] == "aborted"
        assert scenario.only_native_session() == native
        assert not scenario.request("session.state", session_id=native)["state"]["running"]
        assert scenario.model.calls == 1
    finally:
        scenario.model.release.set()


def test_sync(rust_scenario, rust_paired_device, rust_session_id):
    """Refreshing one native watch cache advances only its own committed window."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    other_native, = {row["sessionId"] for row in scenario.native_sessions()} - {native}
    host = scenario.host

    def cached(session_id):
        return device.call("session", "history", session_id, "--cache", "--host", host)

    _, blank = observe_cached_window(device, host, session)
    _, other_blank = observe_cached_window(device, host, other)
    before = device.cached_recent_history_digest(host, session)
    other_before = device.cached_recent_history_digest(host, other)
    assert before and other_before
    assert blank["messages"] == other_blank["messages"] == []

    expected = {}
    for public, source, text in ((other, other_native, "unselected fixture message"),
                                 (session, native, "selected sync fixture message")):
        sent = device.send_confirmed(public, text, delivery="start-if-idle")
        reply, = scenario.wait_for_assistant(source)
        expected[public] = (sent["delivery_id"], reply["data"]["message"]["id"])
        scenario.wait_for_idle(source)

    result, installed = observe_cached_window(device, host, session, expected[session])
    assert result["session"] == {"host_id": host, "session_id": session}
    assert installed["source"] == "cache" and installed["projection"]
    assert device.cached_recent_history_digest(host, session) != before
    selected = [row for row in installed["messages"] if row["role"] in {"USER", "ASSISTANT"}]
    assert [row["role"] for row in selected] == ["USER", "ASSISTANT"]
    assert len({row["message_id"] for row in selected}) == 2
    assert device.cached_recent_history_digest(host, other) == other_before
    assert cached(other)["messages"] == []
    repeated, unchanged = observe_cached_window(device, host, session, expected[session])
    assert repeated["session"] == result["session"] and unchanged == installed
    _, other_window = observe_cached_window(device, host, other, expected[other])
    unselected = [row for row in other_window["messages"] if row["role"] in {"USER", "ASSISTANT"}]
    assert len(unselected) == 2
    assert {row["message_id"] for row in unselected}.isdisjoint(row["message_id"] for row in selected)


def test_revoke(rust_scenario, rust_paired_device):
    """When the paired device is revoked, Access rejects its old token and authenticated remote
    session queries fail.
    """
    rust_paired_device.revoke()
    wait(rust_paired_device.cli_access_denied, timeout=25)
    assert rust_paired_device.sessions_exit(rust_scenario.host) != 0


def test_host_offline(rust_scenario, rust_paired_device, rust_session_id):
    """When the plugin is stopped, sending to its session returns host-offline exit code 5."""
    rust_scenario.plugin.close()
    wait(lambda: any(
        host["host_id"] == rust_scenario.host and not host["online"]
        for host in rust_paired_device.hosts()
    ), timeout=25)
    assert rust_paired_device.send_exit(rust_session_id) == 5


@pytest.mark.parametrize(
    "target",
    [
        pytest.param(
            "access",
            marks=pytest.mark.description(
                "When Access restarts without new source commits, session queries recover and the DSH history head is unchanged."
            ),
        ),
        pytest.param(
            "plugin",
            marks=pytest.mark.description(
                "When the Rust Host restarts without new source commits, session queries recover and the DSH history head is unchanged."
            ),
        ),
    ],
)
def test_restart(target, rust_scenario, rust_paired_device, rust_session_id):
    """Preserves session history and serves queries after process restart."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    committed_native_send(scenario, device, session, native)
    before = scenario.request("session.history", session_id=native)["head_seq"]
    getattr(scenario, target).close()
    getattr(scenario, "start_" + target)()
    assert any(row["session_id"] == session for row in device.sessions(scenario.host))
    assert scenario.request("session.history", session_id=native)["head_seq"] == before


def committed_native_send(scenario, device, session, native):
    """Wait for a real committed turn before sampling the history head."""
    receipt = device.send_confirmed(session, "synthetic recorded turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    return receipt


def test_duplicate_command(rust_scenario, rust_paired_device, rust_session_id):
    """When the same command ID, digest and body are submitted again, Access returns the
    original receipt without adding DSH events.
    """
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    original = committed_native_send(scenario, device, session, native)
    before = scenario.request("session.history", session_id=native)["head_seq"]
    status, receipt = scenario.replay_command(device)
    assert status in (200, 202)
    assert receipt["requestId"] == original["request_id"]
    assert receipt["commandId"] == original["command_id"]
    assert scenario.request("session.history", session_id=native)["head_seq"] == before


def test_digest_conflict(rust_scenario, rust_paired_device, rust_session_id):
    """When an existing command ID has a changed body and digest, Access returns HTTP 409
    without adding DSH events.
    """
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    committed_native_send(scenario, device, session, native)
    before = scenario.request("session.history", session_id=native)["head_seq"]
    status, conflict = scenario.replay_command(device, changed=True, include_conflict_code=True)
    assert status == 409 and conflict["code"] == "payload_digest_mismatch"
    assert scenario.request("session.history", session_id=native)["head_seq"] == before


@pytest.mark.parametrize(
    "json_output,once,visible_text",
    [
        pytest.param(True, False, True, marks=pytest.mark.description(
            "When a live JSON CLI receives preview text, it arrives before final settlement and recovery contains only the durable message."
        )),
        pytest.param(False, False, True, marks=pytest.mark.description(
            "When a live human CLI receives previews and final settlement, it displays the final reply without repeating the visible prefix."
        )),
        pytest.param(True, True, True, marks=pytest.mark.description(
            "When JSON tail uses once, lifecycle markers do not stop it and the first visible preview completes before final settlement."
        )),
        pytest.param(False, True, True, marks=pytest.mark.description(
            "When human tail uses once, it waits beyond stream start and exits after printing the first visible preview."
        )),
        pytest.param(True, True, False, marks=pytest.mark.description(
            "When once tail receives only a stream-start marker, it waits for its deadline and reports timeout rather than empty success."
        )),
    ],
)
def test_live_preview(json_output, once, visible_text, rust_scenario, rust_paired_device, rust_session_id):
    """Delivers authenticated preview text before DSH commits the final message."""
    import select
    import time

    from environment import Process

    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    model = scenario.model
    model.plan("staggered-preview", hold=True, hold_before_output=True)
    # A human stream that stays open can observe the native attempt from its
    # first frame. Once viewers attach mid-turn to exclude the committed input.
    first = None
    if json_output or once:
        first = device.send_confirmed(session, "synthetic native live preview", delivery="start-if-idle")
        assert model.started.wait(timeout=15)
        observe_cached_window(device, scenario.host, session, (first["delivery_id"],))

    args = device.args("session", "watch", session, "--host", scenario.host, "--timeout", "22" if visible_text else "5")
    if not json_output:
        args.remove("--json")
    if once:
        args.append("--once")
    live = Process(args, scenario.directory, device.env(), control=True)
    buffered = bytearray()

    def read_until(predicate):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if predicate(bytes(buffered)):
                return
            ready, _, _ = select.select([live.child.stdout], [], [], 0.1)
            if ready:
                chunk = os.read(live.child.stdout.fileno(), 65536)
                buffered.extend(chunk)
                # A --once reader can close immediately after flushing its preview.
                if not chunk:
                    break
        assert predicate(bytes(buffered)), "Expected stream output was not received"

    def events(raw):
        values = [json.loads(line) for line in raw.split(b"\n")[:-1] if line]
        return [value["data"]["event"] for value in values if value.get("data", {}).get("event")]

    state_line = re.compile(rb"\[state\] [^\n]*\n")
    prior_lines = re.compile(rb"\[committed: (?:USER|NOTICE|CONTEXT)\][^\n]*\n")

    def human_text(raw):
        body = prior_lines.sub(b"", state_line.sub(b"", raw))
        marker = rb"\[(?:preview: answer|snapshot: answer|committed: ASSISTANT)\] ?"
        return b"".join(re.sub(marker, b"", body).splitlines())

    try:
        if json_output:
            read_until(lambda raw: any(event["type"] == "state" for event in events(raw)))
        else:
            read_until(lambda raw: state_line.search(raw) is not None)
        assert live.child.poll() is None
        if first is None:
            first = device.send_confirmed(session, "synthetic native live preview", delivery="start-if-idle")
            assert model.started.wait(timeout=15)
        if visible_text:
            model.opening_release.set()
            if json_output:
                read_until(lambda raw: any(event["type"] == "preview" and event.get("text") for event in events(raw)))
                assert not any(event["type"] == "message" for event in events(bytes(buffered)))
            else:
                read_until(lambda raw: human_text(raw) == b"native ")
        assert not any(
            row["type"] == "assistant/message"
            for row in scenario.request("session.history", session_id=native)["events"]
        )
        if once:
            assert live.child.wait(timeout=8) == (0 if visible_text else 7)
            if not visible_text:
                assert not any(event["type"] in {"preview", "message"} for event in events(bytes(buffered)))
        model.opening_release.set()
        if not json_output and not once:
            # Observe both remaining QoS 0 deltas before letting DSH commit.
            # The relay loss case separately covers an incomplete attempt.
            model.settle_release.clear()
            model.preview_release.set()
            read_until(lambda raw: human_text(raw) == b"native fixture ")
            model.release.set()
            read_until(lambda raw: human_text(raw) == b"native fixture response")
            assert not any(
                event["type"] == "assistant/message"
                for event in scenario.request("session.history", session_id=native)["events"]
            )
            model.settle_release.set()
        else:
            model.preview_release.set()
            model.release.set()
        reply, = scenario.wait_for_assistant(native)
        scenario.wait_for_idle(native)
        reply_id = reply["data"]["message"]["id"]
        if not once:
            if json_output:
                read_until(lambda raw: any(event.get("message_id") == reply_id for event in events(raw)))
            else:
                read_until(lambda raw: b"[committed: ASSISTANT]" in raw)
                assert human_text(bytes(buffered)) == b"native fixture response"
    finally:
        model.opening_release.set()
        model.preview_release.set()
        model.release.set()
        model.settle_release.set()
        live.close()

    # Force the next process to rebuild its cache from committed Source history.
    cache = device.data_dir / "cache.sqlite3"
    for suffix in ("", "-wal", "-shm"):
        cache.with_name(cache.name + suffix).unlink(missing_ok=True)
    cold = device.start_watch("session", "watch", session, "--host", scenario.host, "--once", "--timeout", "8")
    try:
        cold.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(device, scenario.host, session, (first["delivery_id"], reply_id))
        assert cold.wait_exit(timeout=12) == 7
        assert cold.values[-1]["error"]["code"] == "timeout"
        assert all(
            value.get("data", {}).get("event", {}).get("type") not in {"preview", "message"}
            for value in cold.values
        )
    finally:
        cold.close()


def test_probe_login(rust_scenario, rust_paired_device):
    """Broker probes neither provision a Host nor displace its actual Rust connection."""
    scenario, paired_device = rust_scenario, rust_paired_device
    import json
    import os
    import subprocess

    from environment import ROOT

    def broker_clients():
        result = subprocess.run(
            ["node", "tests/integration/drivers/transport/broker-snapshot.mjs"],
            cwd=ROOT,
            env={
                **os.environ,
                "WHALEREIN_MQTT_URL": "mqtt://127.0.0.1:1883",
                "WHALEREIN_BROKER_PASSWORD": scenario.env["WHALEREIN_BROKER_PASSWORD"],
            },
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert result.returncode == 0, "Broker snapshot query failed"
        return json.loads(result.stdout)["clients"]

    def live_connection():
        clients = broker_clients()
        match = [
            client
            for client in clients
            if client["client_id"] == "whalerein-host-" + scenario.host
        ]
        assert match, "Host connection missing from the broker registry"
        return match[0]["conn"]

    before = live_connection()
    result = subprocess.run(
        ["node", "tests/integration/drivers/transport/probe-login.mjs"],
        cwd=ROOT,
        env={**os.environ, **scenario.env},
        capture_output=True,
        text=True,
        timeout=25,
        check=False,
    )
    assert result.returncode == 0, "Probe login or authorization check failed"
    assert result.stdout.strip() == "probe-login-ok"
    assert live_connection() == before, "Probe displaced the existing host connection"
    assert any(host["online"] and host["host_id"] == scenario.host for host in paired_device.hosts())
    assert scenario.sql(
        "SELECT count(*) FROM hosts WHERE host_id = 'probe-unregistered-host'"
    ) == "0", "Probe provisioned a host"


def test_lost_final_notification_refreshes_without_subsequent_events(rust_scenario, rust_paired_device, rust_session_id):
    """A missed final DSH history update arrives once through Watch lease repair."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True, hold_before_output=True)
    live = device.start_watch("session", "watch", session, "--timeout", "20")
    try:
        live.wait_for_baseline(session, host=scenario.host)
        sent = device.send_confirmed(session, "synthetic lost final notification", delivery="start-if-idle")
        live.wait(lambda value: value.get("data", {}).get("event", {}).get("message_id") == sent["delivery_id"])
        scenario.owner("drop_assistant_history", session=session)
        scenario.model.release.set()
        reply, = scenario.wait_for_assistant(native)
        scenario.wait_for_idle(native)
        reply_id = reply["data"]["message"]["id"]
        wait(lambda: scenario.owner("dropped_assistant_history") == 1, timeout=5, process=scenario.plugin)
        live.wait(lambda value: value.get("data", {}).get("event", {}).get("message_id") == reply_id, timeout=15)
        assert live.wait_exit(timeout=22) == 0
        committed = [
            event["message_id"] for value in live.values
            if (event := value.get("data", {}).get("event", {})).get("type") == "message"
            and event["role"] in {"USER", "ASSISTANT"}
        ]
        assert committed == [sent["delivery_id"], reply_id]
    finally:
        scenario.model.release.set()
        live.close()


def test_host_scoped_revocation_clears_the_committed_host_peer(rust_scenario, rust_paired_device):
    """When the host revokes its grant, Access denies the old token and the matching peer is removed by its bound notice."""
    scenario, device = rust_scenario, rust_paired_device
    identity = device.identity["device_id"]
    assert scenario.active_grant(identity)
    scenario.revoke_from_host(device)
    wait(lambda: not scenario.active_grant(identity), timeout=25)
    wait(device.cli_access_denied, timeout=25)


def test_pairing_receipt_survives_lost_response_and_both_restarts(rust_scenario):
    """A fresh CLI resumes the committed pairing after Access and the Host restart."""
    import sqlite3
    from concurrent.futures import ThreadPoolExecutor
    from contextlib import closing

    scenario = rust_scenario
    fault = PairingInterruption(drop_at="finish")
    process = None
    try:
        device = Device(scenario.directory)
        invitation = fault.route(scenario.create_invitation()["pairingUri"])
        process = subprocess.Popen(
            device.args("host", "connect", "--invite-stdin", "--yes"),
            cwd=ROOT, env=device.env(), stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        process.stdin.write(invitation)
        process.stdin.close()
        process.stdin = None
        with ThreadPoolExecutor(max_workers=1) as executor:
            connecting = executor.submit(process.wait)
            try:
                scenario.approve_pending_pairing(connecting)
                assert fault.lost.wait(25), "FINISH did not reach committed activation"
            finally:
                # The live CLI can retry STATUS for its entire pairing window.
                # Once the committed reply is lost, exercise a new invocation.
                if process.poll() is None:
                    process.kill()
            assert connecting.result(timeout=5) != 0
        process.communicate(timeout=5)
        operation_id, host_id = device.call("operation", "list")["pending_pairing"]
        assert operation_id and host_id == scenario.host

        scenario.access.close()
        scenario.plugin.close()
        scenario.start_access()
        scenario.start_plugin()
        fault.drop_at = None
        device.identity = device.call("operation", "recover", operation_id)["connection"]
        assert device.call("operation", "list")["pending_pairing"] is None
        assert scenario.active_grant(device.identity["device_id"])
        assert device.sessions(scenario.host) == []
        # Check retained receipts against the registered hash without reading
        # the native secret store or emitting credentials.
        with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as db:
            [receipt] = db.execute(
                "SELECT auth_hash, hello_response, finish_response FROM pairing_operations",
            ).fetchall()
        digest, hello, finish = receipt
        assert digest and finish
        token_bytes = 43  # 32 random bytes in unpadded base64url.
        for body in (hello, finish):
            assert not any(
                hashlib.sha256(body[start:start + token_bytes]).digest() == digest
                for start in range(len(body) - token_bytes + 1)
            ), "plaintext credential persisted in pairing receipt"
        scenario.revoke_from_host(device)
        wait(device.cli_access_denied, timeout=25)
        assert not fault.errors, "pairing proxy failed before the intended response loss"
    finally:
        if process is not None and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        fault.close()


def test_delivery_queue_while_running(rust_scenario, rust_paired_device, rust_session_id):
    """A remote queued command is accepted once while the current native turn remains active."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued fixture") as (native, items):
        assert len(items) == 1
        accepted, = native_user_messages(scenario, native)
        assert accepted["source"]["rpcId"] != items[0]["rpcId"]
        current, = device.call("session", "queue", "list", session)["items"]
        assert current["item_id"] == items[0]["id"] and current["delivery_id"] == items[0]["rpcId"]


def _budget_at(device, scenario, session, *item):
    estimate = subprocess.run(
        ["node", str(ROOT / "tests/integration/drivers/delivery/budget-size.mjs"),
         scenario.host, device.identity["device_id"], session, *item],
        cwd=ROOT, capture_output=True, text=True, timeout=60, check=True,
    )
    budget = json.loads(estimate.stdout)
    below, at, above = budget["sizes"]
    assert below < at == budget["wire_limit"] < above
    assert budget["reference_fits_packet"] and budget["over"] == above
    return budget["at"]


def _run_delivery_driver(device, scenario, session, size, *item):
    result = subprocess.run(
        [str(ROOT / "target/debug/examples/delivery_driver"), str(device.config_path),
         scenario.host, session, str(size), *item],
        cwd=ROOT, env=device.env(), capture_output=True, text=True, timeout=150, check=False,
    )
    return result.returncode, json.loads(result.stdout)


def _read_large_native_queue(scenario, native):
    result = scenario.request("fixture.bulk", target="queue.read", params={"session_id": native})
    return [
        (item["id"], sum(len(block["text"]) for block in item["content"] if block["type"] == "text"))
        for item in result["items"]
    ]


@pytest.mark.relay_directory(max_object_bytes=16 * 1024 * 1024)
@pytest.mark.source_queue_probe
def test_queue_edit_encoded_envelope_budget_and_complete_response(rust_scenario, rust_paired_device, rust_session_id):
    """The encrypted edit boundary neither repeats a mutation nor truncates a native queue result."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "first fixture", "second fixture") as (native, items):
        first, second = [item["id"] for item in items]
        at = _budget_at(device, scenario, session, first)
        before = queue_update_count(scenario)
        for delta, expected in ((-1, "succeeded"), (0, "succeeded"), (1, "payload_too_large")):
            code, result = _run_delivery_driver(device, scenario, session, at + delta, first)
            assert result.get("status", result.get("error")) == expected
            assert (code == 0) == (delta <= 0)
        assert queue_update_count(scenario) == before + 2
        code, result = _run_delivery_driver(device, scenario, session, 2 * 1024 * 1024, second)
        assert code == 0 and result["status"] == "succeeded"
        source = _read_large_native_queue(scenario, native)
        assert source == [(first, at), (second, 2 * 1024 * 1024)]
        code, values = device.invoke("session", "queue", "list", session, success=False)
        assert code != 0 and values[-1]["error"]["code"] == "payload_too_large"
        assert values[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": session}}
        assert _read_large_native_queue(scenario, native) == source
        assert queue_update_count(scenario) == before + 3


@pytest.mark.relay_directory(max_object_bytes=16 * 1024 * 1024)
def test_queue_complete_response_exact_encrypted_boundary(rust_scenario, rust_paired_device, rust_session_id):
    """A complete native queue result is delivered byte-exactly at the encrypted result limit."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    limit = 16 * 1024 * 1024
    with held_native_queue(scenario, device, session, "synthetic initial queue", hold_timeout=90) as (native, items):
        item, = items

        def set_size(size):
            receipt = scenario.request("fixture.bulk", target="queue.update", params={
                "session_id": native, "item_id": item["id"], "op": "edit", "content": "x" * size,
            })
            assert receipt["outcome"] == "accepted"

        def uploaded_results():
            return {
                object_id: count for object_id, count in scenario.query(
                    "SELECT object_id,length_bytes FROM temporary_ciphertext_objects "
                    "WHERE purpose='PAYLOAD_PURPOSE_RESULT' AND state='ready'"
                )
            }

        def observe():
            before = uploaded_results()
            code, values = device.invoke("session", "queue", "list", session, success=False)
            created = {key: length for key, length in uploaded_results().items() if key not in before}
            return code, values[-1], list(created.values())

        probe = limit - 4096
        set_size(probe)
        code, result, lengths = observe()
        assert code == 0 and len(lengths) == 1
        assert result["data"]["items"][0]["blocks"][0]["text"] == "x" * probe
        exact = limit - (lengths[0] - probe)
        for delta in (-1, 0, 1):
            set_size(exact + delta)
            code, result, lengths = observe()
            assert _read_large_native_queue(scenario, native) == [(item["id"], exact + delta)]
            if delta <= 0:
                assert code == 0 and lengths == [limit + delta]
                assert result["data"]["items"][0]["blocks"][0]["text"] == "x" * (exact + delta)
            else:
                outcome = "success" if code == 0 else result.get("error", {}).get("code")
                if outcome != "payload_too_large":
                    raise FixtureOutcomeError("cli", outcome, result_lengths=lengths)
                assert result["data"] == {"target": {"host_id": scenario.host, "session_id": session}}
                assert lengths == []


@pytest.mark.capture_delivery_replay
@pytest.mark.source_queue_probe
def test_queue_denied_for_unpaired_and_revoked_token(rust_scenario, rust_paired_device, rust_session_id):
    """Unpaired clients and a revoked transport token cannot execute pending queue mutations."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    counters = scenario.directory / "source" / "source-counters"

    def reads():
        return counters.read_text(encoding="utf-8").splitlines().count("read-state")

    with held_native_queue(scenario, device, session, "synthetic queued fixture") as (native, source_queue):
        item = source_queue[0]["id"]
        before_updates, before_reads = queue_update_count(scenario), reads()
        stranger = Device(scenario.directory, "unpaired-queue")
        assert stranger.invoke("session", "queue", "list", session, success=False)[0] != 0
        assert stranger.invoke("session", "queue", "remove", session, "--item", item, success=False)[0] != 0
        assert queue_update_count(scenario) == before_updates and reads() == before_reads
        result = device.call("session", "queue", "edit", session, "--item", item, "synthetic authorized edit")
        assert result["command"]["status"] == "succeeded"
        accepted = queue_update_count(scenario)
        assert accepted == before_updates + 1
        updated, = scenario.request("queue.read", session_id=native)["items"]
        assert updated["id"] == item and updated["content"] == [{"type": "text", "text": "synthetic authorized edit"}]
        with scenario.fixture_bearer(device) as bearer:
            scenario.revoke_from_host(device)
            device_id = device.identity["device_id"]
            wait(lambda: scenario.sql(
                f"SELECT revoked_at IS NOT NULL FROM grants WHERE host_id='{scenario.host}' AND device_id='{device_id}'"
            ) == "1", timeout=20)
            before_reads = reads()
            code, envelopes = device.invoke("session", "queue", "list", session, success=False)
            assert code != 0 and envelopes[-1].get("error")
            assert reads() == before_reads
            with pytest.raises(RuntimeError, match="HTTP (401|403)"):
                scenario.replay_command(device, token_override=bearer)
        assert queue_update_count(scenario) == accepted


def test_pending_queue_chain(rust_scenario, rust_paired_device, rust_session_id):
    """Queue observations and explicit edits use the encrypted remote path."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued fixture") as (native, source_queue):
        queue = device.call("session", "queue", "list", session)
        assert queue["available"]
        queued, = queue["items"]
        item = queued["item_id"]
        assert item == source_queue[0]["id"]
        edit = device.call("session", "queue", "edit", session, "--item", item, "replacement fixture")
        assert edit["command"]["status"] == "succeeded" and edit["refresh"] == "current"
        refreshed, = device.call("session", "queue", "list", session)["items"]
        assert refreshed["item_id"] == item
        assert refreshed["blocks"] == [{"type": "text", "text": "replacement fixture"}]
        removed = device.call("session", "queue", "remove", session, "--item", item)
        assert removed["command"]["status"] == "succeeded"
        assert device.call("session", "queue", "list", session)["items"] == []
        assert scenario.request("queue.read", session_id=native)["items"] == []


@pytest.mark.relay_directory
@pytest.mark.source_prompt_receipt
def test_delivery_encoded_envelope_budget(rust_scenario, rust_paired_device, rust_session_id):
    """The complete encrypted request reaches DSH only within its relay budget."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session) as (native, _):
        at = _budget_at(device, scenario, session)
        for delta, expected in ((-1, "succeeded"), (0, "succeeded"), (1, "payload_too_large")):
            code, result = _run_delivery_driver(device, scenario, session, at + delta)
            assert result.get("status", result.get("error")) == expected
            assert (code == 0) == (delta <= 0)
            if delta <= 0:
                assert result["has_delivery_id"]
        assert [size for _, size in _read_large_native_queue(scenario, native)] == [at - 1, at]
        counters = scenario.directory / "source" / "source-counters"
        assert counters.read_text().splitlines().count("prompt") == 3


def test_delivery_denied_for_unpaired_and_revoked_devices(rust_scenario, rust_paired_device, rust_session_id):
    """Unpaired and revoked devices cannot deliver a message to the native source."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()

    def user_turns():
        return [event["seq"] for event in scenario.request("session.history", session_id=native)["events"]
                if is_native_user_input(event)]

    before = user_turns()
    stranger = Device(scenario.directory, "unpaired")
    assert stranger.send_exit(session) != 0
    assert user_turns() == before
    device.send_confirmed(session, "synthetic authorized fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    accepted = user_turns()
    assert len(accepted) == len(before) + 1
    with scenario.fixture_bearer(device) as bearer:
        device.revoke()
        with pytest.raises(RuntimeError, match="HTTP (401|403)"):
            scenario.replay_command(device, token_override=bearer)
    assert user_turns() == accepted


@pytest.mark.source_wait_probe
def test_wait_two_sessions_cancellation_isolation(rust_scenario, rust_paired_device, rust_session_id):
    """Cancelling one of two waits on one Core leaves the other wait, tail and Agents active."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    receipt = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    second = receipt["session_id"]
    assert second != session
    native = [item["sessionId"] for item in scenario.native_sessions()]
    assert len(native) == 2
    scenario.model.plan(hold=True)
    release = scenario.directory / "release-wait"
    observations = scenario.directory / "source" / "wait-probe.observations"

    def active():
        return {row["session_id"]: row["channel"] for row in scenario.owner("active_waits")}

    for target in (session, second):
        device.send_confirmed(target, "synthetic concurrent wait", delivery="start-if-idle")
    process = subprocess.Popen([
        str(ROOT / "target/debug/examples/wait_concurrency_driver"),
        str(device.config_path), session, second, str(release),
    ], cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(lambda: scenario.model.calls == 2, timeout=10)
        wait(lambda: release.with_suffix(".tail-ready").exists() and set(active()) == {session, second},
             timeout=12)
        channels = active()
        assert set(channels) == {session, second} and len(set(channels.values())) == 1
        release.touch()
        wait(lambda: set(active()) == {second} and "cancelled" in observations.read_text().splitlines(),
             timeout=5)
        stdout, _ = process.communicate(timeout=15)
        assert process.returncode == 0
        assert json.loads(stdout) == {
            "first_cancelled": True, "tail_active": True, "tail_resets": 1,
            "second_reason": "Timeout", "second_running": True,
        }
        assert all(scenario.request("session.state", session_id=item)["state"]["running"] for item in native)
        assert all(
            not any(event["type"] == "session/interrupted"
                    for event in scenario.request("session.history", session_id=item)["events"])
            for item in native
        )
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.source_wait_probe
def test_wait_revocation_aborts_only_observation(rust_scenario, rust_paired_device, rust_session_id):
    """Revocation aborts the encrypted observation without interrupting native work."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic revoked wait", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    observations = scenario.directory / "source" / "wait-probe.observations"
    process = subprocess.Popen(
        device.args("session", "wait", session, "--timeout", "20"),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        wait(lambda: "started" in observations.read_text().splitlines(), timeout=12)
        device.revoke()
        wait(lambda: "cancelled" in observations.read_text().splitlines(), timeout=8)
        stdout, _ = process.communicate(timeout=12)
        envelope = json.loads(stdout)
        assert process.returncode != 0 and envelope.get("error")
        assert envelope["error"]["code"] in {
            "revoked", "unauthorized", "forbidden", "not_paired", "unavailable", "expired",
        }
        Path("/reports/wait-revocation-diagnostic.json").write_text(json.dumps({
            "code": envelope["error"]["code"],
        }))
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def wait_after_channel_recovery(scenario, device, session, restart):
    import time

    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic channel recovery", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    observations = scenario.directory / "source" / "wait-probe.observations"
    process = subprocess.Popen(
        device.args("session", "wait", session, "--timeout", "20"), cwd=ROOT, env=device.env(),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    started = time.monotonic()
    try:
        wait(lambda: len(scenario.owner("active_waits")) == 1, timeout=10)
        first, = scenario.owner("active_waits")
        if restart:
            scenario.plugin.close()
            scenario.start_plugin()
        else:
            scenario.owner("close_wait_channel")
            wait(lambda: "cancelled" in observations.read_text().splitlines(), timeout=5)

        def replaced():
            active = scenario.owner("active_waits")
            return len(active) == 1 and active[0]["channel"] != first["channel"]

        wait(replaced, timeout=12)
        assert scenario.model.calls == 1
        assert scenario.request("session.state", session_id=native)["state"]["running"]
        scenario.model.release.set()
        stdout, _ = process.communicate(timeout=12)
        assert process.returncode == 0
        assert json.loads(stdout)["data"]["reason"] == "idle"
        assert time.monotonic() - started < 20
        assert scenario.model.calls == 1
    finally:
        scenario.model.release.set()
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.source_wait_probe
def test_wait_reconnect_after_host_restart(rust_scenario, rust_paired_device, rust_session_id):
    """A wait resumes after the Host restarts without restarting work or its deadline."""
    wait_after_channel_recovery(rust_scenario, rust_paired_device, rust_session_id, restart=True)


@pytest.mark.source_wait_probe
def test_wait_recovers_after_its_channel_closes(rust_scenario, rust_paired_device, rust_session_id):
    """The original deadline survives a verified channel replacement."""
    wait_after_channel_recovery(rust_scenario, rust_paired_device, rust_session_id, restart=False)


@pytest.mark.source_wait_probe
def test_wait_source_authorization_failure_is_not_retried(rust_scenario, rust_paired_device, rust_session_id):
    """An authenticated source denial is terminal and leaves the paired device authorized."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    device.send_confirmed(session, "synthetic source authorization", delivery="start-if-idle")
    marker = scenario.directory / "source" / "wait-probe.source-unauthorized"
    observations = scenario.directory / "source" / "wait-probe.observations"
    try:
        assert scenario.model.started.wait(timeout=15)
        marker.touch(exist_ok=False)
        code, values = device.invoke("session", "wait", session, "--timeout", "3", success=False)
        error = values[-1]["error"]
        assert code == 4 and error["code"] == "unauthorized" and error["layer"] == "source"
        assert "private fixture detail" not in json.dumps(values)
        assert not marker.exists()
        assert observations.read_text().splitlines() == ["started"]
        assert any(row["session_id"] == session for row in device.sessions(scenario.host))
        assert scenario.request("session.state", session_id=native)["state"]["running"]
        history = scenario.request("session.history", session_id=native)
        assert not any(event["type"] == "session/interrupted" for event in history["events"])
    finally:
        scenario.model.release.set()


def test_delivery_other_paired_device_cannot_replay_another_device_command(
    rust_scenario, rust_paired_device, rust_session_id,
):
    """A separately paired device cannot replay another device's encrypted delivery."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    second = scenario.pair(namespace="delivery-second-device")
    assert second.identity["device_id"] != device.identity["device_id"]

    def user_turns():
        return [event["seq"] for event in scenario.request("session.history", session_id=native)["events"]
                if is_native_user_input(event)]

    device.send_confirmed(session, "synthetic first device delivery", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    before = user_turns()
    assert len(before) == 1
    with scenario.fixture_bearer(second) as bearer, pytest.raises(RuntimeError, match="HTTP (401|403)"):
        scenario.replay_command(device, token_override=bearer)
    assert user_turns() == before
    second.send_confirmed(session, "synthetic second device delivery", delivery="start-if-idle")
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    assert len(user_turns()) == len(before) + 1


def test_wait_offline_is_not_a_cached_observation(rust_scenario, rust_paired_device, rust_session_id):
    """An offline Host cannot turn cached session state into a successful wait."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    assert any(item["session_id"] == session for item in device.sessions(scenario.host))
    scenario.plugin.close()
    wait(lambda: any(row["host_id"] == scenario.host and not row["online"] for row in device.hosts()), timeout=40)
    code, values = device.invoke("session", "wait", session, "--timeout", "2", success=False)
    assert code == 5
    assert values[-1]["data"] == {"target": {"host_id": scenario.host, "session_id": session}}
    assert values[-1]["error"]["code"] in {"host_offline", "unavailable"}
    assert any(item["session_id"] == session for item in device.sessions(scenario.host))


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_question_revoked_device_cannot_query_answer_or_cancel(rust_scenario, rust_paired_device, rust_session_id):
    """A revoked device cannot access a pending question through list, answer or cancellation."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    try:
        batch = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "revoked-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        attempts = [
            ("session", "question", "list", session),
            guarded_answer_args(session, batch, answer),
            ("session", "question", "cancel", session, "--command", "revoked-fixture"),
        ]
        stale_devices = []
        for index in range(len(attempts)):
            directory = scenario.directory / f"stale-question-device-{index}"
            directory.mkdir()
            shutil.copytree(device.instance_dir, directory / "client")
            stale = Device(directory)
            stale.identity = device.identity
            stale_devices.append(stale)
        before = scenario.model.calls
        scenario.revoke_from_host(device)
        wait(device.cli_access_denied, timeout=25)
        for stale, args in zip(stale_devices, attempts, strict=True):
            code, envelopes = stale.invoke(*args, success=False)
            assert code != 0
            assert "Fixture question" not in json.dumps(envelopes)
        assert native_answer_count(scenario, "open") == 0
        assert scenario.model.calls == before
        pending, = scenario.request("question.list", session_id=native)["items"]
        assert pending["state"] == "open"
    finally:
        scenario.model.release.set()


@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_question_foreign_session_batch_does_not_settle(rust_scenario, rust_paired_device, rust_session_id):
    """A valid guard from another session neither settles nor exposes its original question."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    assert other != session
    assert device.call("session", "question", "list", other)["batches"] == []
    try:
        batch = start_tool_question(scenario, device, session, native, "open")
        answer = scenario.directory / "foreign-answer.json"
        answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
        code, response = device.invoke(*guarded_answer_args(other, batch, answer), success=False)
        assert code == 8 and response[-1]["error"]["code"] == "conflict"
        assert "Fixture question" not in json.dumps(response)
        assert native_answer_count(scenario, "open") == 0
        current, = device.call("session", "question", "list", session)["batches"]
        assert current == batch
        assert device.call(*guarded_answer_args(session, batch, answer))["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert native_answer_count(scenario, "open") == 1
    finally:
        scenario.model.release.set()


# Attachment fixture helpers. The authority and this module share one
# deterministic byte rule; the expected file is rebuilt locally rather than
# trusting the relay's digest alone.
def _fixture_attachment_bytes(size, seed):
    return bytes(
        (seed * 131 + index * 17 + ((index >> 8) * 7)) & 0xFF
        for index in range(size)
    )


def _download_and_verify(device, reference, directory, session_id, host, expected, name, media_type):
    directory.mkdir()
    code, values, stderr = device.download(reference, directory, session_id, host=host)
    assert code == 0, "verified attachment download failed"
    assert len(values) == 1, "download must keep exactly one stdout envelope"
    data = values[-1]["data"]
    path = Path(data["path"])
    assert path.parent == directory and path.name == name
    assert data["name"] == name and data["media_type"] == media_type
    assert data["bytes"] == len(expected)
    assert data["sha256"] == hashlib.sha256(expected).hexdigest()
    assert data["verified"] is True
    assert path.read_bytes() == expected
    progress = [json.loads(line) for line in stderr.splitlines() if line.strip()]
    assert progress, "download must report progress on stderr"
    assert all(event.get("event") == "download_progress" for event in progress)
    assert progress[-1]["received"] == len(expected) == progress[-1]["total"]
    return data


def _attachment_row(history, name):
    rows = [row for row in history["attachments"] if row["name"] == name]
    assert len(rows) == 1, "history must expose exactly one attachment occurrence"
    return rows[0]


def _native_download_file(scenario, device, session, size, seed, name):
    """Commit deterministic bytes via a tool executed by the actual DSH Agent."""
    native = scenario.only_native_session()
    fixture = scenario.directory / "source" / "transcript.download-file"
    fixture.write_text(json.dumps({"size": size, "seed": seed, "name": name}), encoding="utf-8")
    scenario.model.plan("tool-attachment")
    device.send_confirmed(session, "synthetic attachment tool turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    return native, _fixture_attachment_bytes(size, seed)


@pytest.mark.source_transcript_probe
@pytest.mark.relay_directory(retention="24h")
def test_attachment_history_and_verified_download(rust_scenario, rust_paired_device, rust_session_id):
    """Native tool and user attachments are discovered and verified across the encrypted download path."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    file_name, image_name = "fixture-report.bin", "fixture-image.png"
    native, file_bytes = _native_download_file(scenario, device, session, 2 * 1024 * 1024 + 12345, 7, file_name)
    image_data = (
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg=="
    )
    image_bytes = base64.b64decode(image_data)
    scenario.model.plan()
    inserted = scenario.request("session.send", session_id=native, request_id="native-image-upload",
                                content="fixture image", attachments=[{
                                    "type": "image", "mediaType": "image/png", "name": image_name, "data": image_data,
                                }])
    assert inserted["outcome"] == "accepted"
    scenario.wait_for_assistant(native, count=3)
    scenario.wait_for_idle(native)
    history = device.history(session)
    file_row = _attachment_row(history, file_name)
    image_row = _attachment_row(history, image_name)
    for row, data in ((file_row, file_bytes), (image_row, image_bytes)):
        assert row["size"] == len(data) and row["available"] is True
        command = shlex.split(row["save_command"])
        assert command[:7] == [
            "whalerein", "session", "download", session, row["reference"], "--host", scenario.host,
        ]
    _download_and_verify(device, file_row["reference"], scenario.directory / "file-download",
                         session, scenario.host, file_bytes, file_name, "application/octet-stream")
    _download_and_verify(device, image_row["reference"], scenario.directory / "image-download",
                         session, scenario.host, image_bytes, image_name, "image/png")


@pytest.mark.source_transcript_probe
def test_attachment_foreign_scope_and_wrong_reference_fail_closed(rust_scenario, rust_paired_device, rust_session_id):
    """Native attachment occurrences cannot be reused across device, session or Host scope."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    _native_download_file(scenario, device, session, 256 * 1024, 3, "scoped-fixture.bin")
    reference = _attachment_row(device.history(session), "scoped-fixture.bin")["reference"]
    second = scenario.pair(namespace="foreign-attachment-client")
    other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    foreign_dir = scenario.directory / "foreign-download"
    foreign_dir.mkdir()
    code, values, _ = second.download(reference, foreign_dir, other, host=scenario.host, success=False)
    assert code == 3 and values[-1]["error"]["code"] == "not_found"
    assert list(foreign_dir.iterdir()) == []

    wrong_ref_dir = scenario.directory / "wrong-ref-download"
    wrong_ref_dir.mkdir()
    code, values, _ = device.download("0" * 64, wrong_ref_dir, session, host=scenario.host, success=False)
    assert code == 3 and values[-1]["error"]["code"] == "not_found"
    assert list(wrong_ref_dir.iterdir()) == []

    wrong_host_dir = scenario.directory / "wrong-host-download"
    wrong_host_dir.mkdir()
    code, values, _ = device.download(reference, wrong_host_dir, session, host="host-foreign-scope", success=False)
    assert code != 0 and values[-1]["error"]["code"] in {"not_paired", "not_found", "unavailable", "unauthorized"}
    assert list(wrong_host_dir.iterdir()) == []


@pytest.mark.source_transcript_probe
@pytest.mark.relay_directory(retention="24h")
def test_attachment_revocation_fences_in_flight_download_then_regrant_succeeds(rust_scenario, rust_paired_device, rust_session_id):
    """Revoking during a real native file read fences the save and a new grant can read the same occurrence."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    name = "fenced-fixture.bin"
    _, expected = _native_download_file(scenario, device, session, 512 * 1024, 5, name)
    reference = _attachment_row(device.history(session), name)["reference"]
    destination = scenario.directory / "fenced-download"
    destination.mkdir()
    source = scenario.directory / "source"
    gate = source / "transcript.hold-download"
    gate.touch(exist_ok=False)
    process = subprocess.Popen(
        device.args("session", "download", session, reference, "--to", str(destination), "--host", scenario.host),
        cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        wait((source / "transcript.download").is_file, timeout=30, process=scenario.source_process)
        scenario.revoke_from_host(device)
        gate.unlink()
        stdout, _ = process.communicate(timeout=45)
        assert process.returncode != 0
        values = [json.loads(line) for line in stdout.splitlines() if line.strip()]
        assert values and values[-1]["error"]["code"] in {
            "revoked", "unauthorized", "forbidden", "not_paired", "unavailable", "expired", "channel_replaced",
        }
        assert list(destination.iterdir()) == []
    finally:
        gate.unlink(missing_ok=True)
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)

    fresh = scenario.pair(namespace="client-regrant")
    code, envelopes, _ = fresh.download(reference, destination, session, host=scenario.host, success=False)
    assert code == 3 and envelopes[-1]["error"]["code"] == "not_found"
    assert list(destination.iterdir()) == []
    fresh_reference = _attachment_row(fresh.history(session), name)["reference"]
    _download_and_verify(fresh, fresh_reference, scenario.directory / "regrant-download",
                         session, scenario.host, expected, name, "application/octet-stream")


@pytest.mark.source_transcript_probe
@pytest.mark.attachment_policy(total=64 * 1024)
@pytest.mark.relay_directory(retention="24h")
def test_attachment_total_budget_rejects_before_save(rust_scenario, rust_paired_device, rust_session_id):
    """The configured Rust Host attachment limit rejects a real DSH file before saving it."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    name = "oversize-fixture.bin"
    _, expected = _native_download_file(scenario, device, session, 128 * 1024, 2, name)
    row = _attachment_row(device.history(session), name)
    assert row["size"] == len(expected)
    destination = scenario.directory / "oversize-download"
    destination.mkdir()
    code, values, _ = device.download(row["reference"], destination, session, host=scenario.host, success=False)
    assert code == 5 and values[-1]["error"]["code"] == "payload_too_large"
    assert list(destination.iterdir()) == []


@pytest.mark.source_transcript_probe
@pytest.mark.attachment_policy(chunk=8192)
@pytest.mark.relay_directory(retention="24h")
def test_attachment_configured_chunk_budget_transfers_multipart(rust_scenario, rust_paired_device, rust_session_id):
    """The Rust DSH adapter reads exact bounded parts from the App Server."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    name = "multipart-fixture.bin"
    _, expected = _native_download_file(scenario, device, session, 96 * 1024 + 77, 9, name)
    reference = _attachment_row(device.history(session), name)["reference"]
    _download_and_verify(device, reference, scenario.directory / "multipart-download", session, scenario.host,
                         expected, name, "application/octet-stream")
    counts = scenario.directory / "native-attachment-pulls"
    actual = [tuple(map(int, line.split())) for line in counts.read_text().splitlines()]
    assert actual == [(offset, min(8192, len(expected) - offset)) for offset in range(0, len(expected), 8192)]


@pytest.mark.source_approval_probe
def test_send_queued_behind_unrelated_input_never_claims_input(rust_scenario, rust_paired_device, rust_session_id):
    """A queued send cannot claim a different operation's still-pending native approval."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    pending, = scenario.request("approval.list", session_id=native)["items"]

    def user_turns():
        return [event["seq"] for event in scenario.request("session.history", session_id=native)["events"]
                if is_native_user_input(event)]

    before = user_turns()
    assert before
    code, values = device.invoke(
        "session", "send", session, "queued behind unrelated input",
        "--delivery", "enqueue-after-run", "--timeout", "5", success=False,
    )
    assert code in (0, 7)
    envelope = values[-1]
    data = envelope.get("data") or {}
    reply = data.get("reply") or {}
    assert reply.get("state") in ("pending", "uncertain") or envelope.get("error", {}).get("code") in (
        "unknown", "uncertain",
    )
    assert not data.get("input_kinds")
    assert not reply.get("input_kinds")
    assert [item["approval_id"] for item in device.approvals(session)] == [approval["approval_id"]]
    assert scenario.request("approval.list", session_id=native)["items"] == [pending]
    assert user_turns() == before


def test_history_cache_returns_the_synced_page(rust_scenario, rust_paired_device, rust_session_id):
    """An explicit cache read returns the typed window already installed by a native watch."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    receipt = device.send_confirmed(session, "cache fixture message", delivery="start-if-idle")
    assistant, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    expected = {receipt["delivery_id"], assistant["data"]["message"]["id"]}
    observe_cached_window(device, scenario.host, session, expected)
    online = device.history(session)
    page = device.call("session", "history", session, "--cache", "--host", scenario.host)
    assert page["source"] == "cache" and page["projection"] == online["projection"]
    assert page["messages"] == online["messages"]
    messages = {message["message_id"]: message for message in page["messages"]}
    assert expected <= messages.keys()
    assert any(block.get("text") == "cache fixture message" for block in messages[receipt["delivery_id"]]["blocks"])
    assert page["continuation"] is None or isinstance(page["continuation"], str)
