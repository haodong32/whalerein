"""Secondary native Host FINISH response loss under real Access."""

import pytest

from environment import wait
from native_pairing_helpers import lost_secondary_finish

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_committed_secondary_revoked_history_and_new_pair(rust_scenario):
    """A revoked secondary pairing retains redacted evidence and permits a fresh invitation."""
    scenario = rust_scenario
    with lost_secondary_finish(scenario, "revoked-secondary-finish") as (device, other, fault):
        device_id = device.identity["device_id"]
        original = other.active_grant(device_id)
        assert original
        other.revoke_from_host(device)
        wait(lambda: other.host not in {row["host_id"] for row in device.hosts()}, timeout=20)
        assert not other.active_grant(device_id)

        fault.drop_at = None
        other.pair_device(device, fault.route(other.create_invitation()["pairingUri"]))
        assert device.identity["host_id"] == other.host
        new_grant = other.active_grant(device_id)
        assert new_grant and new_grant != original
        history, = device.call("operation", "list")["pairing_history"]
        assert history["host_id"] == other.host and history["claim_id"]
        assert history["status"] == "committed_unavailable"
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert device.sessions(scenario.host) == device.sessions(other.host) == []
