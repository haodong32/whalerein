"""A pairing invitation authorizes exactly one device."""
import json
import subprocess

import pytest

from environment import Device, ROOT, wait
from journey_helpers import sql as scalar

pytestmark = pytest.mark.chain


@pytest.mark.description(
    "A second device reusing a consumed invitation gets a deterministic conflict "
    "and the first device keeps the only grant"
)
def test_second_device_cannot_reuse_a_consumed_invitation(scenario):
    invitation = scenario.create_invitation()
    first = Device(scenario.directory, "client")
    first.identity = first.call('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation["pairingUri"])
    first_device_id = first.identity["device_id"]

    second = Device(scenario.directory, "client-2")
    code, envelopes = second.invoke('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation["pairingUri"], success=False)
    assert code == 8, "a consumed invitation must report a deterministic conflict"
    error = envelopes[-1]["error"]
    assert error["code"] == "conflict"
    assert "used" in error["message"].lower()

    # A is still paired and can use its grant.
    assert scenario.host in {host["host_id"] for host in first.hosts()}
    assert first.sessions(scenario.host) == []

    # Exactly one committed grant, one device row and one consumed invitation.
    assert scalar(scenario.schema, "SELECT count(*) FROM grants") == "1"
    assert (
        scalar(
            scenario.schema,
            f"SELECT count(*) FROM grants WHERE device_id='{first_device_id}' AND revoked_at IS NULL",
        )
        == "1"
    )
    assert scalar(scenario.schema, "SELECT count(*) FROM devices") == "1"
    assert (
        scalar(
            scenario.schema,
            "SELECT count(*) FROM pairing_tokens WHERE used_at IS NOT NULL",
        )
        == "1"
    )
    assert (
        scalar(
            scenario.schema,
            f"SELECT count(*) FROM pairing_tokens WHERE host_id='{scenario.host}' AND used_at IS NULL",
        )
        == "0"
    )


@pytest.mark.description(
    "A valid invitation without owner approval cannot activate a Device grant."
)
def test_proved_invitation_can_be_rejected_by_local_owner(scenario):
    invitation = scenario.create_invitation(approve=False)
    device = Device(scenario.directory, "pending-owner")
    process = subprocess.Popen(
        device.args("host", "connect", "--invite-stdin", "--yes"),
        cwd=ROOT,
        env=device.env(),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        process.stdin.write(invitation["pairingUri"])
        process.stdin.close()
        process.stdin = None
        pending = []

        def owner_request_arrived():
            pending[:] = scenario.owner_request(scenario.host, "owner-pending")
            return len(pending) == 1

        wait(owner_request_arrived, timeout=15)
        assert scalar(scenario.schema, "SELECT count(*) FROM grants WHERE revoked_at IS NULL") == "0"
        assert scenario.owner_request(
            scenario.host, "owner-decide", claimId=pending[0], approved=False
        )["recorded"]
        output, _ = process.communicate(timeout=20)
        assert process.returncode != 0
        outcome = json.loads(output.splitlines()[-1])
        assert outcome["error"]["code"] == "approval_rejected"
        assert scalar(scenario.schema, "SELECT count(*) FROM grants WHERE revoked_at IS NULL") == "0"
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
