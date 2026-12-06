"""Cross-component operator journeys (JRNY-01 .. JRNY-21).

Each case follows one user-visible journey through the real Linux product
stack. Unit behavior is covered elsewhere; these cases only assert outcomes
that appear when Access, the broker, the Host plugin, the CLI and PostgreSQL
are combined. A failing case that exposes a product defect is kept as written
and reported with its owner domain instead of being weakened.
"""

import json
import subprocess
import time
import urllib.error
import urllib.request
import uuid

import pytest

from environment import Device, ROOT, wait
from native_creation_helpers import second_native_host, shared_session_alias
from native_pairing_helpers import lost_secondary_finish
from native_question_helpers import native_answer_count, question_tool_result, start_tool_question
from native_queue_helpers import native_user_messages
from native_history_helpers import observe_cached_window, wait_for_cached_window

from journey_helpers import (
    PairingInterruption,
    answer_question,
    effects,
    host_online,
    invitation,
    invoke_approval,
    live_grants,
    pending_commands,
    restart_access,
    restart_broker,
    restart_plugin,
    rewind_for_next_day,
    rewrite_config,
    rotate_tls_certificate,
    row_count,
    sql,
    start_broker,
    stop_broker,
    stop_process,
    continue_process,
    wait_online,
)

pytestmark = pytest.mark.chain


def _session(scenario):
    return scenario.dsh.create_session()


def _event(value):
    return value.get("data", {}).get("event") or {}


def _texts(event):
    return [block.get("text", "") for block in event.get("blocks", [])]


# --- JRNY-01 ----------------------------------------------------------------


@pytest.mark.description(
    "A fresh self-hosted installation follows the documented commands from an empty database through invitation, pairing, creation, send and tail to its first committed message."
)
def test_journey_first_self_hosted_message(rust_scenario):
    """The freshly enrolled Host reaches its first committed reply through the operator CLI."""
    scenario = rust_scenario
    device = Device(scenario.directory)
    for table in ("grants", "requests", "devices"):
        assert scenario.sql(f"SELECT count(*) FROM {table}") == "0"
    code, values = device.invoke("host", "list", success=False)
    assert code == 4 and values[-1]["error"]["code"] == "not_paired"

    scenario.pair_device(device, scenario.create_invitation()["pairingUri"])
    wait_online(device, scenario.host)
    hosts = device.hosts()
    assert [row["host_id"] for row in hosts] == [scenario.host] and hosts[0]["online"]
    assert device.sessions(scenario.host) == []
    created = device.call("session", "create", "--host", scenario.host)
    receipt = created["lifecycle_receipt"]
    assert created["status"] == "succeeded" and receipt["disposition"] == "READY"
    session, native = receipt["session_id"], scenario.only_native_session()

    watch = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "30")
    try:
        watch.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(device, scenario.host, session)
        delivered = device.send_confirmed(session, "first self-hosted message", delivery="start-if-idle")
        assistant, = scenario.wait_for_assistant(native)
        reply_id = assistant["data"]["message"]["id"]
        reply = _event(watch.wait(lambda value: _event(value).get("message_id") == reply_id, timeout=20))
        assert reply["role"] == "ASSISTANT" and _texts(reply) == ["native fixture response"]
        assert reply["session"] == {"host_id": scenario.host, "session_id": session}
        assert any(_event(value).get("message_id") == delivered["delivery_id"] and
                   _texts(_event(value)) == ["first self-hosted message"] for value in watch.values)
        scenario.wait_for_idle(native)
        assert scenario.model.calls == 1
    finally:
        watch.close()

    doctor = device.call("doctor")
    assert doctor["address"].rstrip("/") == "http://127.0.0.1:18080"
    assert doctor["commands"] == {"non_terminal": 0, "unknown": 0}
    assert pending_commands(device) == []


# --- JRNY-03 ----------------------------------------------------------------


