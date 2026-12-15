"""Epoch-6 relay object verification on the Rust Host request path.

The Go transport adapter and its packet-budget cases were removed with the WebSocket
transport; the surviving relay guarantees are host-side object verification and
the relay epoch guard, which run against the native identity transport.
"""

import re
import subprocess

import pytest
from environment import ROOT

pytestmark = pytest.mark.transport

HOST_CASES = {
    "AC-05.legacy": "legacy",
    "AC-02.corrupt": "corrupt",
    "AC-02.truncated": "truncated",
}


@pytest.mark.parametrize(
    "case",
    [
        pytest.param(
            "AC-02.corrupt",
            id="AC-02.corrupt",
            marks=pytest.mark.description(
                "When a fetched object's bytes do not match the reference digest, the Rust Host router rejects it with invalid_argument and a digest mismatch before business handling."
            ),
        ),
        pytest.param(
            "AC-02.truncated",
            id="AC-02.truncated",
            marks=pytest.mark.description(
                "When a fetched object is shorter than the declared reference length, the Rust Host router rejects it with invalid_argument and a length mismatch before business handling."
            ),
        ),
        pytest.param(
            "AC-05.legacy",
            id="AC-05.legacy",
            marks=pytest.mark.description(
                "When the Host router receives a request from a retired relay epoch, it rejects the request before business handling."
            ),
        ),
    ],
)
def test_relay_transport(case, tmp_path):
    """Run the native Host fixture for the named relay verification case."""
    result = subprocess.run(
        [
            str(ROOT / "target/debug/examples/identity_transport"),
            HOST_CASES[case],
        ],
        cwd=ROOT,
        env={"WHALEREIN_TEST_STATE_DIR": str(tmp_path)},
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    locations = sorted(
        set(re.findall(r"[A-Za-z_]+\.(?:go|rs):\d+", result.stdout + result.stderr))
    )
    assert result.returncode == 0, (
        f"Native relay {case} failed at {', '.join(locations)}"
    )
