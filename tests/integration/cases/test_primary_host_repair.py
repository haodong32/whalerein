"""Re-pair a revoked primary Host while retaining the secondary grant."""

from contextlib import closing

import pytest

from environment import wait
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host
from native_pairing_helpers import connect_with_owner

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.parametrize("drop_finish", [
    pytest.param(False, marks=pytest.mark.description("A locally revoked primary Host is re-paired without losing the other Host.")),
    pytest.param(True, marks=pytest.mark.description("A primary re-pair with lost FINISH replies resumes after restart while preserving the other Host.")),
])
def test_primary_host_repair_preserves_other_grant(drop_finish, rust_scenario):
    """A revoked primary Host can be paired again while its other Host stays authorized."""
    scenario = rust_scenario
    with closing(PairingInterruption()) as fault, second_native_host(scenario, "primary-repair-secondary") as other:
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        device_id = device.identity["device_id"]
        first_grant = scenario.active_grant(device_id)
        assert first_grant
        other.pair_device(device, fault.route(other.create_invitation()["pairingUri"]))
        second_grant = other.active_grant(device_id)
        assert second_grant
        scenario.revoke_from_host(device)
        wait(lambda: scenario.host not in {row["host_id"] for row in device.hosts()}, timeout=20)
        assert not scenario.active_grant(device_id)

        if drop_finish:
            fault.drop_at = "finish"
        code, values = connect_with_owner(
            scenario, device, fault.route(scenario.create_invitation()["pairingUri"]), success=False,
        )
        if drop_finish:
            assert fault.lost.is_set() and code != 0
            assert other.host in {row["host_id"] for row in device.hosts()}
            fault.drop_at = None
            operation_id, host = device.call("operation", "list")["pending_pairing"]
            assert host == scenario.host
            outcome = device.call("operation", "recover", operation_id)["connection"]
        else:
            assert code == 0
            outcome = values[-1]["data"]
        assert outcome["host_id"] == scenario.host
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert device.sessions(scenario.host) == device.sessions(other.host) == []
        new_grant = scenario.active_grant(device_id)
        assert new_grant and new_grant != first_grant
        assert other.active_grant(device_id) == second_grant
