"""Open the case-owned DSH web profile without exporting its launch credential."""

import json
import os
from pathlib import Path
import re
import signal
import subprocess

from environment import ROOT


def native_web_url(process, port):
    text = Path(process.output.name).read_text()
    matches = re.findall(rf"https?://(?:localhost|127\.0\.0\.1):{port}[^\s\x1b]*", text)
    assert matches, "Native Web launch URL unavailable"
    return matches[-1]


def run_browser(url, action, **values):
    data = {"action": action, "url": url, **values}
    child = subprocess.Popen(
        ["node", str(ROOT / "tests/integration/native/browser.mjs")],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        output, _ = child.communicate(json.dumps(data), timeout=90)
    except subprocess.TimeoutExpired:
        raise AssertionError("Native browser deadline exceeded") from None
    finally:
        # Also stop Chromium descendants if the driver timed out or crashed.
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.communicate(timeout=5)
    try:
        reply = json.loads(output)
    except ValueError:
        raise AssertionError("Native browser failed during launch") from None
    assert child.returncode == 0, (
        "Native browser stage failed: "
        + str(reply.get("stage", "unknown"))
        + " "
        + json.dumps(reply.get("diagnostics", {}))
    )
    assert reply.get("ok"), "Native browser assertion failed"
    return reply
