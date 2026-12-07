"""The new Standalone client grammar on real DSH and the platform keyring."""

import json
import signal
import subprocess
from concurrent.futures import ThreadPoolExecutor

import pytest

from client_environment import CutoverClient, isolated_keyring
from environment import ROOT, wait
from native_question_helpers import guarded_answer_args, question_tool_result
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_standalone_pair_restart_and_follow_reply(rust_scenario, tmp_path):
    """Recover interrupted pairing and the original native reply across an Access restart."""
    scenario = rust_scenario
    with isolated_keyring(tmp_path) as keyring:
        client = CutoverClient(scenario.directory, "standalone-instance", keyring)
        invitation = scenario.create_invitation()["pairingUri"]
        scenario.owner("set_pair_commit_reply_drop", enabled=True)
        child = None
        try:
            child = subprocess.Popen(
                client.args("host", "connect", "--invite-stdin", "--yes"),
                cwd=ROOT, env=client.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True,
            )
            child.stdin.write(invitation)
            child.stdin.close()
            child.stdin = None
            with ThreadPoolExecutor(max_workers=1) as executor:
                pairing = executor.submit(child.wait)
                try:
                    scenario.approve_pending_pairing(pairing)
                    wait(lambda: scenario.owner("dropped_pair_commit_replies") > 0, timeout=25)
                    child.send_signal(signal.SIGTERM)
                    assert pairing.result(timeout=10) != 0
                finally:
                    if child.poll() is None:
                        child.kill()
            stdout, stderr = child.communicate(timeout=5)
            leaked_invitation = invitation in stdout or invitation in stderr
            assert not leaked_invitation
            operation_id, host_id = client.call("operation", "list")["pending_pairing"]
            assert host_id == scenario.host and operation_id
        finally:
            if child is not None and child.poll() is None:
                child.kill()
                child.communicate(timeout=5)
            scenario.owner("set_pair_commit_reply_drop", enabled=False)

        recovered = client.call("operation", "recover", operation_id)
        assert recovered["operation_id"] == operation_id
        assert recovered["connection"]["host_id"] == scenario.host
        assert client.call("operation", "list")["pending_pairing"] is None
        session, native = create_control_session(scenario, client)
        sessions = client.call("session", "list", "--host", scenario.host)
        assert any(row["session_id"] == session for row in sessions["sessions"])
        scenario.model.plan()
        delivery = client.call("session", "send", session, "Standalone fixture request", "--timeout", "25")
        assert delivery["target"]["session_id"] == session
        assert delivery["reply"]["state"] == "committed"
        assert delivery["reference"] and delivery["read_error"] is None
        committed = delivery["message"]
        assert committed["role"] == "ASSISTANT"
        assert [block["text"] for block in committed["blocks"] if block["type"] == "text"] == ["native fixture response"]
        native_assistant, = scenario.wait_for_assistant(native)
        assert committed["message_id"] == native_assistant["data"]["message"]["id"]
        assert scenario.model.calls == 1
        send_id = delivery["operation_id"]
        message_id = delivery["receipt"]["message_id"]
        assert send_id and message_id
        scenario.wait_for_idle(native)

        def native_event_positions():
            return [(event["seq"], event["type"]) for event in scenario.request("session.history", session_id=native)["events"]]

        before = native_event_positions()
        original_access = scenario.access
        original_access.close()
        status_during_outage = client.call("status")
        assert status_during_outage["device_access"] == "unavailable"
        assert status_during_outage["default_host"] == scenario.host
        exit_code, failed_read = client.invoke("session", "model", "get", session, "--host", scenario.host)
        assert exit_code != 0
        assert failed_read["error"]["code"] in ("unavailable", "timeout")
        assert failed_read["data"]["target"]["host_id"] == scenario.host
        assert scenario.model.calls == 1
        scenario.start_access()
        assert scenario.access is not original_access and original_access.child.poll() is not None
        recovered_send = client.call("operation", "recover", send_id)
        assert recovered_send["operation_id"] == send_id
        assert recovered_send["target"] == delivery["target"]
        assert recovered_send["receipt"]["message_id"] == message_id
        assert recovered_send["reply"]["state"] == "committed"
        assert recovered_send["message"] == committed
        assert recovered_send["read_error"] is None
        # References are minted with a fresh issue time. Both must still
        # resolve to the identical persisted message after Access restarts.
        for reference in (delivery["reference"], recovered_send["reference"]):
            exact = client.call("session", "history", session, "--message", reference)
            assert exact["source"] == "online" and exact["target"] == delivery["target"]
            assert exact["message"] == committed
        assert scenario.model.calls == 1
        assert native_event_positions() == before


