"""Verify the loaded native fixture is built from the selected checkout."""

import json
from hashlib import sha256
from pathlib import Path

import pytest

from environment import ROOT

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_provenance
def test_native_bundle_loads_the_mounted_worktree_sources(rust_scenario):
    """The running App Server and Rust Host match the current checkout before any work runs."""
    scenario = rust_scenario
    identity = scenario.request("fixture.identity")
    assert identity["pid"] == scenario.source_process.child.pid
    lock = json.loads((ROOT / "tests/integration/native/package-lock.json").read_text())
    assert identity["dsh_version"] == lock["packages"]["node_modules/@deepseek-ai/dsh"]["version"]

    bundle = ROOT / "host/plugins/dsh-app-server"
    manifest = json.loads((bundle / "package.json").read_text())
    assert identity["server_version"] == manifest["version"]
    facts = scenario.directory / "source" / "app-server-provenance.jsonl"
    modules = [json.loads(row) for row in facts.read_text().splitlines()]
    assert {row["module"] for row in modules} >= {"index.js", "src/transport.js", "src/sessions.js"}
    for row in modules:
        assert row["pid"] == identity["pid"]
        assert row["digest"] == sha256((bundle / row["module"]).read_bytes()).hexdigest()

    host = Path(f"/proc/{scenario.plugin.child.pid}/exe")
    assert host.samefile(ROOT / "target/debug/examples/relay_host")
    assert scenario.native_sessions() == []
    assert scenario.model.calls == 0
