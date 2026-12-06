"""Global revocation clears the local credential for a pending second Host pairing."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.chain


def test_global_revoke_redacts_pending_secondary_pairing(rust_scenario):
    """A global revoke removes an uncertain secondary FINISH credential and keeps redacted history."""
    scenario = rust_scenario
    with closing(PairingInterruption()) as fault:
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        with second_native_host(scenario, "pending-secondary") as other:
            invite = fault.route(other.create_invitation()["pairingUri"])
            fault.drop_at = "finish"
            with ThreadPoolExecutor(max_workers=1) as executor:
                pairing = executor.submit(
                    device.invoke, "host", "connect", "--invite-stdin", "--yes",
                    stdin_text=invite, success=False,
                )
                other.approve_pending_pairing(pairing)
                code, _ = pairing.result(timeout=40)
            assert fault.lost.is_set() and code != 0
            assert device.has_secret("pending-pairing") and device.has_secret("device-token")
            claim, pending_host = device.call("operation", "list")["pending_pairing"]
            assert pending_host == other.host
            revoked = device.call("device", "revoke", "--yes")
            assert revoked["revoked"] and not revoked["revoked_retention_unverified"]
            assert not device.has_secret("pending-pairing") and not device.has_secret("device-token")
            operations = device.call("operation", "list")
            assert operations["pending_pairing"] is None
            history, = operations["pairing_history"]
            assert history["claim_id"] == claim
            assert history["host_id"] == other.host
            assert history["status"] == "unconfirmed_revoked"
            assert set(history) == {"claim_id", "host_id", "fingerprint", "status"}
