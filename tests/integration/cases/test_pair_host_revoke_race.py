"""A delayed Host revocation is scoped to its original grant generation."""

import json
import sqlite3
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from environment import wait
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.parametrize("timing", [
    pytest.param("before-commit", marks=pytest.mark.description("An earlier signed revocation cannot fence re-pairing in progress.")),
    pytest.param("after-commit", marks=pytest.mark.description("An earlier signed revocation cannot revoke a replacement grant.")),
])
def test_delayed_grant_revocation_cannot_fence_repair(timing, rust_scenario):
    """A signed revocation applies to exactly the original Host grant generation."""
    scenario = rust_scenario
    entered, release, armed = threading.Event(), threading.Event(), threading.Event()

    def hold_status(_method, path, body, _headers):
        if armed.is_set() and path == "/v1/pairing/claims" and json.loads(body).get("phase") == "PAIRING_PHASE_STATUS":
            entered.set()
            if not release.wait(30):
                raise OSError("Fixture STATUS gate timed out")

    with (
        closing(PairingInterruption(observe_request=hold_status)) as fault,
        second_native_host(scenario, "delayed-grant-revoke") as other,
    ):
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        other.pair_device(device, fault.route(other.create_invitation()["pairingUri"]))
        device_id = device.identity["device_id"]
        old_grant = other.active_grant(device_id)
        assert old_grant
        active = f"SELECT count(*) FROM grants WHERE device_id='{device_id}' AND revoked_at IS NULL"
        generation = f"SELECT grant_generation FROM grants WHERE host_id='{other.host}' AND device_id='{device_id}'"
        previous = int(scenario.sql(generation))
        assert scenario.sql(active) == "2"
        other.revoke_from_host(device)
        wait(lambda: scenario.sql(active) == "1", timeout=20)

        def outbox_drained():
            with closing(sqlite3.connect(other.hub_database)) as state:
                return state.execute(
                    "SELECT 1 FROM owner_revocations WHERE grant_id=?", (old_grant,),
                ).fetchone() is None

        wait(outbox_drained, timeout=20, process=other.plugin)

        def replay_original():
            with closing(sqlite3.connect(other.hub_database)) as state, state:
                # Restore the original outbox entry. The Host signs and sends
                # the replay through its normal Access revocation worker.
                changed = state.execute(
                    "INSERT INTO owner_revocations(authority,device_id,grant_id,generation) "
                    "SELECT authority,device_id,grant_id,? FROM grants "
                    "WHERE grant_id=? AND revoked_at IS NOT NULL",
                    (previous, old_grant),
                )
                assert changed.rowcount == 1

            wait(outbox_drained, timeout=20, process=other.plugin)

        invite = fault.route(other.create_invitation()["pairingUri"])
        armed.set()
        with ThreadPoolExecutor(max_workers=1) as executor:
            pairing = executor.submit(device.pair, invite)
            try:
                other.approve_pending_pairing(pairing)
                assert entered.wait(20)
                if timing == "before-commit":
                    replay_original()
                    assert scenario.sql(active) == "1"
            finally:
                release.set()
            assert pairing.result(timeout=25)["host_id"] == other.host

        replacement = other.active_grant(device_id)
        assert replacement and replacement != old_grant
        assert int(scenario.sql(generation)) > previous
        if timing == "after-commit":
            replay_original()
        assert scenario.sql(active) == "2"
        assert other.active_grant(device_id) == replacement
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        other.revoke_from_host(device)
        wait(lambda: scenario.sql(active) == "1", timeout=20)
        assert scenario.host in {row["host_id"] for row in device.hosts()}