def pair_selected_client(scenario, instance, keyring):
    """Use the real selected-file CLI and owner to finish a fresh pairing."""
    client = CutoverClient(scenario.directory, instance, keyring)
    invitation = scenario.create_invitation()["pairingUri"]
    with ThreadPoolExecutor(max_workers=1) as executor:
        pairing = executor.submit(client.call, "host", "connect", "--invite-stdin", "--yes", input_text=invitation)
        scenario.approve_pending_pairing(pairing)
        pairing.result(timeout=20)
    return client


def create_control_session(scenario, client):
    """Observe the new native identity independently of its public receipt."""
    before = {row["sessionId"] for row in scenario.native_sessions()}
    receipt = client.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    native, = {row["sessionId"] for row in scenario.native_sessions()} - before
    return receipt["session_id"], native


@pytest.mark.source_model_probe("reload-catalog-only")
def test_native_dsh_advanced_controls(rust_scenario, tmp_path):
    """The selected-file CLI creates and forks native sessions and preserves capability guards."""
    scenario = rust_scenario
    cwd = scenario.directory / "work"
    cwd.mkdir()
    with isolated_keyring(tmp_path) as keyring:
        client = pair_selected_client(scenario, "advanced-controls", keyring)

        created = client.call("session", "create", "--host", scenario.host, "--cwd", str(cwd))["lifecycle_receipt"]
        assert created["disposition"] in ("READY", "READY_WITH_WARNING")
        parent = created["session_id"]
        assert parent
        native = scenario.only_native_session()
        listing = client.call("session", "list", "--host", scenario.host)
        assert any(item["session_id"] == parent for item in listing["sessions"])

        model = client.call("session", "model", "get", parent, "--host", scenario.host)
        native_model = scenario.request("model.read", session_id=native)
        assert model["default_is_fallback"] == native_model["default_is_fallback"]
        for key in ("next", "default_selection"):
            actual, expected = model[key], native_model[key]
            assert (actual is None) == (expected is None)
            if expected:
                assert (actual["provider"], actual["model"]) == (expected["provider"], expected["model"])
        assert model["default_selection"] and scenario.model.calls == 0

        scenario.model.plan()
        sent = client.call("session", "send", parent, "Advanced controls fixture", "--timeout", "25")
        assert sent["reply"]["state"] == "committed"
        idle = client.call("session", "wait", parent, "--timeout", "10", "--fail-on-timeout")
        assert idle["session_id"] == parent and idle["reason"] == "idle"
        assert idle["state"]["running"] is False

        fork = client.call("session", "fork", parent, "--host", scenario.host)["lifecycle_receipt"]
        assert fork["disposition"] in ("READY", "READY_WITH_WARNING")
        assert fork["session_id"] and fork["session_id"] != parent
        assert fork["parent_session_id"] == parent
        inventory = {row["sessionId"]: row["cwd"] for row in scenario.native_sessions()}
        assert native in inventory and len(inventory) == 2
        assert set(inventory.values()) == {str(cwd)}
        assert scenario.model.calls == 1

        watcher = client.watch("session", "watch", parent, "--host", scenario.host, "--once", "--timeout", "20")
        try:
            watcher.wait_for_baseline(parent, host=scenario.host)
            scenario.model.plan()
            receipt = scenario.request("session.send", session_id=native, request_id="fixture-watch-source",
                                       content="native controls follow-up")
            assert receipt["outcome"] == "accepted"
            watcher.wait(lambda envelope: envelope.get("data", {}).get("event", {}).get("type") in ("message", "preview"))
            summary = watcher.wait(lambda envelope: envelope.get("data", {}).get("session_id") == parent)
            assert summary["schema"] == "whalerein/client/v1"
            assert watcher.process.wait(timeout=5) == 0
            assert all(envelope["schema"] == "whalerein/client/v1" for envelope in watcher.values)
            visible = [envelope["data"]["event"] for envelope in watcher.values if "event" in envelope.get("data", {})]
            assert all(event["session"] == {"host_id": scenario.host, "session_id": parent} for event in visible)
            assert len(scenario.wait_for_assistant(native, count=2)) == 2
            scenario.wait_for_idle(native)
        finally:
            watcher.close()

        assert scenario.model.calls == 1
        calls_before_reload = scenario.model.calls
        facts = scenario.directory / "source" / "model-facts"
        facts.with_suffix(".catalog-only").touch(exist_ok=False)
        scenario.restart_source()
        catalog = client.call("session", "models", "--host", scenario.host)
        group = next(group for group in catalog["groups"] if group["models"])
        for args in [("get", parent), ("set", parent, "--provider", group["id"], "--model", group["models"][0]["id"])]:
            code, envelope = client.invoke("session", "model", *args, "--host", scenario.host)
            assert code != 0 and envelope["error"]["code"] == "unsupported_capability"
        assert facts.read_text() == ""
        assert scenario.model.calls == calls_before_reload


