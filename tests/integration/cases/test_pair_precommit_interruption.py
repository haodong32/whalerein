"""Recover the same proved Standalone pairing after a pre-COMMIT disconnect."""

import subprocess

import pytest

from environment import ROOT, wait
from journey_helpers import PairingInterruption
from native_environment import NativeScenario

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_interrupted_commit_leaves_original_grant_and_recovers(scenario, paired_device):
    """A disconnected CLI preserves the prior grant and resumes the same approved claim."""
    device = paired_device
    device_id = device.identity["device_id"]
    first_session = scenario.create()
    directory = scenario.directory / "second-native"
    directory.mkdir()
    other = NativeScenario(directory, scenario.schema)
    other.host = "host-integration-2"
    other.http_port = 3110
    other.env = scenario.env.copy()
    fault = PairingInterruption(drop_at="status")
    process = None

    def grants():
        return {
            host_id for host_id, grant_device in scenario.query(
                "SELECT host_id, device_id FROM grants WHERE revoked_at IS NULL"
            ) if grant_device == device_id
        }

    try:
        other.start_native()
        invitation = fault.route(other.create_invitation()["pairingUri"])
        process = subprocess.Popen(
            device.args("host", "connect", "--invite-stdin", "--yes"),
            cwd=ROOT,
            env=device.env(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        process.stdin.write(invitation)
        process.stdin.close()
        process.stdin = None
        assert fault.lost.wait(15), "CLI did not poll the proved FINISH"
        wait(
            lambda: other.request("owner-approval-state", claimId=fault.blocked_claim) == "approved",
            timeout=10,
        )
        assert grants() == {scenario.host}
        process.kill()
        process.communicate(timeout=10)
        assert process.returncode != 0
        assert grants() == {scenario.host}
        assert [row["session_id"] for row in device.sessions(scenario.host)] == [first_session]

        pending = device.call("operation", "list")["pending_pairing"]
        operation_id, host_id = pending
        assert host_id == other.host and operation_id
        # Retain the on-disk owner decision across a Host restart.
        other.native.close()
        other.start_native()
        assert other.request("owner-approval-state", claimId=fault.blocked_claim) == "approved"
        fault.drop_at = None
        recovered = device.call("operation", "recover", operation_id)
        assert recovered["connection"]["host_id"] == other.host
        assert device.call("operation", "list")["pending_pairing"] is None
        assert grants() == {scenario.host, other.host}
    finally:
        if process and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        fault.close()
        other.close()
