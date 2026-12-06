"""A late Host COMMIT acknowledgement survives Access cleanup."""

import json
import sqlite3
import subprocess
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from environment import ROOT, wait
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_late_pairing_ack_recovers_after_cleanup_without_client_retry(rust_scenario, rust_paired_device):
    """Access stores a late Rust Host COMMIT and recovers it after transient pairing cleanup."""
    scenario, device = rust_scenario, rust_paired_device
    scenario.access.close()
    config = scenario.config.read_text()
    assert "\npairing:\n" not in config
    scenario.config.write_text(config + "\npairing:\n  claim_timeout: 2s\n")
    scenario.start_access()

    with second_native_host(scenario, "late-pairing-secondary") as other:
        invite = other.create_invitation()["pairingUri"]
        other.owner("set_pair_commit_reply_hold", enabled=True)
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
                    wait(lambda: other.owner("held_pair_commit_replies") > 0, timeout=20, process=other.plugin)
                    assert pairing.result(timeout=40) != 0
                finally:
                    if process.poll() is None:
                        process.kill()
            output, stderr = process.communicate(timeout=5)
            leaked = invite in output or invite in stderr
            assert not leaked
            assert json.loads(output)["error"]["code"] == "unavailable"
            operation_id, pending_host = device.call("operation", "list")["pending_pairing"]
            assert operation_id and pending_host == other.host
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=5)
            other.owner("set_pair_commit_reply_hold", enabled=False)

        with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as access:
            def commit_stored():
                row = access.execute(
                    "SELECT status FROM requests WHERE host_id = ? AND request_id LIKE 'pair-commit-%' "
                    "ORDER BY created_at DESC LIMIT 1", (other.host,),
                ).fetchone()
                return row == ("succeeded",)

            wait(commit_stored, timeout=20, process=scenario.access)
            with access:
                access.execute("DELETE FROM pairing_operations WHERE host_id = ?", (other.host,))
                access.execute("DELETE FROM pairing_tokens WHERE host_id = ?", (other.host,))
                access.execute(
                    "UPDATE requests SET request_body = X'', result_body = X'' "
                    "WHERE host_id = ? AND request_id LIKE 'pair-commit-%'", (other.host,),
                )
        recovered = device.call("operation", "recover", operation_id)
        assert recovered["operation_id"] == operation_id
        assert recovered["connection"]["host_id"] == other.host
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert device.call("operation", "list")["pending_pairing"] is None