@pytest.mark.source_approval_probe
def test_native_dsh_queue_approval_question_and_interrupt(rust_scenario, tmp_path):
    """The selected-file CLI controls a native inbox and guarded inputs across fresh sessions."""
    scenario = rust_scenario
    with isolated_keyring(tmp_path) as keyring:
        client = pair_selected_client(scenario, "guarded-controls", keyring)
        queue_session, queue_native = create_control_session(scenario, client)
        scenario.model.plan(hold=True)
        try:
            started = scenario.request("session.send", session_id=queue_native,
                                       request_id="fixture-queue-first", content="native running turn")
            assert started["outcome"] == "accepted"
            assert scenario.model.started.wait(timeout=15)
            queued = client.call("session", "send", queue_session, "Queued controls fixture", "--detach",
                                 "--delivery", "enqueue-after-run")
            delivery_id = queued["receipt"]["delivery_id"]
            assert delivery_id

            def queued_item():
                result = client.call("session", "queue", "list", queue_session)
                assert result["available"] and result["running"]
                return next((item for item in result["items"] if item["delivery_id"] == delivery_id), None)

            wait(queued_item, timeout=12, process=scenario.plugin)
            item_id = queued_item()["item_id"]
            assert item_id and item_id != delivery_id
            item, = scenario.request("queue.read", session_id=queue_native)["items"]
            assert item["id"] == item_id and item["rpcId"] == delivery_id
            client.call("session", "queue", "remove", queue_session, "--item", item_id)
            wait(lambda: queued_item() is None, timeout=10, process=scenario.plugin)
            assert scenario.request("queue.read", session_id=queue_native)["items"] == []
        finally:
            scenario.model.release.set()
        scenario.wait_for_idle(queue_native)
        assert [row["source"]["rpcId"] for row in native_user_messages(scenario, queue_native)] == [started["message_id"]]

        def approvals(session):
            return client.call("session", "approval", "list", session)["approvals"]

        def start_approval():
            session, native = create_control_session(scenario, client)
            scenario.model.plan("tool")
            client.call("session", "send", session, "Approval guard fixture", "--detach", "--delivery", "start-if-idle")
            wait(lambda: approvals(session), timeout=15, process=scenario.plugin)
            approval, = approvals(session)
            return session, native, approval

        approval_session, approval_native, approval = start_approval()
        bad_digest = ("0" if approval["digest"][0] != "0" else "1") + approval["digest"][1:]
        for digest, version, error in (
            (bad_digest, approval["version"], "payload_digest_mismatch"),
            (approval["digest"], approval["version"] + 1, "approval_version_mismatch"),
        ):
            code, result = client.invoke("session", "approval", "approve", approval["approval_id"],
                                         "--digest", digest, "--version", str(version))
            assert code != 0 and result["error"]["code"] == error
        assert approvals(approval_session) == [approval] and scenario.approval_facts() == []
        client.call("session", "interrupt", approval_session)
        scenario.wait_for_idle(approval_native)
        assert approvals(approval_session) == []
        settled = [{"decision": "cancelled", "effect": False}]
        assert scenario.approval_facts() == settled

        for decision, native_outcome, effect in (("approve", "allowed-once", True), ("reject", "rejected", False)):
            approval_session, approval_native, approval = start_approval()
            client.call("session", "approval", decision, approval["approval_id"],
                        "--digest", approval["digest"], "--version", str(approval["version"]))
            scenario.wait_for_idle(approval_native)
            assert approvals(approval_session) == []
            settled.append({"decision": native_outcome, "effect": effect})
            assert scenario.approval_facts() == settled

        question_session, question_native = create_control_session(scenario, client)
        scenario.model.plan("question-held")
        client.call("session", "send", question_session, "Question guard fixture", "--detach", "--delivery", "start-if-idle")

        def current_questions():
            return client.call("session", "question", "list", question_session)["batches"]

        wait(current_questions, timeout=15, process=scenario.plugin)
        batch, = current_questions()
        assert batch["answerable"] and batch["phase"] == "QUESTION_OPEN"
        native_question, = scenario.request("question.list", session_id=question_native)["items"]
        answer = {"answers": [{"id": "q1", "selected": ["Yes"]}]}
        answer_json = json.dumps(answer)
        bad_digest = ("0" if batch["digest"][0] != "0" else "1") + batch["digest"][1:]
        for changes in (
            {"source_epoch": "stale-epoch"},
            {"version": batch["version"] + 1},
            {"digest": bad_digest},
        ):
            code, failure = client.invoke(*guarded_answer_args(question_session, {**batch, **changes}, "-"), input_text=answer_json)
            assert code != 0 and failure["error"]["code"] == "conflict"
            assert current_questions() == [batch]
            assert scenario.request("question.list", session_id=question_native)["items"] == [native_question]
        result = client.call(*guarded_answer_args(question_session, batch, "-"), input_text=answer_json)
        assert result["question_receipt"]["phase"] == "QUESTION_SETTLED"
        assert question_tool_result(scenario, question_native)["answers"] == answer["answers"]
        scenario.wait_for_idle(question_native)
        assert current_questions() == []
