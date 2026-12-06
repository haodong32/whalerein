"""Pairing fault helpers that keep the real Rust Host owner decision in the loop."""

import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager

from environment import ROOT
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host


def connect_with_owner(host, device, invite, *, success=True):
    """Run the actual CLI while the Host owner can approve its pending claim."""
    with ThreadPoolExecutor(max_workers=1) as executor:
        pairing = executor.submit(
            device.invoke, "host", "connect", "--invite-stdin", "--yes",
            stdin_text=invite, success=success,
        )
        host.approve_pending_pairing(pairing)
        return pairing.result(timeout=40)


def interrupt_connect_after(host, device, invite, reached):
    """Stop the CLI after a case-owned boundary proves the original attempt reached Access."""
    process = subprocess.Popen(
        device.args("host", "connect", "--invite-stdin", "--yes"),
        cwd=ROOT, env=device.env(), stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        process.stdin.write(invite)
        process.stdin.close()
        process.stdin = None
        with ThreadPoolExecutor(max_workers=1) as executor:
            pairing = executor.submit(process.wait)
            try:
                host.approve_pending_pairing(pairing)
                reached()
            finally:
                if process.poll() is None:
                    process.kill()
        process.communicate(timeout=5)
        assert process.returncode != 0
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def interrupt_lost_finish(host, device, fault):
    """Lose the committed HTTP reply, then stop the original CLI before recovery."""
    fault.drop_at = "finish"

    def reply_lost():
        assert fault.lost.wait(25), "Access did not publish a committed FINISH reply"

    invite = fault.route(host.create_invitation()["pairingUri"])
    interrupt_connect_after(host, device, invite, reply_lost)


@contextmanager
def lost_secondary_finish(scenario, directory):
    """Keep the Access address stable and drop only the secondary committed reply."""
    with closing(PairingInterruption()) as fault:
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        with second_native_host(scenario, directory) as other:
            interrupt_lost_finish(other, device, fault)
            yield device, other, fault
