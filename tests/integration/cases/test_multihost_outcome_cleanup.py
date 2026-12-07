"""Retained pairing outcomes after Access removes transient state."""

from concurrent.futures import ThreadPoolExecutor

import pytest

from environment import wait
from native_pairing_helpers import lost_secondary_finish

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.parametrize('revoke_host', [
    pytest.param(False, marks=pytest.mark.description('A cleaned pairing with a durably confirmed Host COMMIT recovers the original device credential.')),
    pytest.param(True, marks=pytest.mark.description('A cleaned committed pairing with a revoked grant remains available as redacted evidence.')),
])
def test_committed_outcome_survives_access_cleanup(revoke_host, rust_scenario):
    """A minimal authenticated outcome survives cleanup independently of the invitation and pairing operation."""
    _exercise_committed_outcome_cleanup(revoke_host, False, rust_scenario)


def test_confirmed_outcome_recovers_when_commit_body_is_cleaned_first(rust_scenario):
    """A confirmed pairing recovers when its outbox body is gone but its operation remains."""
    _exercise_committed_outcome_cleanup(False, True, rust_scenario)


def test_unproven_legacy_outcome_preserves_pending_credential(rust_scenario):
    """An unproven active legacy confirmation remains unknown without deleting pending credentials."""
    _exercise_committed_outcome_cleanup(False, True, rust_scenario, unproven=True)


def test_revoked_unproven_legacy_outcome_is_unavailable(rust_scenario):
    """An inactive exact legacy pairing remains unavailable without claiming Host confirmation."""
    _exercise_committed_outcome_cleanup(True, True, rust_scenario, unproven=True)


def test_legacy_active_commit_without_durable_ack_recovers_without_new_grant(rust_scenario):
    """An active legacy pairing can recover by replaying its retained valid COMMIT after ACK loss."""
    _exercise_committed_outcome_cleanup(False, True, rust_scenario, unproven=True, replay_commit=True)


def _exercise_committed_outcome_cleanup(revoke_host, retain_operation, rust_scenario, unproven=False, replay_commit=False):
    scenario = rust_scenario
    with lost_secondary_finish(scenario, "outcome-cleanup-secondary") as (device, other, fault):
        device_id = device.identity["device_id"]
        scope = f"host_id='{other.host}' AND device_id='{device_id}'"
        retained = f"SELECT commit_request_id FROM pairing_operations WHERE {scope}"
        if revoke_host:
            other.revoke_from_host(device)
            wait(lambda: scenario.sql(f"SELECT revoked_at IS NOT NULL FROM grants WHERE {scope}") == "1", timeout=20)
            assert other.host not in {row["host_id"] for row in device.hosts()}

        if retain_operation:
            if replay_commit:
                # Restore the unknown Access copy while retaining the exact
                # COMMIT that an explicit recovery may safely replay.
                cleanup = (
                    "UPDATE requests SET result_body=X'',status='unknown',forward_state='none' "
                    f"WHERE request_id=({retained})"
                )
            else:
                cleanup = (
                    "UPDATE requests SET request_body=X'',result_body=X'',bodies_cleared=true "
                    f"WHERE request_id=({retained})"
                )
            if unproven:
                cleanup += (
                    "; UPDATE pairing_outcomes SET host_confirmed=true,commit_binding_verified=false,"
                    f"host_confirmation_verified=false WHERE {scope}"
                )
        else:
            cleanup = (
                f"DELETE FROM pairing_operations WHERE {scope}; "
                f"DELETE FROM pairing_tokens WHERE host_id='{other.host}'"
            )
        scenario.sql_script(cleanup)
        fault.drop_at = None
        pending = device.call("operation", "list")["pending_pairing"]
        operation_id, pending_host = pending
        assert pending_host == other.host

        if replay_commit:
            generation = f"SELECT grant_generation FROM grants WHERE {scope}"
            before = scenario.sql(generation)
            grant = other.active_grant(device_id)
            assert before and grant
            other.owner("set_pair_commit_reply_hold", enabled=True)
            with ThreadPoolExecutor(max_workers=1) as executor:
                recover = executor.submit(device.call, "operation", "recover", operation_id)
                try:
                    wait(lambda: other.owner("held_pair_commit_replies") == 1, timeout=12, process=other.plugin)
                finally:
                    other.owner("set_pair_commit_reply_hold", enabled=False)
                outcome = recover.result(timeout=15)["connection"]
            assert outcome["host_id"] == other.host
            assert scenario.sql(generation) == before and other.active_grant(device_id) == grant
            assert other.owner("held_pair_commit_replies") == 1
        elif unproven and not revoke_host:
            for _ in range(2):
                code, values = device.invoke("operation", "recover", operation_id, success=False)
                assert code != 0 and values[-1]["error"]["code"] == "pairing_committed_unconfirmed"
                assert device.call("operation", "list")["pending_pairing"] == pending
                assert device.call("status")["default_host"] == scenario.host
            assert scenario.host in {row["host_id"] for row in device.hosts()}
            return
        elif not revoke_host:
            outcome = device.call("operation", "recover", operation_id)["connection"]
            assert outcome["host_id"] == other.host
            assert device.call("operation", "list")["pairing_history"] == []
        else:
            other.pair_device(device, fault.route(other.create_invitation()["pairingUri"]))
            assert device.identity["host_id"] == other.host
            history, = device.call("operation", "list")["pairing_history"]
            assert history["host_id"] == other.host and history["claim_id"]
            assert history["status"] == "committed_unavailable"
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
