"""Epoch-6 relay cases on the Go broker adapter and Rust Host request path."""

import os
import re
import subprocess

import pytest
from environment import BROKER_PASSWORD, ROOT

pytestmark = pytest.mark.transport

HOST_CASES = {
    "AC-05.legacy": "legacy",
    "AC-02.corrupt": "corrupt",
    "AC-02.truncated": "truncated",
}


@pytest.mark.parametrize(
    "case,subcase",
    [
        pytest.param(
            "receiver-budget",
            "AC-01.receiver-budget",
            id="AC-01.receiver-budget",
            marks=pytest.mark.description(
                "When a receiver advertises a smaller packet budget, the same complete message stays inline below that budget and becomes one packet-sized reference above it."
            ),
        ),
        pytest.param(
            "second-hop-reference",
            "AC-01.second-hop-reference",
            id="AC-01.second-hop-reference",
            marks=pytest.mark.description(
                "When the first hop carries one complete inline envelope and the next hop advertises a smaller budget, the second hop publishes a reference only after the exact object is readable and the message identity survives."
            ),
        ),
        pytest.param(
            "receiver-budget",
            "AC-15.asymmetric-hop-budgets",
            id="AC-15.asymmetric-hop-budgets",
            marks=pytest.mark.description(
                "When two hops advertise different packet budgets, each hop uses the smallest authenticated value and a smaller second hop forces a reference without raising the first hop."
            ),
        ),
        pytest.param(
            "reference-limit",
            "AC-01.reference-limit",
            id="AC-01.reference-limit",
            marks=pytest.mark.description(
                "When even a reference packet would exceed the hop limit, publication fails with the stable payload_too_large error before any PUBLISH and without reserving an object."
            ),
        ),
        pytest.param(
            "oversize",
            "AC-05.oversize",
            id="AC-05.oversize",
            marks=pytest.mark.description(
                "When a complete message exceeds the envelope bound, the sender fails explicitly with payload_too_large, publishes nothing and never falls back to fragments."
            ),
        ),
        pytest.param(
            "legacy",
            "AC-05.legacy",
            id="AC-05.legacy",
            marks=pytest.mark.description(
                "When the Host router receives a request from a retired relay epoch, it rejects the request before business handling, while a request on the current epoch receives its normal reply."
            ),
        ),
        pytest.param(
            "matched-no-fragments",
            "AC-05.matched",
            id="AC-05.matched",
            marks=pytest.mark.description(
                "When a matching epoch-6 release publishes six small results at the negotiated budget, every body arrives intact, the publisher does not reconnect, and no fragment, receipt or acknowledgement packet appears."
            ),
        ),
        pytest.param(
            "matched-no-fragments",
            "AC-05.no-fragments",
            id="AC-05.no-fragments",
            marks=pytest.mark.description(
                "When a matching epoch-6 release publishes complete packets, the capture contains no WRMQTT2 prefix, no receipt topic and no device acknowledgement topic."
            ),
        ),
        pytest.param(
            "bulk-fairness",
            "AC-05.bulk-fairness",
            id="AC-05.bulk-fairness",
            marks=pytest.mark.description(
                "When a bulk reference publication waits for its object to become readable, a small inline flow on another topic is still published within the same connection."
            ),
        ),
        pytest.param(
            "live-class",
            "AC-15.live-topic-class",
            id="AC-15.live-topic-class",
            marks=pytest.mark.description(
                "When a Host publishes a preview, it arrives only on the QoS 0 live topic, the control event topic carries no preview, and the same complete envelope on the control path stays QoS 1."
            ),
        ),
        pytest.param(
            "live-inline-and-drop",
            "AC-15.live-inline-and-drop",
            id="AC-15.live-inline-and-drop",
            marks=pytest.mark.description(
                "When a preview would exceed the packet budget or the connection is already closed, the relay drops it without staging; an open connection still delivers its control event at QoS 1."
            ),
        ),
        pytest.param(
            "fetch-verification",
            "AC-02.corrupt",
            id="AC-02.corrupt",
            marks=pytest.mark.description(
                "When a fetched object's bytes do not match the reference digest, the Rust Host router rejects it with invalid_argument and a digest mismatch before business handling."
            ),
        ),
        pytest.param(
            "fetch-verification",
            "AC-02.truncated",
            id="AC-02.truncated",
            marks=pytest.mark.description(
                "When a fetched object is shorter than the declared reference length, the Rust Host router rejects it with invalid_argument and a length mismatch before business handling."
            ),
        ),
    ],
)
def test_relay_transport(case, subcase, request, tmp_path):
    """Runs the native fixture with the named relay case's assertions."""
    if subcase in HOST_CASES:
        run_native(
            [str(ROOT / "target/debug/examples/identity_transport"), HOST_CASES[subcase]],
            {"WHALEREIN_TEST_STATE_DIR": str(tmp_path)},
            subcase,
        )
        if subcase != "AC-05.legacy":
            return
        case = "legacy-wire"

    output = run_native(
        [
            "/workspace/.verification/bin/broker-tests",
            f"-test.run=^TestRelayTransportThroughMosquitto$/^{re.escape(case)}$",
            "-test.v",
        ],
        {
            "WHALEREIN_TEST_MQTT_URL": request.getfixturevalue("broker"),
            "WHALEREIN_TEST_ACCESS_PASSWORD": BROKER_PASSWORD,
        },
        subcase,
    )
    assert f"--- PASS: TestRelayTransportThroughMosquitto/{case}" in output


def run_native(command, settings, subcase):
    result = subprocess.run(
        command,
        cwd=ROOT,
        env={**os.environ, **settings},
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    locations = sorted(
        set(re.findall(r"[A-Za-z_]+\.(?:go|rs):\d+", result.stdout + result.stderr))
    )
    assert result.returncode == 0, f"Native relay {subcase} failed at {', '.join(locations)}"
    return result.stdout


# relay/AC-05.quota has no asserted case: the broker's configured inbound
# Receive Maximum is not exposed to this fixture.
