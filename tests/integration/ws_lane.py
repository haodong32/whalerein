"""Drive the durable command lane over the Access WebSocket transport.

The integration container has no protobuf runtime, so the repository's Go
helper owns the wire encoding and this module only exchanges JSON.
"""

import json
import os
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_BINARY = ROOT / "target" / "debug" / "request-lane"


def binary() -> Path:
    configured = os.environ.get("WHALEREIN_REQUEST_LANE")
    if configured:
        return Path(configured)
    return DEFAULT_BINARY


def _call(command, ws_url, token, payload, timeout=40):
    executable = binary()
    if not executable.is_file():
        raise RuntimeError(f"request-lane helper missing: {executable}")
    environment = {
        **os.environ,
        "WHALEREIN_REQUEST_LANE_WS": ws_url,
        "WHALEREIN_REQUEST_LANE_TOKEN": token,
    }
    completed = subprocess.run(
        [str(executable), command],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=timeout,
        env=environment,
        check=False,
    )
    if completed.returncode != 0:
        raise RuntimeError(
            f"request-lane {command} failed: {completed.stderr.strip() or completed.returncode}"
        )
    try:
        return json.loads(completed.stdout)
    except ValueError as error:
        raise RuntimeError(
            f"request-lane {command} returned invalid JSON: {completed.stdout!r}"
        ) from error


def submit(ws_url, token, request):
    """Submit a durable command and return ``(status, receipt)``.

    ``request`` carries the same field names the retired HTTP submission used
    (``requestId``, ``hostId``, ``deviceId``, ``kind``, ``commandId``,
    ``body`` base64, ``payloadDigest`` base64, ``expiresAtUnixMs`` ...).
    """
    reply = _call("submit", ws_url, token, request)
    return reply.get("status", 0), reply.get("receipt") or {"error": reply.get("error")}


def read(ws_url, token, request_id, *, host_id, device_id):
    """Read the durable state of ``request_id`` and return ``(status, state)``."""
    reply = _call(
        "read",
        ws_url,
        token,
        {"requestId": request_id, "hostId": host_id, "deviceId": device_id},
    )
    return reply.get("status", 0), reply.get("state") or {"error": reply.get("error")}


def heartbeat(ws_url, token, request_id, *, host_id, device_id):
    """Renew the client-poll lease and return the transport status."""
    reply = _call(
        "heartbeat",
        ws_url,
        token,
        {"requestId": request_id, "hostId": host_id, "deviceId": device_id},
    )
    return reply.get("status", 0)
