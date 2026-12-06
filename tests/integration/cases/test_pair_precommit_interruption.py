"""Recover the same proved Standalone pairing after a pre-COMMIT disconnect."""

import sqlite3
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from environment import ROOT
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_interrupted_commit_leaves_original_grant_and_recovers(rust_scenario, rust_paired_device, rust_session_id):
    """A disconnected CLI preserves the prior grant and resumes the same approved claim."""
    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]

    def grants():
        return {row[0] for row in scenario.query(
            f"SELECT host_id FROM grants WHERE device_id='{device_id}' AND revoked_at IS NULL"
        )}

    with (
        closing(PairingInterruption(drop_at="status")) as fault,
        second_native_host(scenario, "precommit-secondary") as other,
    ):
        invite = fault.route(other.create_invitation()["pairingUri"])
        process = subprocess.Popen(
            device.args("host", "connect", "--invite-stdin", "--yes"), cwd=ROOT, env=device.env(),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            process.stdin.write(invite)
            process.stdin.close()
            process.stdin = None
            with ThreadPoolExecutor(max_workers=1) as executor:
                pairing = executor.submit(process.wait)
                try:
                    other.approve_pending_pairing(pairing)
                    assert fault.lost.wait(15), "CLI did not poll the proved FINISH"
                    assert grants() == {scenario.host}
                finally:
                    if process.poll() is None:
                        process.kill()
            process.communicate(timeout=5)
            assert process.returncode != 0
            assert grants() == {scenario.host}
            assert [row["session_id"] for row in device.sessions(scenario.host)] == [rust_session_id]

            operation_id, host_id = device.call("operation", "list")["pending_pairing"]
            assert host_id == other.host and operation_id
            assert fault.blocked_claim == operation_id
            other.plugin.close()
            other.start_plugin()
            with closing(sqlite3.connect(other.hub_database.as_uri() + "?mode=ro", uri=True)) as state:
                approved = state.execute(
                    "SELECT state FROM standalone_claims_pq WHERE claim_id = ?", (fault.blocked_claim,),
                ).fetchone()
            # The stored owner decision is still APPROVED_PENDING_COMMIT.
            assert approved == (2,)
            fault.drop_at = None
            recovered = device.call("operation", "recover", operation_id)
            assert recovered["connection"]["host_id"] == other.host
            assert device.call("operation", "list")["pending_pairing"] is None
            assert grants() == {scenario.host, other.host}
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=5)
