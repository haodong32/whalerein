"""Cross-process revocation preserves only opaque unconfirmed command identities."""
import json
import os
import subprocess
from contextlib import contextmanager

import pytest
from environment import ROOT, wait
from native_queue_helpers import arm_queue_fault, held_native_queue, queue_journal_state, queue_update_count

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


def test_native_revocation_preserves_admitted_command_across_cli_processes(revocation_queue):
    """A separately revoked profile retains an admitted native command for manual verification."""
    scenario, device, session, native, item = revocation_queue
    with removal_waiting_for_receipt(scenario, device, session, native, item) as (process, gate, pending):
        identity = pending["request_id"]
        assert device.invoke("device", "revoke", "--yes", success=False)[0] == 0
        assert device.call("operation", "list")["pending_commands"] == []
        assert retained_request_ids(device) == [identity]
        assert not (device.data_dir / "cache.sqlite3").exists()
        data = (device.data_dir / "unconfirmed-commands" / (identity + ".json")).read_text()
        assert pending["command_id"] not in data and pending["host_id"] not in data
        gate.unlink()
        # With its old credential rejected the outstanding CLI may have to
        # exhaust its result lookup window before it can exit.
        process.communicate(timeout=55)
        assert process.returncode != 0
        assert native_queue_ids(scenario, native) == []
        assert retained_request_ids(device) == [identity]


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


