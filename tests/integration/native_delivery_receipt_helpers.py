"""Check that an unconfirmed native admission cannot cause a second prompt."""

import base64
import hashlib
import json
import sqlite3
import time
from contextlib import closing
from threading import Lock
from uuid import uuid4

from environment import http
from journey_helpers import PairingInterruption
from native_queue_helpers import native_user_messages


class DeliveryReplay:
    """Capture the wire envelope in memory so replay uses the paired device credential."""

    def __init__(self, host):
        self.path = f"/v1/hosts/{host}/requests"
        self.requests = {}
        self.credentials = {}
        self.lock = Lock()
        self.next_command = None
        self.proxy = PairingInterruption(
            observe_request=self._capture, observe_response=self._capture_pairing,
        )

    def before_next_command(self, callback):
        """Arm a fault before an encrypted command with a CLI-generated ID is forwarded."""
        with self.lock:
            assert self.next_command is None
            self.next_command = callback

    def _capture(self, method, path, body, headers):
        if method != "POST" or path != self.path:
            return
        payload = json.loads(body)
        command = payload.get("commandId")
        if not command:
            return
        authorization = headers.get("Authorization", "")
        if not authorization.startswith("Bearer "):
            raise ValueError("Command replay requires a paired Authorization header")
        with self.lock:
            self.requests[command] = (payload, authorization.removeprefix("Bearer "))
            callback, self.next_command = self.next_command, None
        if callback is not None:
            callback(command)

    def _capture_pairing(self, path, status, body):
        # A second paired client may use MQTT for reads. Take its credential
        # from the real commit response without opening the Access database.
        if path != "/v1/pairing/claims" or status != 200:
            return
        reply = json.loads(body)
        if reply.get("status") == "PAIRING_CLAIM_STATUS_COMMITTED" and reply.get("deviceToken"):
            with self.lock:
                self.credentials[reply["deviceId"]] = reply["deviceToken"]

    def read_receipt(self, request, *, as_device):
        with self.lock:
            credential = self.credentials[as_device]
        return http(f"/v1/requests/{request}", token=credential)

    def replay(self, command, *, as_device=None, anonymous=False, change_body=False):
        with self.lock:
            original, credential = self.requests[command]
            if as_device is not None:
                credential = self.credentials[as_device]
        copied = {**original, "requestId": uuid4().hex, "expiresAtUnixMs": str(int((time.time() + 60) * 1000))}
        if change_body:
            altered = base64.b64decode(original["body"]) + b"changed"
            copied["body"] = base64.b64encode(altered).decode()
            copied["payloadDigest"] = base64.b64encode(hashlib.sha256(altered).digest()).decode()
        return http(
            self.path, copied, None if anonymous else credential,
            return_status=True, include_conflict_code=change_body,
        )



def assert_unconfirmed_delivery_recovery(scenario, device, session, kind, *, delivery):
    native = scenario.only_native_session()
    assert not native_user_messages(scenario, native)
    counters = scenario.directory / "source" / "source-counters"
    counters.with_name("source-counters.unconfirmed-prompt").write_text(kind, encoding="utf-8")
    scenario.model.plan()
    request = uuid4().hex
    prompt = "synthetic delivery"
    options = ("--delivery", delivery) if delivery else ()
    code, envelopes = device.invoke(
        "session", "send", session, "--detach", *options, "--operation-id", request, "--", prompt, success=False,
    )
    code, outcome = device.settle_detached_delivery(code, envelopes[-1], session, prompt, delivery)
    assert code == 7 and outcome["error"]["code"] == "unknown"
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    submitted, = native_user_messages(scenario, native)
    command = submitted["source"]["rpcId"]

    def journal_state():
        with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
            return db.execute("SELECT state FROM journal WHERE operation_id = ?", (command,)).fetchall()

    def assert_one_native_submission():
        assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
        facts = counters.read_text(encoding="utf-8").splitlines()
        assert facts.count("prompt") == facts.count("prompt-admitted") == scenario.model.calls == 1

    assert journal_state() == [("unknown",)]
    assert_one_native_submission()
    scenario.restart_source()
    assert journal_state() == [("unknown",)]
    status, replay = scenario.delivery_replay.replay(command)
    assert status in (200, 202) and replay["commandId"] == command
    code, envelopes = device.invoke("operation", "recover", request, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert journal_state() == [("unknown",)]
    assert_one_native_submission()
