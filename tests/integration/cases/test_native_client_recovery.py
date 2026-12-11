"""The new Standalone client grammar on real DSH and the platform keyring."""

import signal
import subprocess
from concurrent.futures import ThreadPoolExecutor

import pytest

from client_environment import CutoverClient, isolated_keyring
from environment import ROOT, wait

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




def create_control_session(scenario, client):
    """Observe the new native identity independently of its public receipt."""
    before = {row["sessionId"] for row in scenario.native_sessions()}
    receipt = client.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    native, = {row["sessionId"] for row in scenario.native_sessions()} - before
    return receipt["session_id"], native

