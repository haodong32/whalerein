"""ACC-02 verifies the hybrid Host proof contract and its acceptance window."""

import subprocess

import pytest

from environment import ROOT

pytestmark = pytest.mark.protocol


@pytest.mark.description(
    "Go verifies the Rust hybrid signature vector and enforces the Host proof clock window."
)
def test_hybrid_host_signer_matches_the_shared_vectors():
    for package, selector in (
        ("./services/access/pkg/identity", "TestPQV1ProofVector"),
        ("./services/access/internal/auth", "TestHostAuthClockWindowBoundariesAreInclusive"),
    ):
        result = subprocess.run(
            ["go", "test", package, "-run", selector],
            cwd=ROOT,
            capture_output=True,
            timeout=120,
            check=False,
        )
        assert result.returncode == 0, f"Host proof procedure failed: {selector}"
