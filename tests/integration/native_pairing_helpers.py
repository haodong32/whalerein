"""Pairing fault helpers that keep the real Rust Host owner decision in the loop."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager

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


@contextmanager
def lost_secondary_finish(scenario, directory):
    """Keep the Access address stable and drop only the secondary committed reply."""
    with closing(PairingInterruption()) as fault:
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        with second_native_host(scenario, directory) as other:
            fault.drop_at = "finish"
            invite = fault.route(other.create_invitation()["pairingUri"])
            code, _ = connect_with_owner(other, device, invite, success=False)
            assert fault.lost.is_set() and code != 0
            yield device, other, fault
