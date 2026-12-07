"""Global device revoke interleaved with a secondary Host pairing."""

import json
import subprocess
import threading
import urllib.request
from contextlib import closing

import pytest

from environment import ROOT
from journey_helpers import PairingInterruption
from native_creation_helpers import second_native_host

pytestmark = pytest.mark.chain


def test_secondary_finish_cannot_reactivate_after_global_revoke(rust_scenario):
    """An earlier pending FINISH cannot grant access to a globally revoked device."""
    scenario = rust_scenario
    entered, release, armed = threading.Event(), threading.Event(), threading.Event()

    def hold_finish(_method, path, body, _headers):
        if armed.is_set() and path == "/v1/pairing/claims" and json.loads(body).get("phase") == "PAIRING_PHASE_FINISH":
            entered.set()
            if not release.wait(30):
                raise OSError("Fixture FINISH gate timed out")

    with (
        closing(PairingInterruption(observe_request=hold_finish)) as fault,
        second_native_host(scenario, "finish-after-global-revoke") as other,
    ):
        device = scenario.pair(invitation=fault.route(scenario.create_invitation()["pairingUri"]))
        device_id = device.identity["device_id"]
        active = f"SELECT count(*) FROM grants WHERE device_id='{device_id}' AND revoked_at IS NULL"
        assert scenario.sql(active) == "1"
        invite = fault.route(other.create_invitation()["pairingUri"])
        armed.set()
        process = subprocess.Popen(
            device.args("host", "connect", "--invite-stdin", "--yes"),
            cwd=ROOT, env=device.env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True,
        )
        try:
            process.stdin.write(invite)
            process.stdin.close()
            process.stdin = None
            assert entered.wait(20)
            with scenario.fixture_bearer(device) as token:
                request = urllib.request.Request(
                    f"http://127.0.0.1:18080/v1/devices/{device_id}",
                    headers={"Authorization": "Bearer " + token}, method="DELETE",
                )
                with urllib.request.urlopen(request, timeout=10) as response:
                    assert response.status in (200, 204)
            assert scenario.sql(active) == "0"
            release.set()
            process.communicate(timeout=30)
            assert scenario.sql(active) == "0"
            assert process.returncode != 0
            assert not other.active_grant(device_id)
        finally:
            release.set()
            if process.poll() is None:
                process.kill()
                process.communicate(timeout=5)
