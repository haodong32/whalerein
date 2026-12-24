"""Access WebSocket data-plane assertions driven by the container harness.

The transport is terminated in-process by Access, so a case starts the Access
fixture, seeds one Device credential in its node-local database and drives the
documented frame contract from a Node peer. No external relay is started.
"""

import hashlib
import os
import subprocess
import uuid

import pytest
from environment import ROOT

pytestmark = pytest.mark.transport

PEER = ROOT / "tests/integration/drivers/transport/ws-peer.mjs"
HOST_ID = "host-fixture"


def _seed_credentials(scenario):
    """Seed one granted Device and the Host whitelist row for the raw peer.

    A Standalone Host must be enrolled and present its per-Host credential; the
    shared provisioning token no longer authenticates. The Node peer cannot sign
    the hybrid enrollment proof, so the fixture writes the same active Host row
    the enrollment endpoint writes, then the production gate runs unchanged.
    """
    host_credential = scenario.enroll_synthetic_host(HOST_ID)
    device_id = "device-" + uuid.uuid4().hex[:16]
    token = uuid.uuid4().hex + uuid.uuid4().hex
    digest = hashlib.sha256(token.encode()).hexdigest()
    # A standalone device authenticates through an active grant, so the case
    # seeds the device, its credential and one grant to the fixture host.
    scenario.sql_script(
        "INSERT INTO devices(device_id) VALUES ('%s'); "
        "INSERT INTO device_credentials(auth_hash,device_id) VALUES (x'%s', '%s'); "
        "INSERT INTO grants(host_id,device_id) VALUES ('%s','%s');"
        % (device_id, digest, device_id, HOST_ID, device_id)
    )
    return device_id, token, host_credential


def _run_peer(scenario, mode, *arguments, host_credential):
    settings = {
        **os.environ,
        "WHALEREIN_TEST_WS_URL": scenario.ws_url,
        "WHALEREIN_TEST_HOST_CREDENTIAL": host_credential,
    }
    if getattr(scenario, "ws_ca", None):
        settings["WHALEREIN_TEST_WS_CA"] = str(scenario.ws_ca)
    return subprocess.run(
        ["node", str(PEER), mode, *arguments],
        cwd=ROOT,
        env=settings,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )


@pytest.mark.description(
    "A granted Host publishes a sealed event to the Device event lane; the Device receives one acknowledged reliable delivery whose channel and body are preserved."
)
def test_transport_roundtrip_delivers_and_acknowledges(access_scenario):
    access_scenario.start_access()
    device_id, token, host_credential = _seed_credentials(access_scenario)
    result = _run_peer(
        access_scenario, "roundtrip", device_id, token, HOST_ID,
        host_credential=host_credential,
    )
    assert result.returncode == 0 and "ws-roundtrip-ok" in result.stdout, (
        "roundtrip failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "Channel authorization matches the documented matrix: a Device cannot subscribe or publish another principal's lane or publish its own event lane, and a Host cannot publish query/reply/notice lanes; every refusal is the forbidden status and the connection stays usable."
)
def test_transport_refuses_foreign_channels(access_scenario):
    access_scenario.start_access()
    device_id, token, host_credential = _seed_credentials(access_scenario)
    result = _run_peer(
        access_scenario, "deny", device_id, token, HOST_ID,
        host_credential=host_credential,
    )
    assert result.returncode == 0 and "ws-deny-ok" in result.stdout, (
        "foreign channel denial failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "An unknown Device credential is rejected with HTTP 401 before the WebSocket upgrade."
)
def test_transport_rejects_unknown_credentials(access_scenario):
    access_scenario.start_access()
    device_id, _, host_credential = _seed_credentials(access_scenario)
    result = _run_peer(
        access_scenario, "bad-token", device_id, "not-a-credential",
        host_credential=host_credential,
    )
    assert result.returncode == 0 and "ws-reject-ok" in result.stdout, (
        "credential rejection failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "A Host WebSocket bearer carrying the enrolled Host id with the wrong secret is rejected with HTTP 401 before the upgrade, while that same Host id with its enrolled credential still completes a handshake."
)
def test_transport_rejects_unknown_host_credentials(access_scenario):
    access_scenario.start_access()
    device_id, token, host_credential = _seed_credentials(access_scenario)
    rejected = _run_peer(
        access_scenario,
        "bad-host-token",
        HOST_ID,
        host_credential="not-the-enrolled-credential",
    )
    assert rejected.returncode == 0 and "ws-host-reject-ok" in rejected.stdout, (
        "wrong Host credential was not rejected: "
        + (rejected.stderr or rejected.stdout)[-400:]
    )
    # The same boundary admits the enrolled credential, so the refusal above is
    # about the secret and not an unknown Host id or a broken fixture.
    accepted = _run_peer(
        access_scenario, "probe", device_id, token, HOST_ID,
        host_credential=host_credential,
    )
    assert accepted.returncode == 0 and "ws-probe-ok" in accepted.stdout, (
        "enrolled Host credential was not accepted: "
        + (accepted.stderr or accepted.stdout)[-400:]
    )


@pytest.mark.description(
    "A Host revoked through the documented loopback admin route is rejected with HTTP 401 on a fresh WebSocket handshake even when it still presents its original enrolled credential."
)
def test_transport_rejects_revoked_host_credentials(access_scenario):
    access_scenario.start_access()
    _, _, host_credential = _seed_credentials(access_scenario)
    access_scenario.revoke_synthetic_host(HOST_ID)
    result = _run_peer(
        access_scenario, "bad-host-token", HOST_ID, host_credential=host_credential
    )
    assert result.returncode == 0 and "ws-host-reject-ok" in result.stdout, (
        "revoked Host credential was not rejected: "
        + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "The WebSocket listener completes a real TLS handshake with the case CA and the same round trip succeeds over wss."
)
def test_transport_tls_roundtrip(access_scenario, tmp_path):
    from tls_environment import certificate

    material = certificate("server")
    access_scenario.configure_tls(material["cert"], material["key"], material["ca"])
    access_scenario.start_access()
    device_id, token, host_credential = _seed_credentials(access_scenario)
    result = _run_peer(
        access_scenario, "roundtrip", device_id, token, HOST_ID,
        host_credential=host_credential,
    )
    assert result.returncode == 0 and "ws-roundtrip-ok" in result.stdout, (
        "TLS roundtrip failed: " + (result.stderr or result.stdout)[-400:]
    )
