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


def _device_credential(scenario):
    """Seed one standalone Device credential in the case database."""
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
    return device_id, token


def _run_peer(scenario, mode, *arguments):
    settings = {
        **os.environ,
        "WHALEREIN_TEST_WS_URL": scenario.ws_url,
        "WHALEREIN_TEST_HOST_CREDENTIAL": scenario.env.get(
            "WHALEREIN_HOST_PROVISIONING_TOKEN", ""
        ),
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
    device_id, token = _device_credential(access_scenario)
    result = _run_peer(access_scenario, "roundtrip", device_id, token, HOST_ID)
    assert result.returncode == 0 and "ws-roundtrip-ok" in result.stdout, (
        "roundtrip failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "Channel authorization matches the documented matrix: a Device cannot subscribe or publish another principal's lane or publish its own event lane, and a Host cannot publish query/reply/notice lanes; every refusal is the forbidden status and the connection stays usable."
)
def test_transport_refuses_foreign_channels(access_scenario):
    access_scenario.start_access()
    device_id, token = _device_credential(access_scenario)
    result = _run_peer(access_scenario, "deny", device_id, token, HOST_ID)
    assert result.returncode == 0 and "ws-deny-ok" in result.stdout, (
        "foreign channel denial failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "An unknown Device credential is rejected with HTTP 401 before the WebSocket upgrade."
)
def test_transport_rejects_unknown_credentials(access_scenario):
    access_scenario.start_access()
    device_id, _ = _device_credential(access_scenario)
    result = _run_peer(access_scenario, "bad-token", device_id, "not-a-credential")
    assert result.returncode == 0 and "ws-reject-ok" in result.stdout, (
        "credential rejection failed: " + (result.stderr or result.stdout)[-400:]
    )


@pytest.mark.description(
    "The WebSocket listener completes a real TLS handshake with the case CA and the same round trip succeeds over wss."
)
def test_transport_tls_roundtrip(access_scenario, tmp_path):
    from tls_environment import certificate

    material = certificate("server")
    access_scenario.configure_tls(material["cert"], material["key"], material["ca"])
    access_scenario.start_access()
    device_id, token = _device_credential(access_scenario)
    result = _run_peer(access_scenario, "roundtrip", device_id, token, HOST_ID)
    assert result.returncode == 0 and "ws-roundtrip-ok" in result.stdout, (
        "TLS roundtrip failed: " + (result.stderr or result.stdout)[-400:]
    )
