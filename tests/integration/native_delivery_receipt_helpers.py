"""Replay an already-admitted durable command through the WebSocket lane.

The retired HTTP lane let a test capture the exact ciphertext envelope at the
proxy. The durable command lane is WebSocket-only, so the replay reads the
admitted row from the node database and re-submits the same envelope with a new
request identity. The assertion is unchanged: a consumed native request
identity and its confirmed Host receipt must not produce a second prompt.
"""

import base64
import hashlib
import time
from contextlib import nullcontext
from uuid import uuid4

import ws_lane


class DeliveryReplay:
    """Re-submit an admitted command as the paired device over WebSocket."""

    def __init__(self, scenario):
        self.scenario = scenario
        self.device = None

    def replay(self, command, *, as_device=None, anonymous=False, change_body=False):
        row = self.scenario.query(
            """SELECT host_id,device_id,kind,protocol_version,channel_id,relay_version,
                      hex(request_body),hex(payload_digest)
               FROM requests WHERE command_id = ? ORDER BY created_at DESC LIMIT 1""",
            (command,),
        )
        if not row:
            raise RuntimeError(f"no admitted request for command {command}")
        host_id, device_id, kind, protocol_version, channel_id, relay_version, body, digest = row[0]
        payload = {
            "requestId": uuid4().hex,
            "hostId": host_id,
            "deviceId": device_id,
            "kind": kind,
            "commandId": command,
            "protocolVersion": protocol_version,
            "channelId": channel_id,
            "relayVersion": relay_version,
            "body": base64.b64encode(bytes.fromhex(body)).decode(),
            "payloadDigest": base64.b64encode(bytes.fromhex(digest)).decode(),
            "expiresAtUnixMs": int((time.time() + 60) * 1000),
        }
        if change_body:
            altered = bytes.fromhex(body) + b"changed"
            payload["body"] = base64.b64encode(altered).decode()
            payload["payloadDigest"] = base64.b64encode(hashlib.sha256(altered).digest()).decode()
        device = self.device if as_device is None else as_device
        credential = (
            nullcontext("")
            if anonymous
            else self.scenario.fixture_bearer(device)
        )
        with credential as token:
            status, receipt = ws_lane.submit(self.scenario.ws_url, token, payload)
        return status, receipt
