"""A missing durable Host COMMIT proof is never turned into success."""
import pytest
from environment import http, wait
from native_environment import NativeScenario

pytestmark = pytest.mark.__getattr__('native-dsh')


def test_cleaned_unconfirmed_commit_retains_pending_until_host_revocation(scenario, paired_device):
    """A lost Host confirmation write remains unknown after cleanup and later evolves safely on Host revocation."""
    directory = scenario.directory / 'second-native'
    directory.mkdir()
    other = NativeScenario(directory, scenario.schema)
    other.host = 'host-integration-2'
    other.http_port = 3110
    other.env = scenario.env.copy()
    def invitation():
        return other.create_invitation()['pairingUri']
    try:
        other.start_native()
        scenario.sql_script(
            "CREATE TRIGGER fail_confirmation BEFORE UPDATE ON pairing_outcomes "
            "WHEN NEW.host_confirmed BEGIN SELECT RAISE(ABORT, 'fixture'); END"
        )
        code, _ = paired_device.invoke('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation(), success=False)
        assert code != 0
        commit_row = (
            "request_id = (SELECT commit_request_id FROM pairing_outcomes "
            "WHERE host_id='host-integration-2' AND commit_binding_verified "
            "AND NOT host_confirmed AND NOT host_confirmation_verified)"
        )
        # The stored COMMIT ACK can prove confirmation even after the token
        # and operation records expire. Simulate request body cleanup too.
        wait(lambda: scenario.sql(
            f"SELECT count(*) FROM requests WHERE {commit_row} "
            "AND (length(request_body)>0 OR length(result_body)>0)"
        ) == "1", timeout=10)
        scenario.sql_script(
            "UPDATE requests SET request_body=X'', result_body=X'', "
            f"bodies_cleared=true WHERE {commit_row}; "
            "DROP TRIGGER fail_confirmation; "
            "DELETE FROM pairing_operations WHERE host_id='host-integration-2'; "
            "DELETE FROM pairing_tokens WHERE host_id='host-integration-2'"
        )
        assert scenario.sql(
            f"SELECT count(*) FROM requests WHERE {commit_row} AND bodies_cleared "
            "AND length(request_body)=0 AND length(result_body)=0"
        ) == "1"
        for _ in range(2):
            operation_id, _ = paired_device.call('operation', 'list')['pending_pairing']
            code, result = paired_device.invoke('operation', 'recover', operation_id, success=False)
            assert code != 0 and result[-1]['error']['code'] == 'pairing_committed_unconfirmed'
        history = paired_device.call('operation', 'list')['pairing_history']
        assert len(history) == 1 and history[0]['status'] == 'committed_host_confirmation_unknown'
        assert other.request('gx-revoke-host-grant', deviceId=paired_device.identity['device_id'])['revoked']
        wait(lambda: other.host not in {row['host_id'] for row in paired_device.hosts()},timeout=20)
        assert paired_device.call('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation())['host_id'] == other.host
        history = paired_device.call('operation', 'list')['pairing_history']
        assert len(history) == 1 and history[0]['status'] == 'committed_unavailable'
        assert {scenario.host,other.host} <= {row['host_id'] for row in paired_device.hosts()}
    finally:
        other.close()
