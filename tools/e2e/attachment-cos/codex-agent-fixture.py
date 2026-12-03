#!/usr/bin/env python3
"""Minimal Codex App Server fixture for the three-Agent relay journey."""

import json
import os
import sys
from pathlib import Path

if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.130.0")
    raise SystemExit(0)

home = Path(os.environ["CODEX_HOME"])
threads = {}

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue

    method = request["method"]
    params = request.get("params") or {}
    reply = {"id": request["id"]}
    if method == "initialize":
        reply["result"] = {
            "codexHome": str(home),
            "userAgent": "codex-cli/0.130.0",
            "platformFamily": "unix",
            "platformOs": sys.platform,
        }
    elif method == "account/read":
        reply["result"] = {"account": {"type": "apiKey"}}
    elif method == "thread/list":
        reply["result"] = {"data": list(threads.values())}
    elif method == "thread/start":
        thread_id = f"codex-agent-fixture-{len(threads) + 1}"
        path = home / f"{thread_id}.jsonl"
        path.touch()
        thread = {"id": thread_id, "cwd": params.get("cwd"), "path": str(path)}
        threads[thread_id] = thread
        reply["result"] = {"thread": thread, "model": "fixture"}
        with (home / "created.jsonl").open("a") as calls:
            print(json.dumps(thread), file=calls)
    elif method == "thread/read" and params.get("threadId") in threads:
        reply["result"] = {"thread": threads[params["threadId"]]}
    else:
        reply["error"] = {"code": -32601, "message": "unsupported fixture method"}
    print(json.dumps(reply), flush=True)
