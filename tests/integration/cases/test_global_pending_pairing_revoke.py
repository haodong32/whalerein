"""Global revocation clears the local credential for a pending second Host pairing."""

import pytest

from native_pairing_helpers import lost_secondary_finish

pytestmark = pytest.mark.chain


def test_global_revoke_redacts_pending_secondary_pairing(rust_scenario):
    """A global revoke removes an uncertain secondary FINISH credential and keeps redacted history."""
    with lost_secondary_finish(rust_scenario, "pending-secondary") as (device, other, _):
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
