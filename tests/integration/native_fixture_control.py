"""Private controls shared by the Benchmark and iOS stacks."""

import json
import time
from threading import Lock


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