@pytest.mark.description(
    "When an approval expires while the operator is away, the stale card fails with approval_expired and wait never reports a phantom pending input."
)
@pytest.mark.source_approval_probe(ttl_ms=5_000)
def test_journey_approval_expires_while_away(rust_scenario, rust_paired_device, rust_session_id):
    """An expired native approval executes no protected effect and clears pending input."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    assert device.approvals(session) == [card] and card["expires_at_unix_ms"] > 0
    wait(lambda: bool(scenario.approval_facts()), timeout=12, process=scenario.source_process)
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]
    assert device.approvals(session) == []

    code, values = invoke_approval(device, "approve", card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_expired"
    assert values[-1].get("data") is None
    # The expired tool decision is durable before DSH finishes its enclosing turn.
    scenario.wait_for_idle(native)
    observation = device.call("session", "wait", session, "--timeout", "8")
    assert observation["reason"] == "idle"
    assert observation["state"]["pending_input"] == [] and not observation["state"]["running"]
    assert not scenario.request("session.state", session_id=native)["state"]["running"]
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]


# --- JRNY-04 ----------------------------------------------------------------


@pytest.mark.description(
    "When the network path to Access and the broker changes, the Host leaves presence, a live watcher rebuilds its channel and later live output arrives exactly once."
)
def test_journey_network_path_change_rebuilds_the_channel(rust_scenario, rust_paired_device, rust_session_id):
    """A broker/Access path change establishes a new watch and delivers subsequent native work once."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "before path change", delivery="start-if-idle")
    original, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    watch = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "90")
    try:
        watch.wait_for_baseline(session, host=scenario.host)
        previous, = scenario.owner("active_watch_heads")
        stop_broker(scenario)
        wait_online(device, scenario.host, online=False, timeout=30)
        start_broker(scenario)
        restart_access(scenario)
        wait_online(device, scenario.host, timeout=45)
        wait(lambda: any(row[0] != previous[0] for row in scenario.owner("active_watch_heads")), timeout=30)

        assert scenario.request("session.send", session_id=native, request_id="source-after-path-change",
                                content="native fixture output")["outcome"] == "accepted"
        first = scenario.wait_for_assistant(native, count=2)[1]["data"]["message"]["id"]
        watch.wait(lambda value: _event(value).get("message_id") == first, timeout=25)
        scenario.wait_for_idle(native)
        sent = device.send_confirmed(session, "after path change", delivery="start-if-idle")
        second = scenario.wait_for_assistant(native, count=3)[2]["data"]["message"]["id"]
        watch.wait(lambda value: _event(value).get("message_id") == second, timeout=25)
        assert any(_event(value).get("message_id") == sent["delivery_id"] for value in watch.values)
        received = [_event(value).get("message_id") for value in watch.values if _event(value).get("role") == "ASSISTANT"]
        assert received.count(first) == received.count(second) == 1
        assert original["data"]["message"]["id"] not in received
    finally:
        watch.close()


# --- JRNY-05 ----------------------------------------------------------------


@pytest.mark.description(
    "Two watchers on one session see the mid-join baseline only as history, then both see each new live message exactly once."
)
def test_journey_two_watchers_baseline_and_live_boundary(rust_scenario, rust_paired_device, rust_session_id):
    """Two verified watchers receive the same fresh native messages without replaying their baseline."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    before = device.send_confirmed(session, "baseline fixture", delivery="start-if-idle")
    reply, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    baseline = {before["delivery_id"], reply["data"]["message"]["id"]}
    first = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "60")
    other = None
    try:
        first.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(device, scenario.host, session, baseline)
        second = scenario.pair(namespace="second-watcher")
        other = second.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "60")
        other.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(second, scenario.host, session, baseline)
        assert len(scenario.owner("active_watch_heads")) == 2

        sent = device.send_confirmed(session, "live boundary fixture", delivery="start-if-idle")
        reply_id = scenario.wait_for_assistant(native, count=2)[1]["data"]["message"]["id"]
        scenario.wait_for_idle(native)
        for watch in (first, other):
            watch.wait(lambda value: _event(value).get("message_id") == reply_id, timeout=25)
            new = [_event(value)["message_id"] for value in watch.values
                   if _event(value).get("type") == "message" and _event(value).get("role") in {"USER", "ASSISTANT"}]
            assert new == [sent["delivery_id"], reply_id] and baseline.isdisjoint(new)
    finally:
        first.close()
        if other is not None:
            other.close()


# --- JRNY-06 ----------------------------------------------------------------


@pytest.mark.description(
    "When one operator approves while a second operator sends, the second operator's stale approval card fails with approval_already_resolved and the source decides once."
)
@pytest.mark.source_approval_probe
def test_journey_stale_approval_card_after_a_second_operator(rust_scenario, rust_paired_device, rust_session_id):
    """A second operator's queued prompt does not let their stale card repeat the first decision."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    second = scenario.pair(namespace="second-approval-operator")
    card = scenario.start_approval(device, session)
    stale, = second.approvals(session)
    assert stale["approval_id"] == card["approval_id"] and stale["digest"] == card["digest"]

    queued = second.send_confirmed(session, "operator B send fixture", delivery="enqueue-after-run")
    assert any(item["rpcId"] == queued["delivery_id"] for item in scenario.request("queue.read", session_id=native)["items"])
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    wait(lambda: bool(scenario.approval_facts()), timeout=10, process=scenario.source_process)
    original = [{"decision": "allowed-once", "effect": True}]
    assert scenario.approval_facts() == original

    code, values = invoke_approval(second, "approve", stale)
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert values[-1].get("data") is None
    assert scenario.approval_facts() == original
    assert second.approvals(session) == []