def test_native_revocation_fences_waiting_admission_across_processes(revocation_queue):
    """A process paused before cache admission cannot submit after another process revokes."""
    import signal

    scenario, device, session, native, item = revocation_queue
    ready = device.directory / "admission-waiting"
    process = subprocess.Popen(
        device.args("session", "queue", "remove", session, "--item", item),
        cwd=ROOT,
        env=device.env(WHALEREIN_TEST_CACHE_INIT_BARRIER=str(ready)),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    stopped = False
    count = queue_update_count(scenario)
    try:
        # The cache-init barrier is already before admission lock acquisition.
        # Holding the same lock in the test could block CLI startup earlier.
        wait(ready.exists, timeout=15)
        os.kill(process.pid, signal.SIGSTOP)
        stopped = True
        assert device.invoke("device", "revoke", "--yes", success=False)[0] == 0
        ready.unlink()
        os.kill(process.pid, signal.SIGCONT)
        stopped = False
        output, _ = process.communicate(timeout=25)
        assert process.returncode == 4
        assert json.loads(output)["error"]["code"] in {"not_paired", "revoked"}
        assert device.call("status")["device_access"] == "revoked"
        assert native_queue_ids(scenario, native) == [item] and queue_update_count(scenario) == count
        listing = device.call("operation", "list")
        assert listing["pending_commands"] == [] and retained_request_ids(device) == []
    finally:
        ready.unlink(missing_ok=True)
        if stopped:
            os.kill(process.pid, signal.SIGCONT)
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_native_sigkill_after_remote_revoke_resumes_pending(revocation_queue):
    """A kill after Access deletion leaves pending state and retry completes cleanup."""
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    barrier=device.directory / "after-delete"
    env=device.env(WHALEREIN_TEST_DELETE_CONFIRMED_BARRIER=str(barrier))
    process=subprocess.Popen(device.args("--yes", 'device', 'revoke'),cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        wait(barrier.exists,timeout=20)
        process.kill()
        process.communicate(timeout=5)
        listing=device.call("operation", "list")
        assert revocation_marker(device).startswith("pending:")
        assert listing["pending_commands"][0]["request_id"] == identity
        code, result=device.invoke("device", "revoke", "--yes", success=False)
        assert code != 0 and result[-1]["error"]["code"] == "revoked"
        assert device.call("operation", "list")["pending_commands"] == []
        assert not revocation_marker(device).startswith("pending:")
        assert retained_request_ids(device) == [identity]
        assert not (device.data_dir / "cache.sqlite3").exists()
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_native_service_denial_sigkill_retains_local_trust(revocation_queue):
    """A killed observer retains local trust; service denial never cleans up."""
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    import urllib.request
    request=urllib.request.Request("http://127.0.0.1:18080/v1/devices/" + device.identity["device_id"], method="DELETE", headers={"Authorization":"Bearer " + scenario.admin})
    with urllib.request.urlopen(request, timeout=5) as response:
        assert response.status in (200, 204)
    barrier=device.directory / "observed-revoke"
    env=device.env(WHALEREIN_TEST_OBSERVED_REVOKED_BARRIER=str(barrier))
    process=subprocess.Popen(device.args("session", "list", "--host", scenario.host),cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        wait(barrier.exists,timeout=20)
        process.kill()
        process.communicate(timeout=5)
        pending=device.call("operation", "list")
        assert revocation_marker(device).startswith("pending:")
        assert pending["pending_commands"][0]["request_id"] == identity
        code,result=device.invoke("session", "list", "--host", scenario.host, success=False)
        assert code != 0 and result[-1]["error"]["code"] == "revoked"
        # Service admission is lost, but no Host confirmed a revocation for
        # this enrollment: every local artifact survives.
        assert device.call("status")["device_access"] == "revocation_pending"
        assert (device.data_dir / "regional.json").exists()
        assert (device.data_dir / "cache.sqlite3").is_file()
        assert device.has_secret("device-token")
        assert device.has_secret("cache-key")
        # An observed denial leaves the opaque identity in the original
        # cache. It does not run the explicit revocation snapshot.
        still_pending, = device.call("operation", "list")["pending_commands"]
        assert still_pending["request_id"] == identity
        assert retained_request_ids(device) == []
        # Only the explicit local forget retires the retained profile.
        forgotten = device.call("device", "forget", "--local-only", "--yes")
        assert forgotten["identity_forgotten"] is True
        assert not (device.data_dir / "regional.json").exists()
        assert not (device.data_dir / "cache.sqlite3").exists()
        assert not device.has_secret("device-token")
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


def test_native_concurrent_revokers_share_intent_if_second_is_killed(revocation_queue):
    """A successful revoker still cleans when a concurrent revoker is killed before DELETE."""
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    path=device.data_dir
    after=device.directory / "after-delete-a"
    before=device.directory / "before-delete-b"
    args=device.args("--yes", 'device', 'revoke')
    common=device.env()
    first=subprocess.Popen(args,cwd=ROOT,env={**common,"WHALEREIN_TEST_DELETE_CONFIRMED_BARRIER":str(after)},stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    second=None
    try:
        wait(after.exists,timeout=20)
        second=subprocess.Popen(args,cwd=ROOT,env={**common,"WHALEREIN_TEST_BEFORE_DELETE_BARRIER":str(before)},stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        wait(before.exists,timeout=20)
        second.kill()
        second.communicate(timeout=5)
        after.unlink()
        first.communicate(timeout=25)
        assert first.returncode == 0
        assert device.call("operation", "list")["pending_commands"] == []
        assert retained_request_ids(device) == [identity]
        assert not (path / "cache.sqlite3").exists()
    finally:
        for process in (first,second):
            if process is not None and process.poll() is None:
                process.kill()
                process.communicate(timeout=5)


def test_native_explicit_revoke_supersedes_observed_service_denial(revocation_queue):
    """An explicit revoke cleans even after service admission was already denied."""
    import urllib.request
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    request=urllib.request.Request("http://127.0.0.1:18080/v1/devices/"+device.identity["device_id"],method="DELETE",headers={"Authorization":"Bearer "+scenario.admin})
    with urllib.request.urlopen(request,timeout=5) as response:
        assert response.status in (200,204)
    path=device.data_dir
    barrier=device.directory / "observer-held"
    env=device.env(WHALEREIN_TEST_OBSERVED_REVOKED_BARRIER=str(barrier))
    observer=subprocess.Popen(device.args("session", "list", "--host", scenario.host),cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        wait(barrier.exists,timeout=20)
        before=revocation_marker(device)
        assert before.startswith("pending:")
        code,result=device.invoke("device", "revoke", "--yes", success=False)
        # The explicit revoke supersedes the observation and completes the local
        # cleanup; the already-rejected token is reported as revoked.
        assert code != 0 and result[-1]["error"]["code"] == "revoked"
        assert revocation_marker(device).startswith("confirmed:")
        assert not (path / "cache.sqlite3").exists()
        assert not (path / "regional.json").exists()
        assert not device.has_secret("device-token")
        barrier.unlink()
        observer.communicate(timeout=25)
        assert observer.returncode != 0
        assert retained_request_ids(device) == [identity]
    finally:
        if observer.poll() is None:
            observer.kill()
            observer.communicate(timeout=5)


def test_native_snapshot_inode_replacement_is_reported_and_not_deleted(revocation_queue):
    """Replacing the cache after its snapshot is detected without deleting the replacement."""
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    path=device.data_dir
    barrier=device.directory / "snapshot-before-unlink"
    env=device.env(WHALEREIN_TEST_SNAPSHOT_BEFORE_UNLINK=str(barrier))
    process=subprocess.Popen(device.args("--yes", 'device', 'revoke'),cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        wait(barrier.exists,timeout=20)
        (path / "cache.sqlite3").rename(path / "displaced-cache")
        (path / "cache.sqlite3").write_bytes(b"synthetic replacement")
        barrier.unlink()
        process.communicate(timeout=25)
        assert process.returncode != 0
        assert (path / "cache.sqlite3").read_bytes() == b"synthetic replacement"
        assert device.call("operation", "list")["pending_commands"] == []
        assert retained_request_ids(device) == [identity]
        assert revocation_marker(device).split(":")[-1] in {"check", "waiting", "lost", "conflict"} or (device.data_dir / "revocation-retention-warning").exists()
        assert revocation_marker(device).endswith(":conflict")
        assert (path / "cache.sqlite3").read_bytes() == b"synthetic replacement"
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)


@pytest.mark.parametrize("completion", [
    pytest.param("commit", marks=pytest.mark.description("A transient cache writer commits and the revoked identity is retained.")),
    pytest.param("rollback", marks=pytest.mark.description("A transient cache writer rolls back and the revoked identity is retained.")),
])
def test_native_transient_cache_writer_retains_identity(revocation_queue, completion):
    """A revoked profile waits for a transient writer after clearing credentials."""
    import sys
    scenario, device, session, native, item = revocation_queue
    identity = remove_without_receipt(scenario, device, session, native, item)["request_id"]
    path=device.data_dir
    script="""import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
action=sys.stdin.readline().strip()
c.commit() if action=='commit' else c.rollback()
c.close()
"""
    writer=subprocess.Popen([sys.executable,"-u","-c",script,str(path / "cache.sqlite3")],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    revoker=None
    try:
        assert writer.stdout.readline().strip() == "ready"
        env=device.env()
        revoker=subprocess.Popen(device.args("--yes", 'device', 'revoke'),cwd=ROOT,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        wait(
            lambda: revocation_marker(device).endswith(":waiting")
            and not device.has_secret("device-token")
            and not device.has_secret("cache-key"),
            timeout=15,
        )
        assert revoker.poll() is None and (path / "cache.sqlite3").exists()
        writer.stdin.write(completion+"\n");writer.stdin.flush()
        writer.communicate(timeout=5)
        assert writer.returncode == 0
        output,_=revoker.communicate(timeout=20)
        result=json.loads(output)
        assert revoker.returncode == 0 and result["data"]["revoked_retention_unverified"] is False
        assert retained_request_ids(device) == [identity]
    finally:
        for process in (revoker,writer):
            if process is not None and process.poll() is None:
                process.kill();process.communicate(timeout=5)


def test_native_revocation_after_host_directory_read_fences_control(revocation_queue):
    """A directory read cannot authorize a later control after the grant is revoked."""
    scenario, device, session, native, item = revocation_queue
    assert any(host["host_id"] == scenario.host for host in device.hosts())
    device.revoke()
    assert device.cli_access_denied()
    assert not (device.data_dir / "cache.sqlite3").exists()
    count = queue_update_count(scenario)
    code, values = device.invoke(
        "session", "queue", "remove", session, "--host", scenario.host, "--item", item, success=False,
    )
    assert code != 0
    assert values[-1]["error"]["code"] in {"revoked", "not_paired", "host_not_selected", "not_found"}
    assert native_queue_ids(scenario, native) == [item] and queue_update_count(scenario) == count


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
