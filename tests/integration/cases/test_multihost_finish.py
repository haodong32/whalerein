"""Recover a second Host pairing after Access loses its FINISH reply."""

import pytest

from native_pairing_helpers import lost_secondary_finish

pytestmark = pytest.mark.chain


def test_secondary_pair_finish_loss_preserves_original_grant_and_resumes(rust_scenario):
    """A secondary FINISH survives lost replies without revoking the original Host."""
    scenario = rust_scenario
    with lost_secondary_finish(scenario, "lost-secondary-finish") as (device, other, fault):
        device_id = device.identity["device_id"]
        first_grant = scenario.active_grant(device_id)
        second_grant = other.active_grant(device_id)
        assert first_grant and second_grant
        assert scenario.host in {row["host_id"] for row in device.hosts()}
        assert device.call("operation", "list")["pending_commands"] == []

        fault.drop_at = None
        operation_id, pending_host = device.call("operation", "list")["pending_pairing"]
        assert pending_host == other.host
        assert device.call("operation", "recover", operation_id)["connection"]["host_id"] == other.host
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert device.sessions(scenario.host) == device.sessions(other.host) == []
        assert scenario.active_grant(device_id) == first_grant
        assert other.active_grant(device_id) == second_grant
