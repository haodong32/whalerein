"""Global device revoke while a second pairing is committing locally."""
import json
import subprocess
from concurrent.futures import ThreadPoolExecutor

import pytest
from environment import ROOT, wait
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.chain


def test_old_pairing_reply_cannot_restore_credentials_after_global_revoke(rust_scenario, rust_paired_device):
    """A second Host FINISH reply cannot restore local credentials after a global revoke commits."""
    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]
    barrier = scenario.directory / "pair-before-config"

    def active_grants():
        return scenario.sql(f"SELECT count(*) FROM grants WHERE device_id='{device_id}' AND revoked_at IS NULL")

    with second_native_host(scenario, "pairing-before-global-revoke") as other:
        invite = other.create_invitation()["pairingUri"]
        pair_process = subprocess.Popen(
            device.args("--yes", "host", "connect", "--invite-stdin"), cwd=ROOT,
            env=device.env(WHALEREIN_TEST_PAIR_BEFORE_CONFIG_BARRIER=str(barrier)),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        revoke_process = None
        try:
            pair_process.stdin.write(invite)
            pair_process.stdin.close()
            pair_process.stdin = None
            with ThreadPoolExecutor(max_workers=1) as executor:
                pairing = executor.submit(pair_process.wait)
                try:
                    other.approve_pending_pairing(pairing)
                    wait(barrier.exists, timeout=25)
                    assert active_grants() == "2"
                    revoke_process = subprocess.Popen(
                        device.args("--yes", "device", "revoke"), cwd=ROOT, env=device.env(),
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                    )
                    wait(lambda: active_grants() == "0", timeout=25)
                    barrier.unlink()
                    pairing.result(timeout=20)
                finally:
                    if pair_process.poll() is None:
                        pair_process.kill()
            pair_output, _ = pair_process.communicate(timeout=5)
            revoke_output, _ = revoke_process.communicate(timeout=30)
            assert pair_process.returncode != 0
            assert json.loads(pair_output)["error"]["code"] in {"revoked", "unavailable"}
            assert revoke_process.returncode == 0 and json.loads(revoke_output)["data"]["revoked"]
            assert device.call("status")["device_access"] == "revoked"
            operations = device.call("operation", "list")
            assert operations["pending_pairing"] is None
            history, = operations["pairing_history"]
            assert history["host_id"] == other.host and history["status"] == "unconfirmed_revoked"
        finally:
            barrier.unlink(missing_ok=True)
            for process in (pair_process, revoke_process):
                if process is not None and process.poll() is None:
                    process.kill()
                    process.communicate(timeout=5)


def test_forget_cannot_replace_identity_during_revocation_cleanup(rust_scenario, rust_paired_device):
    """A concurrent forget cannot cross an active global cleanup admission lock."""
    scenario, paired_device = rust_scenario, rust_paired_device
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
        previous_device = paired_device.identity["device_id"]
        scenario.pair_device(paired_device, scenario.create_invitation()["pairingUri"])
        assert paired_device.identity["device_id"] != previous_device
        assert (paired_device.data_dir / 'regional.json').exists()
    finally:
        if barrier.exists(): barrier.unlink()
        if process.poll() is None: process.kill(); process.communicate(timeout=5)


def test_revoke_then_ordinary_forget_allows_a_new_pairing(rust_scenario, rust_paired_device):
    """After a global revoke, an ordinary forget clears the identity so the next invitation issues a new device."""
    scenario, paired_device = rust_scenario, rust_paired_device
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
    previous_device = paired_device.identity["device_id"]
    scenario.pair_device(paired_device, scenario.create_invitation()["pairingUri"])
    assert paired_device.identity["device_id"] != previous_device
    assert (paired_device.data_dir / 'regional.json').exists()


def test_sigkill_after_repair_commit_keeps_new_grant(rust_scenario, rust_paired_device):
    """A killed re-pair after its config commit never replays old revocation onto the new grant."""
    scenario, paired_device = rust_scenario, rust_paired_device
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
        with ThreadPoolExecutor(max_workers=1) as executor:
            pairing = executor.submit(process.wait)
            try:
                scenario.approve_pending_pairing(pairing)
                wait(barrier.exists, timeout=20)
            finally:
                if process.poll() is None:
                    process.kill()
        process.communicate(timeout=5)
        assert not (paired_device.data_dir / "admission-revoked").exists()
        assert paired_device.call("host", "list")["hosts"]
        assert (paired_device.data_dir / "regional.json").exists()
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_read_only_startup_does_not_clear_new_grant(rust_scenario, rust_paired_device):
    """Opening status preserves a newer pairing while its revocation is pending."""
    scenario, paired_device = rust_scenario, rust_paired_device
    paired_device.revoke()
    scenario.pair_device(paired_device, scenario.create_invitation()["pairingUri"])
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
