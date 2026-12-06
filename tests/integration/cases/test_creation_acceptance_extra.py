"""Creation-specific security and independent-device acceptance."""
import pytest
from environment import Device

pytestmark = pytest.mark.chain


@pytest.mark.source_create_counter
def test_creation_unauthorized_clients_do_not_invoke_source(rust_scenario, rust_paired_device):
    """Unpaired and revoked devices cannot create a source session or receive its identity."""
    scenario, paired_device = rust_scenario, rust_paired_device
    before = scenario.source_create_calls()
    stranger = Device(scenario.directory / 'create-stranger')
    code, values = stranger.invoke('session', 'create', '--host', scenario.host, success=False)
    assert code != 0 and all('lifecycle_receipt' not in value.get('data', {}) for value in values)
    assert scenario.source_create_calls() == before
    scenario.revoke_from_host(paired_device)
    code, values = paired_device.invoke('session', 'create', '--host', scenario.host, success=False)
    assert code != 0 and all('lifecycle_receipt' not in value.get('data', {}) for value in values)
    assert scenario.source_create_calls() == before


@pytest.mark.source_create_counter
def test_creation_two_authorized_devices_get_independent_sessions(rust_scenario, rust_paired_device):
    """Two independently paired devices create distinct source sessions in the same default location."""
    scenario, paired_device = rust_scenario, rust_paired_device
    other = scenario.pair("second-device")
    assert other.identity['device_id'] != paired_device.identity['device_id']
    before = scenario.source_create_calls()
    first = paired_device.call('session', 'create', '--host', scenario.host)['lifecycle_receipt']['session_id']
    second = other.call('session', 'create', '--host', scenario.host)['lifecycle_receipt']['session_id']
    assert first and second and first != second
    assert scenario.source_create_calls() == before + 2
    assert {first, second} <= {item['session_id'] for item in paired_device.sessions(scenario.host)}


@pytest.mark.source_create_counter
def test_creation_wrong_host_route_does_not_replay_source(rust_scenario, rust_paired_device):
    """A captured create request cannot execute through a different Host route."""
    scenario, paired_device = rust_scenario, rust_paired_device
    receipt = paired_device.call('session', 'create', '--host', scenario.host)['lifecycle_receipt']
    before = scenario.source_create_calls()
    with pytest.raises(RuntimeError, match=r'HTTP (400|401|403|404)'):
        scenario.replay_command(paired_device, route_host_override='fixture-other-host')
    assert scenario.source_create_calls() == before
    assert receipt['session_id']


@pytest.mark.source_create_counter
def test_creation_refresh_failure_does_not_repeat_create(rust_scenario, rust_paired_device):
    """A failed session-list refresh keeps the confirmed identity and does not repeat creation."""
    scenario, paired_device = rust_scenario, rust_paired_device
    before = scenario.source_create_calls()
    receipt = paired_device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
    identity = receipt["session_id"]
    assert identity and receipt["disposition"] == "READY"
    scenario.fail_next_inventory_read()
    assert scenario.owner("refresh_inventory") == {
        "complete": False,
        "replaced_membership": False,
    }
    assert scenario.source_create_calls() == before + 1
    assert scenario.owner("refresh_inventory")["complete"] is True
    assert any(item["session_id"] == identity for item in paired_device.sessions(scenario.host))
    assert scenario.source_create_calls() == before + 1
