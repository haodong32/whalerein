"""Private controls shared by the Benchmark and iOS stacks."""

import json
import socket
import time
from threading import Lock
from pathlib import Path


def source_control(runtime, method, **fields):
    endpoint = Path(runtime) / "control.local"
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(30)
        connection.connect(str(endpoint))
        connection.sendall((json.dumps({"method": method, **fields}) + "\n").encode())
        with connection.makefile("rb") as reader:
            reply = json.loads(reader.readline(1024 * 1024))
    if "value" not in reply:
        raise RuntimeError(f"Native DSH rejected fixture action {method}")
    return reply["value"]


class OwnerControl:
    """Serialize one disposable relay_host owner's local mailbox."""

    def __init__(self, directory):
        self.directory = directory
        self.lock = Lock()

    def call(self, action, **fields):
        with self.lock:
            directory = self.directory
            command = directory / "owner-command.json"
            reply = directory / "owner-reply.json"
            if command.exists() or reply.exists():
                raise RuntimeError("A previous fixture owner action did not settle")
            staging = directory / "python-command.tmp"
            staging.write_text(json.dumps({"action": action, **fields}), encoding="utf-8")
            staging.replace(command)
            deadline = time.monotonic() + (35 if action == "invite" else 15)
            while not reply.is_file():
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"Rust Host owner action {action} timed out")
                time.sleep(0.02)
            result = json.loads(reply.read_text(encoding="utf-8"))
            reply.unlink()
            if not result["ok"]:
                raise RuntimeError(f"Rust Host rejected fixture owner action {action}")
            return result["data"]
