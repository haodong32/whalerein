"""Native integration assertions driven by pytest in the same container."""

import os
import re
import subprocess

import pytest
from environment import BROKER_PASSWORD, INTERNAL_TOKEN, ROOT

pytestmark = pytest.mark.transport


@pytest.mark.parametrize(
    "case",
    [
        pytest.param(
            "routes",
            marks=pytest.mark.description(
                "When the Go MQTT adapter and a host connect through the Mosquitto line, requests, results, events, presence and transient replies reach their intended handlers."
            ),
        ),
        pytest.param(
            "identity",
            marks=pytest.mark.description(
                "When the CLI exchanges large encrypted snapshots and live events, revocation denies the old token and removes grants and peers; re-pairing after revocation or config loss retains key identity with one active grant and peer."
            ),
        ),
        pytest.param(
            "node",
            marks=pytest.mark.description(
                "When the Access MQTT adapter publishes a two MiB result, one packet-sized reference is delivered after the complete body is staged and the connection stays open."
            ),
        ),
        pytest.param(
            "boundaries",
            marks=pytest.mark.description(
                "Results immediately below, exactly at, and one encoded byte above the negotiated packet boundary are delivered as one inline PUBLISH or as one packet-sized reference, and the longer topic and encoded Host ID move that boundary by their exact combined length."
            ),
        ),
    ],
)
def test_native_transport(case, broker):
    """Passes the selected real-broker transport regression without skipped assertions."""
    settings = {
        **os.environ,
        "WHALEREIN_TEST_MQTT_URL": broker,
        "WHALEREIN_BROKER_MQTT_URL": broker,
        "WHALEREIN_TEST_ACCESS_PASSWORD": BROKER_PASSWORD,
        "WHALEREIN_TEST_HOST_PASSWORD": "host-pass",
        "WHALEREIN_TEST_INTERNAL_PORT": "18081",
        "WHALEREIN_TEST_BROKER_PASSWORD": BROKER_PASSWORD,
        "WHALEREIN_TEST_INTERNAL_TOKEN": INTERNAL_TOKEN,
    }
    commands = {
        "routes": [
            "/workspace/.verification/bin/broker-tests",
            "-test.run=^TestMQTTIntegrationRoutesRequestsResultsEventsAndPresenceThroughMosquitto$",
            "-test.v",
        ],
        "identity": [
            "/workspace/.verification/bin/server-tests",
            "-test.run=^TestIdentityAndEncryptedTransportAgainstIsolatedStack$",
            "-test.v",
        ],
        "node": [
            "/workspace/.verification/bin/broker-tests",
            "-test.run=^TestRelayTransportThroughMosquitto$/^large$",
            "-test.v",
        ],
        "boundaries": [
            "/workspace/.verification/bin/broker-tests",
            "-test.run=^TestRelayTransportThroughMosquitto$/^boundaries$",
            "-test.v",
        ],
    }
    directory = ROOT / (
        "services/access/cmd/server"
        if case == "identity"
        else "services/access/internal/broker"
    )
    result = subprocess.run(
        commands[case],
        cwd=directory,
        env=settings,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    exit_code = result.returncode
    locations = sorted(set(re.findall(r"[A-Za-z_]+_test.go:\d+", result.stdout)))
    # Native payloads remain private; only explicitly typed count/code diagnostics
    # can supplement the source locations in a failing assertion.
    safe = re.search(r"large live delivery failed: exit=(?:<nil>|exit status [0-9]+) bytes=[0-9]+ code=[a-z_]*", result.stdout)
    hint = "; " + safe.group(0) if safe else ""
    assert exit_code == 0 and "PASS" in result.stdout and "no tests to run" not in result.stdout, (
        f"Native {case} integration failed at " + ", ".join(locations) + hint
    )
    if "SKIP" in result.stdout:
        raise AssertionError("Required native integration was skipped")