# --- JRNY-08 ----------------------------------------------------------------


@pytest.mark.description(
    "Across a simulated day boundary the 24 hour sweep removes expired invitations and clears aged request bodies while the uncertain command identity, its recovery and last night's cached history survive; epoch-6 queries leave no durable row to sweep."
)
def test_journey_cross_day_cleanup_and_recovery(rust_scenario, rust_paired_device, rust_session_id):
    """Access retention clears bodies while native history and the command identity remain recoverable."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first = device.send_confirmed(session, "last night fixture", delivery="start-if-idle")
    reply, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    observe_cached_window(device, scenario.host, session, (first["delivery_id"], reply["data"]["message"]["id"]))
    assert scenario.create_invitation()["pairingUri"]

    command = uuid.uuid4().hex
    scenario.owner("drop_command_reply", command_id=command)
    prompt = "uncertain command fixture"
    code, values = device.invoke(
        "session", "send", session, "--detach", "--delivery", "start-if-idle",
        "--operation-id", command, "--", prompt, success=False,
    )
    assert code in (0, 7) and values[-1]["data"]["operation_id"] == command
    wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
    assert len(scenario.wait_for_assistant(native, count=2)) == 2
    scenario.wait_for_idle(native)
    assert any(row["operation_id"] == command for row in device.call("operation", "list")["sends"])
    assert scenario.sql("SELECT count(*) FROM requests WHERE kind=2") == "0"

    # Age only this isolated Access database. Its cleanup worker owns removal
    # of expired invitations and retained request bodies after restart.
    past = time.time_ns() // 1_000_000 - 25 * 60 * 60 * 1_000
    scenario.sql_script(f"UPDATE requests SET expires_at={past}, created_at={past};"
                        f"UPDATE pairing_tokens SET expires_at={past}, created_at={past}")
    expired_invitations = f"SELECT count(*) FROM pairing_tokens WHERE expires_at <= {past}"
    assert int(scenario.sql(expired_invitations)) > 0
    restart_access(scenario)
    wait_online(device, scenario.host, timeout=45)
    scenario.restart_source()
    wait_online(device, scenario.host)
    # The restarted Rust Host issues a fresh invitation of its own.
    wait(lambda: scenario.sql(expired_invitations) == "0", timeout=25)
    assert scenario.sql("SELECT count(*) FROM requests WHERE kind=2") == "0"
    assert scenario.sql(f"SELECT count(*) FROM requests WHERE command_id='{command}'") == "1"
    wait(lambda: scenario.sql(f"SELECT bodies_cleared FROM requests WHERE command_id='{command}'") == "1", timeout=20)
    assert any(row["operation_id"] == command for row in device.call("operation", "list")["sends"])

    before = native_user_messages(scenario, native)
    recovered = device.call("operation", "recover", command)
    assert recovered["operation_id"] == command and recovered["receipt"]["command_id"] == command
    assert recovered["reply"]["state"] == "committed" and recovered["read_error"] is None
    assert native_user_messages(scenario, native) == before
    assert [message["source"]["rpcId"] for message in before] == [first["delivery_id"], command]
    cached = device.call("session", "history", session, "--cache")
    assert cached["source"] == "cache"
    assert first["delivery_id"] in {row["message_id"] for row in cached["messages"]}


# --- JRNY-09 ----------------------------------------------------------------


@pytest.mark.description(
    "A plugin upgrade in the middle of a task changes advertised capabilities and still recovers the old command id from the Host journal without replaying it."
)
def test_journey_plugin_upgrade_mid_task(scenario, paired_device):
    """Capabilities change on upgrade; the old command identity is recovered, never replayed."""
    session = _session(scenario)
    scenario.dsh.start_running(session)
    paired_device.send(session, "queued during the long task")

    marker = scenario.directory / "plugin" / "gx-drop-terminal"
    marker.write_text("armed")
    request_id = uuid.uuid4().hex
    code, values = paired_device.invoke(
        "session", "send", session, "--detach", "--operation-id", request_id,
        "mid task upgrade command", success=False,
    )
    assert not marker.exists()
    assert code in (0, 7)
    assert values[-1]["data"]["operation_id"] == request_id
    records = paired_device.call("operation", "list")["sends"]
    assert any(record["operation_id"] == request_id for record in records)
    queued_before = scenario.dsh.snapshot(session)["summary"]["queuedPrompts"]
    assert queued_before == 2

    restart_plugin(scenario, extra_env={"WHALEREIN_PENDING_QUEUE_ENABLED": "false"})
    wait_online(paired_device, scenario.host)

    listed = next(
        row for row in paired_device.sessions(scenario.host) if row["session_id"] == session
    )
    assert listed["source_capabilities"]["pending_queue_read"] is False
    code, values = paired_device.invoke(
        "session", "queue", "list", "--session", session, success=False
    )
    assert code == 9 and values[-1]["error"]["code"] == "unsupported_capability"

    scenario.dsh.process.control("idle", session_id=session)
    wait(lambda: scenario.dsh.snapshot(session)["summary"]["queuedPrompts"] == 0)
    queued_before_recovery = scenario.dsh.snapshot(session)["summary"]["queuedPrompts"]
    before_recovery = effects(scenario, "sendUserMessage")
    recovered = paired_device.call("operation", "recover", request_id)
    assert recovered["operation_id"] == request_id
    assert recovered["receipt"]["command_id"] == request_id
    assert recovered["reply"]["state"] == "committed"
    assert effects(scenario, "sendUserMessage") == before_recovery
    assert scenario.dsh.snapshot(session)["summary"]["queuedPrompts"] == queued_before_recovery


# --- JRNY-10 ----------------------------------------------------------------


@pytest.mark.description(
    "An Access upgrade in the middle of pairing and of an in-flight request never leaves a half grant, a false success or a duplicated source call."
)
def test_journey_access_upgrade_during_pairing_and_requests(scenario):
    """An Access restart during pairing or a command is explicit and non-duplicating."""
    device = Device(scenario.directory)
    proxy = PairingInterruption(drop_at="hello")
    try:
        link = invitation(scenario)
        code, _ = device.invoke("host", "connect", "--invite-stdin", "--yes", stdin_text=proxy.route(link), success=False)
        assert code != 0 and proxy.lost.is_set()
        assert row_count(scenario.schema, "grants") == 0
    finally:
        proxy.close()

    # Operator-driven upgrade: rotate the deployment credentials with the restart.
    scenario.env["WHALEREIN_ADMIN_TOKEN"] = uuid.uuid4().hex
    scenario.admin = scenario.env["WHALEREIN_ADMIN_TOKEN"]
    scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"] = uuid.uuid4().hex
    restart_access(scenario)
    restart_plugin(scenario)

    # The interrupted invitation was never consumed, so the same link still pairs.
    device.identity = device.pair(link)
    assert live_grants(scenario.schema, device.identity["device_id"]) == 1
    session = _session(scenario)
    device.sessions(scenario.host)

    scenario.dsh.process.control("hang_next", method_name="sendUserMessage")
    before = effects(scenario, "sendUserMessage")
    attempt = subprocess.Popen(
        [*device.args(),
            "session", "send", session,
            "in-flight during upgrade",
        ],
        cwd=ROOT,
        env=device.env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        wait(lambda: effects(scenario, "sendUserMessage") == before + 1, timeout=20)
        # The command reached the Host and is hung at the source; the upgrade starts.
        scenario.access.close()
        output, _ = attempt.communicate(timeout=40)
        assert attempt.returncode != 0
        envelopes = [json.loads(line) for line in output.splitlines() if line.strip()]
        assert envelopes and envelopes[-1].get("error")
        assert "reply" not in (envelopes[-1].get("data") or {})
    finally:
        if attempt.poll() is None:
            attempt.kill()
            attempt.communicate(timeout=5)

    assert effects(scenario, "sendUserMessage") == before + 1
    scenario.start_access()
    wait_online(device, scenario.host, timeout=45)
    assert effects(scenario, "sendUserMessage") == before + 1
    for pending in pending_commands(device):
        device.invoke("operation", "recover", pending["request_id"], success=False)
    assert effects(scenario, "sendUserMessage") == before + 1

    # Releasing the hung command requires a Host restart; afterwards a new send works once.
    restart_plugin(scenario)
    wait_online(device, scenario.host)
    device.send_confirmed(session, "after the Access upgrade")
    assert effects(scenario, "sendUserMessage") == before + 2


# --- JRNY-11 ----------------------------------------------------------------


@pytest.mark.description(
    "After a Host identity change the pinned fingerprint stops the channel with host_fingerprint_mismatch, keeps local authorization, and the documented local recovery path still works."
)
def test_journey_host_identity_loss_guidance(rust_scenario, rust_paired_device, rust_session_id):
    """A fingerprint mismatch fences delivery and leaves explicit recovery available."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    paired_device.send_confirmed(session, "before the identity change", delivery="start-if-idle")
    scenario.wait_for_idle(native)
    before = native_user_messages(scenario, native)

    rewrite_config(
        paired_device, lambda config: config.__setitem__("host_fingerprint", "00" * 32)
    )
    code, values = paired_device.invoke(
        "session", "send", session, "--detach", "after the identity change", success=False
    )
    assert code == 8 and values[-1]["error"]["code"] == "host_fingerprint_mismatch"
    assert values[-1]["data"]["target"] == {"host_id": scenario.host, "session_id": session}
    assert native_user_messages(scenario, native) == before
    mismatch_message = values[-1]["error"]["message"]
    # Local authorization is preserved, so recovery does not silently log the user out.
    assert scenario.host in {row["host_id"] for row in paired_device.hosts()}
    assert live_grants(scenario.schema, paired_device.identity["device_id"]) == 1

    # The documented last-resort local recovery is available and explicit.
    paired_device.call("device", "forget", "--local-only", "--yes")
    code, values = paired_device.invoke("host", "list", success=False)
    assert code == 4 and values[-1]["error"]["code"] == "not_paired"

    assert any(
        hint in mismatch_message
        for hint in ("whalerein host connect", "whalerein device forget", "revoke", "re-pair")
    ), "a changed Host fingerprint must name the explicit revoke/forget/re-pair path"


