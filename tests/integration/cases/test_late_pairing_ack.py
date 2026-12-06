"""A late Host COMMIT acknowledgement survives Access cleanup."""

import json
import signal
import sqlite3
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from environment import ROOT, wait
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_late_pairing_ack_recovers_after_cleanup_without_client_retry(rust_scenario):
    """Access stores a late Rust Host COMMIT and recovers it after transient pairing cleanup."""
    scenario = rust_scenario
    ack_pending = threading.Event()
    address = {}

    def observe_status(path, status, payload):
        if path != "/v1/pairing/claims" or status != 200 or "held_at" not in address:
            return
        reply = json.loads(payload)
        if (
            reply.get("hostId") == address["host"]
            and reply.get("status") == "PAIRING_CLAIM_STATUS_APPROVED_PENDING_COMMIT"
            and time.monotonic() - address["held_at"] >= 1.5
        ):
            proxy.drop_at = "status"
            ack_pending.set()

    with closing(PairingInterruption(observe_response=observe_status)) as proxy:
        uri = scenario.create_invitation()["pairingUri"]
        device = scenario.pair(invitation=proxy.route(uri))
        _recover_late_commit(scenario, device, proxy, address, ack_pending)


def _recover_late_commit(scenario, device, proxy, address, ack_pending):
    scenario.access.close()
    config = scenario.config.read_text()
    assert "\npairing:\n" not in config
    scenario.config.write_text(config + "\npairing:\n  claim_timeout: 2s\n")
    scenario.start_access()

    with second_native_host(scenario, "late-pairing-secondary") as other:
        address["host"] = other.host
        invite = proxy.route(other.create_invitation()["pairingUri"])
        other.owner("set_pair_commit_reply_hold", enabled=True)
        def commit_state():
            with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as access:
                return access.execute(
                    "SELECT r.status, o.host_confirmed, o.host_confirmation_verified, r.error_code "
                    "FROM pairing_outcomes o JOIN requests r ON r.request_id = o.commit_request_id "
                    "WHERE o.host_id = ?", (other.host,),
                ).fetchone()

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
                    address["held_at"] = time.monotonic()
                    initial = commit_state()
                    assert initial is not None
                    assert initial[0] in {"received", "host_accepted"}
                    # The approval response proves Access left its transient
                    # wait without a commit acknowledgement. Cut off further
                    # status requests before releasing the original result.
                    assert ack_pending.wait(timeout=15)
                    assert process.poll() is None
                    process.send_signal(signal.SIGTERM)
                    assert pairing.result(timeout=10) != 0
                finally:
                    if process.poll() is None:
                        process.kill()
            output, stderr = process.communicate(timeout=5)
            leaked = invite in output or invite in stderr
            assert not leaked
            operation_id, pending_host = device.call("operation", "list")["pending_pairing"]
            assert operation_id and pending_host == other.host
            before = commit_state()
            assert before is not None
            assert not before[1] and not before[2]
            # Report only coarse protocol facts, never the pairing body or proof.
            assert before[3] != 1  # invalid_argument
            assert before[3] != 2  # unauthorized
            assert before[3] != 3  # forbidden
            assert before[3] != 6  # expired
            assert before[3] != 8  # protocol_version_incompatible
            assert before[3] != 15  # revocations_pending
            assert before[3] != 17  # internal
            assert before[3] != 20  # pairing_fenced
            assert before[3] != 21  # pairing_committed_unavailable
            assert before[0] != "rejected"
            assert before[0] != "failed"
            assert before[0] != "unknown"
            assert before[0] != "host_offline"
            assert before[0] in {"received", "host_accepted"}
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=5)
            other.owner("set_pair_commit_reply_hold", enabled=False)

        wait(lambda: commit_state()[0] in {"succeeded", "rejected", "failed", "expired"},
             timeout=20, process=scenario.access)
        status, confirmed, verified, error = commit_state()
        assert status != "expired"
        assert status != "rejected", f"The late COMMIT was rejected with code {error}"
        assert status == "succeeded"
        assert confirmed == 1
        assert verified == 1
        with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as access:
            with access:
                access.execute("DELETE FROM pairing_operations WHERE host_id = ?", (other.host,))
                access.execute("DELETE FROM pairing_tokens WHERE host_id = ?", (other.host,))
                access.execute(
                    "UPDATE requests SET request_body = X'', result_body = X'' "
                    "WHERE host_id = ? AND request_id LIKE 'pair-commit-%'", (other.host,),
                )
        proxy.drop_at = None
        recovered = device.call("operation", "recover", operation_id)
        assert recovered["operation_id"] == operation_id
        assert recovered["connection"]["host_id"] == other.host
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert device.call("operation", "list")["pending_pairing"] is None
