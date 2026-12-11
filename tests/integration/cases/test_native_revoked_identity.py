"""Cross-process revocation preserves only opaque unconfirmed command identities."""
import subprocess
from contextlib import contextmanager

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


@contextmanager
def removal_waiting_for_receipt(scenario, device, session, native, item):
    """Hold the real removal response while a separate CLI process revokes."""
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_name("source-counters.hold-queue-result")
    gate.touch(exist_ok=False)
    args = device.args("session", "queue", "remove", session, "--item", item)
    process = subprocess.Popen(
        args, cwd=ROOT, env=device.env(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    try:
        wait(lambda: "queue-result-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=15)
        assert native_queue_ids(scenario, native) == []
        pending, = device.call("operation", "list")["pending_commands"]
        assert queue_journal_state(scenario, pending["command_id"]) == [("admitted",)]
        yield process, gate, pending
    finally:
        gate.unlink(missing_ok=True)
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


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


def test_native_repair_keeps_the_revoked_command_unrecoverable(revocation_queue):
    """A repaired profile can list the retired command identity without recovering or repeating it."""
    scenario, device, session, native, item = revocation_queue
    with removal_waiting_for_receipt(scenario, device, session, native, item) as (process, gate, pending):
        identity = pending["request_id"]
        original_device = device.identity["device_id"]
        assert device.invoke("device", "revoke", "--yes", success=False)[0] == 0
        gate.unlink()
        # With its old credential rejected the outstanding CLI may have to
        # exhaust its result lookup window before it can exit.
        process.communicate(timeout=55)
        assert process.returncode != 0
        assert native_queue_ids(scenario, native) == []
        invitation = scenario.create_invitation()["pairingUri"]
        scenario.pair_device(device, invitation)
        # A repair keeps the device identity, so the opaque entry remains
        # attributable to this profile for manual review.
        assert device.identity["device_id"] == original_device
        assert retained_request_ids(device) == [identity]
        code, values = device.invoke("operation", "recover", identity, success=False)
        assert code == 3 and values[-1]["error"]["code"] == "not_found"
        assert values[-1].get("data") is None
        assert native_queue_ids(scenario, native) == []