# --- JRNY-13 ----------------------------------------------------------------


@pytest.mark.description(
    "An approval click while the Host is offline is not applied, the approval stays pending after reconnect, and exactly one later decision settles it."
)
@pytest.mark.source_approval_probe
def test_journey_approval_click_while_host_offline(rust_scenario, rust_paired_device, rust_session_id):
    """The offline click has no native effect and an explicit retry settles the original card."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    card = scenario.start_approval(device, session)
    scenario.plugin.close()
    wait_online(device, scenario.host, online=False, timeout=35)
    offline_code, offline = invoke_approval(device, "approve", card)
    assert offline_code != 0 and (offline[-1].get("data") or {}).get("status") != "succeeded"
    assert scenario.approval_facts() == []

    scenario.start_plugin()
    wait_online(device, scenario.host)
    assert device.approvals(session) == [card]
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native)
    settled = [{"decision": "allowed-once", "effect": True}]
    assert scenario.approval_facts() == settled
    code, values = invoke_approval(device, "approve", card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert scenario.approval_facts() == settled and device.approvals(session) == []


# --- JRNY-14 ----------------------------------------------------------------


@pytest.mark.description(
    "After an overnight disconnect with both Access and the plugin restarted, a previously committed message appears once, the pending approval resolves once and a new send works."
)
@pytest.mark.source_approval_probe
def test_journey_overnight_disconnect_and_both_restarts(rust_scenario, rust_paired_device, rust_session_id):
    """Access and Host restart preserve native history and a single pending approval."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    first = device.send_confirmed(session, "before the overnight gap", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    card = scenario.start_approval(device, session)
    before = native_user_messages(scenario, native)

    scenario.plugin.close()
    scenario.access.close()
    code, values = device.invoke("session", "send", session, "--detach", "during the gap", success=False)
    assert code in {5, 7}
    assert values[-1]["data"]["target"] == {"host_id": scenario.host, "session_id": session}
    assert "reply" not in values[-1]["data"]
    assert native_user_messages(scenario, native) == before
    assert scenario.approval_facts() == []

    scenario.start_access()
    scenario.start_plugin()
    wait_online(device, scenario.host, timeout=45)
    assert device.approvals(session) == [card]
    assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native)
    settled = [{"decision": "allowed-once", "effect": True}]
    assert scenario.approval_facts() == settled
    code, values = invoke_approval(device, "approve", card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert scenario.approval_facts() == settled

    scenario.model.plan()
    last = device.send_confirmed(session, "after the gap", delivery="start-if-idle")
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert committed[:-1] == before
    identities = [row["source"]["rpcId"] for row in committed]
    assert identities.count(first["delivery_id"]) == identities.count(last["delivery_id"]) == 1


# --- JRNY-15 ----------------------------------------------------------------


@pytest.mark.description(
    "A CLI killed while its send is in flight is recovered the next day through operation list and operation recover without resending the message."
)
def test_journey_cli_crash_then_next_day_recovery(scenario, paired_device):
    """A crashed CLI leaves a recoverable identity, never a silent resend."""
    session = _session(scenario)
    scenario.dsh.process.control("hang_next", method_name="sendUserMessage")
    before = effects(scenario, "sendUserMessage")
    attempt = subprocess.Popen(
        [*paired_device.args(),
            "session", "send", session,
            "crashed command fixture",
        ],
        cwd=ROOT,
        env=paired_device.env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        wait(lambda: effects(scenario, "sendUserMessage") == before + 1, timeout=20)
        # The command is hung at the source, so the CLI is still waiting: kill it.
        attempt.kill()
        attempt.communicate(timeout=10)
    finally:
        if attempt.poll() is None:
            attempt.kill()
            attempt.communicate(timeout=5)
    assert effects(scenario, "sendUserMessage") == before + 1

    pending = pending_commands(paired_device)
    assert len(pending) == 1
    request_id = pending[0]["request_id"]
    command_id = pending[0]["command_id"]

    # The next day: restart both services and age the retained records.
    rewind_for_next_day(scenario.schema)
    restart_access(scenario)
    wait_online(paired_device, scenario.host, timeout=45)
    restart_plugin(scenario)
    wait_online(paired_device, scenario.host)
    recover_code, recover_values = paired_device.invoke(
        "operation", "recover", request_id, success=False
    )
    if recover_code == 0:
        # The Host completed the source call before the crash: the recovered
        # copy is the accepted/terminal outcome and the identity must match.
        recovered = recover_values[-1]["data"]
        assert recovered["operation_id"] == request_id
        assert recovered["receipt"]["command_id"] == command_id
        assert recovered["reply"]["state"] == "committed"
    else:
        # The hung source call was aborted by the Host restart. Its durable
        # outcome is explicitly unknown; that is never a false success.
        assert recover_code == 7
        assert recover_values[-1]["error"]["code"] == "unknown"
    assert effects(scenario, "sendUserMessage") == before + 1
    events = scenario.dsh.snapshot(session)["events"]
    assert all("crashed command fixture" not in json.dumps(event) for event in events)

    paired_device.send_confirmed(session, "after the crash")
    assert effects(scenario, "sendUserMessage") == before + 2


# --- JRNY-16 ----------------------------------------------------------------


@pytest.mark.description(
    "A first pairing interrupted before any commit consumes no invitation and no grant, and retrying the same link pairs exactly once."
)
def test_journey_pairing_interrupted_before_commit(rust_scenario):
    """A pre-commit interruption is retryable with the same invitation."""
    scenario = rust_scenario
    device = Device(scenario.directory)
    proxy = PairingInterruption(drop_at="hello")
    try:
        link = scenario.create_invitation()["pairingUri"]
        code, _ = device.invoke("host", "connect", "--invite-stdin", "--yes", stdin_text=proxy.route(link), success=False)
        assert code != 0 and proxy.lost.is_set()
        assert row_count(scenario.schema, "grants") == 0
        assert row_count(scenario.schema, "devices") == 0
    finally:
        proxy.close()

    scenario.pair_device(device, link)
    assert live_grants(scenario.schema, device.identity["device_id"]) == 1
    assert scenario.active_grant(device.identity["device_id"])
    assert device.sessions(scenario.host) == []


@pytest.mark.description(
    "A second-Host pairing interrupted after Access committed resumes from the retained FINISH into exactly one new grant and no pending command."
)
def test_journey_pairing_interrupted_after_commit_resumes(rust_scenario):
    """The retained FINISH completes without a second grant."""
    scenario = rust_scenario
    with lost_secondary_finish(scenario, "journey-lost-finish") as (device, other, fault):
        device_id = device.identity["device_id"]
        initial = other.active_grant(device_id)
        assert initial
        assert live_grants(scenario.schema, device_id) == 2
        fault.drop_at = None
        operation_id, pending_host = device.call("operation", "list")["pending_pairing"]
        assert pending_host == other.host
        resumed = device.call("operation", "recover", operation_id)["connection"]
        assert resumed["host_id"] == other.host
        assert other.active_grant(device_id) == initial
        assert live_grants(scenario.schema, device_id) == 2
        assert device.call("operation", "list")["pending_commands"] == []
        assert device.sessions(other.host) == []


# --- JRNY-17 ----------------------------------------------------------------


@pytest.mark.tls("server")
@pytest.mark.description(
    "Rotating the deployment credentials and the broker leaf certificate keeps an existing device grant working without re-pairing while the old administrator token is rejected."
)
def test_journey_token_and_certificate_rotation_keeps_grants(rust_scenario, rust_paired_device, rust_session_id):
    """Rotation changes operator credentials while preserving the existing Device grant."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    before = paired_device.send_confirmed(session, "before rotation", delivery="start-if-idle")
    reply, = scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    grant = scenario.active_grant(paired_device.identity["device_id"])
    assert grant
    device_id = paired_device.identity["device_id"]
    assert live_grants(scenario.schema, device_id) == 1
    old_admin = scenario.admin

    scenario.env["WHALEREIN_ADMIN_TOKEN"] = uuid.uuid4().hex
    scenario.admin = scenario.env["WHALEREIN_ADMIN_TOKEN"]
    scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"] = uuid.uuid4().hex
    rotate_tls_certificate(scenario)
    restart_access(scenario)
    restart_plugin(scenario)
    wait_online(paired_device, scenario.host, timeout=45)

    assert live_grants(scenario.schema, device_id) == 1
    assert scenario.active_grant(device_id) == grant
    assert host_online(paired_device, scenario.host) is True
    watch = paired_device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "35")
    try:
        watch.wait_for_baseline(session, host=scenario.host)
        wait_for_cached_window(paired_device, scenario.host, session, (before["delivery_id"], reply["data"]["message"]["id"]))
        sent = paired_device.send_confirmed(session, "after rotation", delivery="start-if-idle")
        assert sent["status"] == "succeeded"
        replies = scenario.wait_for_assistant(native, count=2)
        reply_id = replies[-1]["data"]["message"]["id"]
        watch.wait(lambda value: _event(value).get("message_id") == reply_id, timeout=25)
        assert sum(_event(value).get("message_id") == reply_id for value in watch.values) == 1
    finally:
        watch.close()

    # Operator authentication is still used for Access's administrative
    # device recovery route. Exercise it with a case-local nonexistent device.
    def admin_revoke(token):
        request = urllib.request.Request(
            "http://127.0.0.1:18080/v1/devices/fixture-token-rotation-probe",
            method="DELETE",
            headers={"Authorization": f"Bearer {token}"},
        )
        with urllib.request.urlopen(request, timeout=5) as response:
            return response.status

    with pytest.raises(urllib.error.HTTPError) as denied:
        admin_revoke(old_admin)
    assert denied.value.code in (401, 403)
    with pytest.raises(urllib.error.HTTPError) as accepted:
        admin_revoke(scenario.env["WHALEREIN_ADMIN_TOKEN"])
    assert accepted.value.code == 404
    assert scenario.create_invitation()["pairingUri"].startswith("whalerein://pair?")


# --- JRNY-18 ----------------------------------------------------------------


@pytest.mark.description(
    "A Host frozen through a network change reconnects without waiting out a full backoff schedule and an approval whose lifetime elapsed during the gap is expired instead of resurrected."
)
@pytest.mark.source_approval_probe(ttl_ms=5_000)
def test_journey_frozen_host_clock_and_backoff(rust_scenario, rust_paired_device, rust_session_id):
    """A long gap expires approvals and bounds the reconnect delay."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    card = scenario.start_approval(device, session)

    stop_process(scenario.plugin)
    stop_process(scenario.source_process)
    try:
        restart_broker(scenario)
        wait_online(device, scenario.host, online=False, timeout=30)
        delay = card["expires_at_unix_ms"] / 1000 - time.time()
        if delay > 0:
            time.sleep(delay)
    finally:
        continue_process(scenario.source_process)
        continue_process(scenario.plugin)

    started = time.monotonic()
    wait_online(device, scenario.host, timeout=25)
    elapsed = time.monotonic() - started
    assert elapsed < 20, f"reconnect after a long gap took {elapsed:.1f}s"
    scenario.wait_for_idle(native)
    assert device.approvals(session) == []
    code, values = invoke_approval(device, "approve", card)
    assert code == 8 and values[-1]["error"]["code"] == "approval_expired"
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]

    fresh = scenario.start_approval(device, session)
    assert device.resolve("approve", fresh)["status"] in {"host_accepted", "succeeded"}
    scenario.wait_for_idle(native)
    assert scenario.approval_facts() == [
        {"decision": "unavailable", "effect": False},
        {"decision": "allowed-once", "effect": True},
    ]


# --- JRNY-20 ----------------------------------------------------------------


@pytest.mark.description(
    "With two Hosts exposing the same session id, explicit selection routes to each Host and an unqualified operation uses the selected default."
)
def test_journey_multihost_same_named_session_selection(rust_scenario, rust_paired_device):
    """Default and explicit targets remain Host-qualified."""
    scenario, device = rust_scenario, rust_paired_device
    with second_native_host(scenario, "journey-default-host") as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        shared = shared_session_alias(scenario, other, device, "journey-shared-session")
        for host in (scenario.host, other.host):
            value = device.call("session", "send", shared, "--host", host, "--detach", "scoped journey turn")
            assert value["target"] == {"host_id": host, "session_id": shared}
            assert device.confirm_detached_delivery(value, shared, "scoped journey turn", None)["status"] == "succeeded"
        assert device.call("status")["default_host"] == other.host
        value = device.call("session", "interrupt", shared)
        assert value["target"] == {"host_id": other.host, "session_id": shared}


# --- JRNY-21 ----------------------------------------------------------------


@pytest.mark.description(
    "Two operators answer the same open question: the first receipt settles it, the second receives a definitive conflict and the source consumes one answer."
)
@pytest.mark.timed_questions
@pytest.mark.source_question_probe
def test_journey_two_operators_answer_one_question(rust_scenario, rust_paired_device, rust_session_id):
    """Only one of two identical answers is consumed."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    second = scenario.pair("second-question-operator")
    first_card = start_tool_question(scenario, paired_device, session, native, "open")
    second_card = second.call("session", "question", "list", "--session", session)["batches"][0]
    assert first_card["batch_id"] == second_card["batch_id"]
    assert first_card["digest"] == second_card["digest"]
    before = native_answer_count(scenario, "open")

    settled = answer_question(paired_device, session, first_card)
    assert settled["question_receipt"]["phase"] == "QUESTION_SETTLED"
    answer = second.directory / f"journey-answer-{second.namespace}.json"
    answer.write_text(json.dumps({"answers": [{"id": "q1", "selected": ["Yes"]}]}))
    code, values = second.invoke(
        "session", "question", "answer",
        "--session",
        session,
        "--batch",
        second_card["batch_id"],
        "--epoch",
        second_card["source_epoch"],
        "--version",
        str(second_card["version"]),
        "--digest",
        second_card["digest"],
        "--phase",
        second_card["phase"],
        "--input",
        str(answer),
        success=False,
    )
    assert code == 8 and values[-1]["error"]["code"] == "conflict"
    assert native_answer_count(scenario, "open") == before + 1
    assert paired_device.call("session", "question", "list", "--session", session)["batches"] == []
    assert question_tool_result(scenario, native)["answers"] == [{"id": "q1", "selected": ["Yes"]}]
    scenario.model.release.set()
