"""Authorized Host presence and cached session discovery during outages."""

import pytest

from environment import wait

pytestmark = pytest.mark.chain


@pytest.mark.description(
    "When the Host goes offline, hosts reports online=false and sessions falls back to the complete cached snapshot with source=cache."
)
def test_hosts_offline_presence_and_cached_sessions(scenario, paired_device, session_id):
    """Offline discovery and the non-empty cache fallback are both explicit."""
    assert paired_device.call('host', 'list')["hosts"][0]["online"] is True
    online = paired_device.sessions(scenario.host)
    assert online, "the online listing must contain the fixture session"

    scenario.plugin.close()
    wait(
        lambda: not next(
            (row["online"] for row in paired_device.hosts() if row["host_id"] == scenario.host),
            True,
        ),
        timeout=30,
    )
    host = paired_device.call('host', 'list')["hosts"][0]
    assert host["host_id"] == scenario.host
    assert host["online"] is False

    code, values = paired_device.invoke('session', 'list', "--host", scenario.host)
    assert code == 0
    data = values[-1]["data"]
    assert data["source"] == "cache"
    assert data["complete"] is False
    assert [row["session_id"] for row in data["sessions"]] == [
        row["session_id"] for row in online
    ]
