"""Source placement and routing helpers for native creation journeys."""

import json
import sqlite3
from contextlib import closing, contextmanager

from native_app_server import app_server
from rust_environment import RustScenario


@contextmanager
def second_native_host(scenario, name, **source_options):
    """Start an independent source and Host on the case's Access and broker."""
    directory = scenario.directory / name
    with app_server(directory / "source", **source_options) as (start, _, request, model, runtime):
        with closing(RustScenario(directory, start, runtime, request, model)) as other:
            other.env["WHALEREIN_HOST_PROVISIONING_TOKEN"] = scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"]
            if hasattr(scenario, "tls_url"):
                other.tls_url, other.tls_ca = scenario.tls_url, scenario.tls_ca
            other.start_source()
            other.start_plugin()
            yield other


def native_workspace(scenario):
    # A real source list completes the workspace setup before the test creates sessions.
    scenario.native_sessions()
    path = scenario.directory / "source" / "creation-probe"
    return json.loads(path.read_text(encoding="utf-8"))


def native_creation_facts(scenario):
    path = scenario.directory / "source" / "creation-probe.facts"
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def public_session_ids(device, scenario):
    return {item["session_id"] for item in device.sessions(scenario.host)}


def native_session_ids(scenario):
    return {item["sessionId"] for item in scenario.native_sessions()}


def arm_creation_fault(scenario, kind):
    probe = scenario.directory / "source" / "creation-probe"
    probe.with_name("creation-probe.fault").write_text(kind, encoding="utf-8")
    return probe.with_name("creation-probe.fault-facts")


def arm_fork_probe(scenario, mode, **fields):
    control = scenario.directory / "source" / "fork-probe"
    control.with_suffix(".facts").unlink(missing_ok=True)
    control.write_text(json.dumps({"mode": mode, **fields}), encoding="utf-8")
    return control.with_suffix(".facts")


def shared_session_alias(primary, other, device, native_id):
    """Give two isolated inventories an identical alias to exercise ambiguous routing."""
    for source in (primary, other):
        created = source.request("session.create", preferred_session_id=native_id)
        assert created["session_id"] == native_id
        assert source.owner("refresh_inventory")["complete"]
    first, = device.sessions(primary.host)
    shared = first["session_id"]
    with closing(sqlite3.connect(other.hub_database.as_uri() + "?mode=rw", uri=True)) as state, state:
        # The real Host normally mints a separate public ID. Inject the
        # collision before either CLI caches the second inventory so that
        # both Hosts continue authorizing their own native occurrence.
        changed = state.execute("UPDATE sessions SET public_id=? WHERE native_id=?", (shared, native_id))
        assert changed.rowcount == 1
    assert native_session_ids(primary) == native_session_ids(other) == {native_id}
    assert public_session_ids(device, primary) == public_session_ids(device, other) == {shared}
    return shared
