"""ACC-01: an unavailable presence view must not terminally fail a send."""

import json
import select
import socket
import subprocess

import pytest

from environment import ROOT, wait
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.chain


def _listening(port=18080):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5):
            return True
    except OSError:
        return False


@pytest.mark.description(
    "A send submitted while Access presence is unavailable is queued and delivered after recovery instead of becoming host_offline."
)
def test_send_during_unavailable_presence_is_queued_and_delivered(rust_scenario, rust_paired_device, rust_session_id):
    """A command queued during presence recovery is delivered once to the native source."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert native_user_messages(scenario, native) == []
    command_query = "SELECT request_id, status FROM requests WHERE command_id <> ''"
    previous = {request for request, _ in scenario.query(command_query)}

    def submitted():
        return {request: status for request, status in scenario.query(command_query) if request not in previous}

    original = scenario.config.read_text()
    # The same Device process keeps its established Noise channel. A fresh
    # CLI would need the offline Access query lane before it could submit.
    with subprocess.Popen(
        [str(ROOT / "target/debug/examples/delivery_driver"), str(paired_device.config_path),
         scenario.host, session, "--read-after-ready"],
        cwd=ROOT, env=paired_device.env(), stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
    ) as sender:
        try:
            assert select.select([sender.stdout], [], [], 30)[0] and sender.stdout.readline().strip() == "ready"
            scenario.access.close()
            unreachable = original.replace(
                'url: "mqtt://127.0.0.1:1883"', 'url: "mqtt://127.0.0.1:19999"', 1
            )
            assert unreachable != original
            scenario.config.write_text(unreachable)
            scenario.start_access_process()
            wait(_listening, timeout=20, process=scenario.access)
            sender.stdin.write("presence-window message\n")
            sender.stdin.flush()
            wait(lambda: list(submitted().values()) == ["received"], timeout=20)
            request, = submitted()
            assert native_user_messages(scenario, native) == [] and scenario.model.calls == 0
            scenario.access.close()
            scenario.config.write_text(original)
            scenario.start_access()
            output, _ = sender.communicate(timeout=40)
            assert sender.returncode == 0 and json.loads(output)["status"] == "succeeded"
            assert submitted() == {request: "succeeded"}
            assert len(scenario.wait_for_assistant(native)) == 1
            scenario.wait_for_idle(native)
            assert len(native_user_messages(scenario, native)) == 1 and scenario.model.calls == 1
        finally:
            if sender.poll() is None:
                sender.kill()
            scenario.config.write_text(original)
