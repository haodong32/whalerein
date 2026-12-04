"""Global device revoke while a second pairing is committing locally."""
import json
import subprocess
import pytest
from environment import ROOT, wait
from journey_helpers import SecondHost

pytestmark = pytest.mark.chain


def test_old_pairing_reply_cannot_restore_credentials_after_global_revoke(scenario, paired_device):
    """A second Host FINISH reply cannot restore local credentials after a global revoke commits."""
    other = SecondHost(scenario)
    pair_process=None;revoke_process=None
    barrier=scenario.directory/'pair-before-config'
    env = paired_device.env()
    common = paired_device.args("--yes")
    def active_grants():
        return sum(
            row[0] == paired_device.identity["device_id"]
            for row in scenario.query("SELECT device_id FROM grants WHERE revoked_at IS NULL")
        )
    try:
        invite=scenario.create_invitation(other.host)['pairingUri']
        pair_process=subprocess.Popen([*common, 'host', 'connect', '--invite-stdin'],cwd=ROOT,env={**env,'WHALEREIN_TEST_PAIR_BEFORE_CONFIG_BARRIER':str(barrier)},stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        pair_process.stdin.write(invite)
        pair_process.stdin.close()
        pair_process.stdin = None
        wait(barrier.exists,timeout=25)
        revoke_process=subprocess.Popen([*common, 'device', 'revoke'],cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        wait(lambda:active_grants()==0,timeout=25)
        barrier.unlink()
        pair_output,_=pair_process.communicate(timeout=20)
        revoke_output,_=revoke_process.communicate(timeout=30)
        pair_result=json.loads(pair_output)
        revoke_result=json.loads(revoke_output)
        assert pair_process.returncode != 0 and pair_result['error']['code'] in ('revoked','unavailable')
        assert revoke_process.returncode == 0 and revoke_result['data']['revoked']
        status = paired_device.call("status")
        assert status["device_access"] == "revoked"
        operations = paired_device.call("operation", "list")
        assert operations["pending_pairing"] is None
        history = operations["pairing_history"]
        assert len(history)==1 and history[0]['status']=='unconfirmed_revoked'
    finally:
        if barrier.exists():barrier.unlink()
        for process in (pair_process,revoke_process):
            if process and process.poll() is None:process.kill();process.communicate(timeout=5)
        other.close()


def test_forget_cannot_replace_identity_during_revocation_cleanup(scenario, paired_device):
    """A concurrent forget cannot cross an active global cleanup admission lock."""
    barrier = scenario.directory / 'revoke-before-cleanup'
    env = paired_device.env()
    common = paired_device.args("--yes")
    process = subprocess.Popen([*common, 'device', 'revoke'], cwd=ROOT, env={**env, 'WHALEREIN_TEST_REVOCATION_BARRIER': str(barrier)}, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(barrier.exists, timeout=25)
        forget = subprocess.run([*common, 'device', 'forget', '--local-only'], cwd=ROOT, env=env, capture_output=True, text=True, timeout=15)
        assert forget.returncode != 0
        barrier.unlink()
        output, _ = process.communicate(timeout=30)
        assert process.returncode == 0 and json.loads(output)['data']['revoked']
        forgotten = subprocess.run([*common, 'device', 'forget', '--local-only'], cwd=ROOT, env=env, capture_output=True, text=True, timeout=15)
        assert forgotten.returncode == 0
        invitation = scenario.create_invitation()['pairingUri']
        paired = subprocess.run([*common, 'host', 'connect', '--invite-stdin'], cwd=ROOT, env=env, input=invitation, capture_output=True, text=True, timeout=25)
        assert paired.returncode == 0
        new_device = json.loads(paired.stdout)['data']['device_id']
        assert new_device != paired_device.identity['device_id']
        assert (paired_device.data_dir / 'regional.json').exists()
    finally:
        if barrier.exists(): barrier.unlink()
        if process.poll() is None: process.kill(); process.communicate(timeout=5)


def test_revoke_then_ordinary_forget_allows_a_new_pairing(scenario, paired_device):
    """After a global revoke, an ordinary forget clears the identity so the next invitation issues a new device."""
    env = paired_device.env()
    common = paired_device.args("--yes")
    revoked = subprocess.run([*common, 'device', 'revoke'], cwd=ROOT, env=env, capture_output=True, text=True, timeout=30)
    assert revoked.returncode == 0 and json.loads(revoked.stdout)['data']['revoked']
    forgotten = subprocess.run([*common, 'device', 'forget'], cwd=ROOT, env=env, capture_output=True, text=True, timeout=15)
    assert forgotten.returncode == 0
    assert json.loads(forgotten.stdout)['data'] == {
        'identity_forgotten': True,
        'local_only': False,
        'remote_grant_may_remain': False,
    }
    assert not (paired_device.data_dir / 'regional.json').exists()
    invitation = scenario.create_invitation()
    paired = subprocess.run([*common, 'host', 'connect', '--invite-stdin'], cwd=ROOT, env=env, input=invitation['pairingUri'], capture_output=True, text=True, timeout=25)
    assert paired.returncode == 0
    assert json.loads(paired.stdout)['data']['device_id'] != paired_device.identity['device_id']
    assert (paired_device.data_dir / 'regional.json').exists()


def test_sigkill_after_repair_commit_keeps_new_grant(scenario, paired_device):
    """A killed re-pair after its config commit never replays old revocation onto the new grant."""
    assert paired_device.invoke("device", "revoke", "--yes", success=False)[0] == 0
    invitation = scenario.create_invitation()
    barrier = paired_device.directory / "after-repair"
    process = subprocess.Popen(
        paired_device.args("--yes", "host", "connect", "--invite-stdin"),
        cwd=ROOT,
        env=paired_device.env(WHALEREIN_TEST_PAIR_COMMITTED_BARRIER=str(barrier)),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        process.stdin.write(invitation["pairingUri"])
        process.stdin.close()
        process.stdin = None
        wait(barrier.exists, timeout=20)
        process.kill()
        process.communicate(timeout=5)
        assert not (paired_device.data_dir / "admission-revoked").exists()
        assert paired_device.call("host", "list")["hosts"]
        assert (paired_device.data_dir / "regional.json").exists()
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_read_only_startup_does_not_clear_new_grant(scenario, paired_device):
    """Opening status preserves a newer pairing while its revocation is pending."""
    paired_device.revoke()
    invitation = scenario.create_invitation()
    paired_device.pair(invitation["pairingUri"])
    path = paired_device.data_dir
    barrier = paired_device.directory / "new-revoke"
    process = subprocess.Popen(
        paired_device.args("device", "revoke", "--yes"),
        cwd=ROOT,
        env=paired_device.env(WHALEREIN_TEST_BEFORE_DELETE_BARRIER=str(barrier)),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wait(barrier.exists, timeout=20)
        marker = path / "admission-revoked"
        before = marker.read_bytes() if marker.exists() else None
        config = (path / "regional.json").read_bytes()
        assert paired_device.has_secret("device-token")
        outcome = paired_device.call("status")
        assert outcome["device_access"] == "revocation_pending"
        assert (path / "regional.json").read_bytes() == config
        assert (marker.read_bytes() if marker.exists() else None) == before
        assert paired_device.has_secret("device-token")
    finally:
        barrier.unlink(missing_ok=True)
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
