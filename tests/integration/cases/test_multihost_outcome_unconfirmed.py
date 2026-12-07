"""A missing durable Host COMMIT proof stays unresolved."""

import pytest

from environment import wait
from native_creation_helpers import second_native_host
from native_pairing_helpers import interrupt_connect_after

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_cleaned_unconfirmed_commit_retains_pending_until_host_revocation(rust_scenario, rust_paired_device):
    """A lost Host confirmation write remains unknown after cleanup and evolves on revocation."""
    scenario, device = rust_scenario, rust_paired_device
    with second_native_host(scenario, "unconfirmed-secondary") as other:
        scope = f"host_id='{other.host}' AND device_id='{device.identity['device_id']}'"
        scenario.sql_script(
            "CREATE TRIGGER fail_confirmation BEFORE UPDATE ON pairing_outcomes "
            "WHEN NEW.host_confirmed BEGIN SELECT RAISE(ABORT, 'fixture'); END"
        )
        commit_row = (
            "request_id = (SELECT commit_request_id FROM pairing_outcomes "
            f"WHERE {scope} AND commit_binding_verified "
            "AND NOT host_confirmed AND NOT host_confirmation_verified)"
        )
        # A retained COMMIT can prove confirmation after token and operation
        # cleanup. Clear the request and result too to test the missing proof.
        def committed_without_confirmation():
            wait(lambda: scenario.sql(
                f"SELECT count(*) FROM requests WHERE {commit_row} "
                "AND (length(request_body)>0 OR length(result_body)>0)"
            ) == "1", timeout=15)
            wait(lambda: other.active_grant(device.identity["device_id"]), timeout=15, process=other.plugin)

        interrupt_connect_after(other, device, other.create_invitation()["pairingUri"], committed_without_confirmation)
        scenario.sql_script(
            "UPDATE requests SET request_body=X'', result_body=X'', "
            f"expires_at=unixepoch()*1000-1000,bodies_cleared=true WHERE {commit_row}; "
            "DROP TRIGGER fail_confirmation; "
            f"DELETE FROM pairing_operations WHERE {scope}; "
            f"DELETE FROM pairing_tokens WHERE host_id='{other.host}'"
        )
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE {commit_row} AND bodies_cleared "
            "AND length(request_body)=0 AND length(result_body)=0"
        ) == "1"
        for _ in range(2):
            operation_id, host = device.call("operation", "list")["pending_pairing"]
            assert host == other.host
            code, result = device.invoke("operation", "recover", operation_id, success=False)
            assert code != 0
            stage = result[-1]["error"]["code"]
            assert stage != "pairing_committed_unavailable"
            assert stage != "unauthorized"
            assert stage != "not_found"
            assert stage != "internal"
            assert stage == "pairing_committed_unconfirmed"
        history, = device.call("operation", "list")["pairing_history"]
        assert history["status"] == "committed_host_confirmation_unknown"

        other.revoke_from_host(device)
        wait(lambda: scenario.sql(f"SELECT revoked_at IS NOT NULL FROM grants WHERE {scope}") == "1", timeout=20)
        assert other.host not in {row["host_id"] for row in device.hosts()}
        other.pair_device(device, other.create_invitation()["pairingUri"])
        assert device.identity["host_id"] == other.host
        updated, = device.call("operation", "list")["pairing_history"]
        assert updated["status"] == "committed_unavailable"
        assert updated["claim_id"] == history["claim_id"]
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
