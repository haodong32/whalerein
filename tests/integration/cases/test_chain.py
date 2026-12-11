"""Independent CLI journeys through the real Linux product stack."""

import hashlib
import json
import os
import re
import subprocess
from pathlib import Path
import pytest

from environment import ROOT, wait
from native_history_helpers import observe_cached_window, wait_for_cached_window

pytestmark = pytest.mark.chain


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


def is_native_user_input(event):
    # DSH also records runtime, skill and time context as user/message events.
    return event["type"] == "user/message" and event["data"].get("source", {}).get("kind") == "user"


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


def test_revoke(rust_scenario, rust_paired_device):
    """When the paired device is revoked, Access rejects its old token and authenticated remote
    session queries fail.
    """
    rust_paired_device.revoke()
    wait(rust_paired_device.cli_access_denied, timeout=25)
    assert rust_paired_device.sessions_exit(rust_scenario.host) != 0


def committed_native_send(scenario, device, session, native):
    """Wait for a real committed turn before sampling the history head."""
    receipt = device.send_confirmed(session, "synthetic recorded turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    return receipt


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

