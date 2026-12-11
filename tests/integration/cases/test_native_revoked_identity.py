"""Cross-process revocation preserves only opaque unconfirmed command identities."""
import subprocess

import pytest
from environment import ROOT, wait
from native_queue_helpers import arm_queue_fault, held_native_queue, queue_journal_state

pytestmark = [pytest.mark.__getattr__("native-dsh"), pytest.mark.source_queue_probe]


def retained_request_ids(device):
    directory = device.data_dir / "unconfirmed-commands"
    return sorted(entry.stem for entry in directory.glob("*.json"))


def revocation_marker(device):
    path = device.data_dir / "admission-revoked"
    return path.read_text().strip() if path.exists() else ""


@pytest.fixture
def revocation_queue(rust_scenario, rust_paired_device, rust_session_id):
    with held_native_queue(rust_scenario, rust_paired_device, rust_session_id, "synthetic queued removal") as (native, [queued]):
        yield rust_scenario, rust_paired_device, rust_session_id, native, queued["id"]


def native_queue_ids(scenario, native):
    return [queued["id"] for queued in scenario.request("queue.read", session_id=native)["items"]]


def remove_without_receipt(scenario, device, session, native, item):
    arm_queue_fault(scenario, "receipt")
    code, envelopes = device.invoke("session", "queue", "remove", session, "--item", item, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    pending, = device.call("operation", "list")["pending_commands"]
    assert queue_journal_state(scenario, pending["command_id"]) == [("unknown",)]
    assert native_queue_ids(scenario, native) == []
    return pending




def test_native_confirmed_revocation_survives_sigkill_until_explicit_forget(revocation_queue):
    """Confirmed revocation fences later commands until the user explicitly forgets local state."""
    scenario, device, session, native, item = revocation_queue
    remove_without_receipt(scenario, device, session, native, item)
    barrier=device.directory / "revoke-paused"
    env=device.env(WHALEREIN_TEST_REVOCATION_BARRIER=str(barrier))
    process=subprocess.Popen(device.args("--yes", 'device', 'revoke'), cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        wait(barrier.exists, timeout=20)
        assert (device.data_dir / "admission-revoked").exists()
        process.kill()
        process.communicate(timeout=5)
        assert process.returncode < 0
        path = device.data_dir
        marker = revocation_marker(device)
        assert marker.startswith("confirmed:")
        regional = (path / "regional.json").read_bytes()
        assert (path / "cache.sqlite3").is_file()
        assert not device.has_secret("device-token")
        assert not device.has_secret("cache-key")

        assert device.call("status")["device_access"] == "revoked"
        code, values = device.invoke("operation", "list", success=False)
        assert code == 4 and values[-1]["error"]["code"] == "revoked"
        assert "unable to verify" in values[-1]["error"]["message"]
        assert revocation_marker(device) == marker
        assert (path / "regional.json").read_bytes() == regional
        assert (path / "cache.sqlite3").is_file()
        assert retained_request_ids(device) == []

        forgotten = device.call("device", "forget", "--local-only", "--yes")
        assert forgotten["identity_forgotten"] is True
        assert forgotten["remote_grant_may_remain"] is True
        assert device.call("operation", "list")["pending_commands"] == []
        assert not (path / "cache.sqlite3").exists()
        assert not (path / "regional.json").exists()
        assert not device.has_secret("device-identity")
        assert native_queue_ids(scenario, native) == []
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)

