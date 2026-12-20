"""Replay an already-admitted durable command through the WebSocket lane.

The retired HTTP lane let a test capture the exact ciphertext envelope at the
proxy. The durable command lane is WebSocket-only, so the replay reads the
admitted row from the node database and re-submits the same envelope with a new
request identity. Receipt identity is strict: the new request identity is
rejected (403) for that duplicate command id without re-executing it, and the
caller recovers the durable outcome by command id.
"""

import base64
import time
from uuid import uuid4

import ws_lane


class DeliveryReplay:
    """Re-submit an admitted command as the paired device over WebSocket."""

    def __init__(self, scenario):
        self.scenario = scenario
        self.device = None

    def replay(self, command):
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
            "kind": str(kind),
            "commandId": command,
            "protocolVersion": protocol_version,
            "channelId": channel_id,
            "relayVersion": relay_version,
            "body": base64.b64encode(bytes.fromhex(body)).decode(),
            "payloadDigest": base64.b64encode(bytes.fromhex(digest)).decode(),
            "expiresAtUnixMs": int((time.time() + 60) * 1000),
        }
        with self.scenario.fixture_bearer(self.device) as token:
            status, receipt = ws_lane.submit(self.scenario.ws_url, token, payload)
        return status, receipt
