"""Session creation and fork pre-submission contracts and the child location."""

import concurrent.futures
import json
from hashlib import sha256

import pytest


pytestmark = pytest.mark.chain


@pytest.mark.description(
    "When a completed turn is forked, the CLI reports the child working directory without a second silent lookup."
)
def test_fork_reports_the_child_working_directory(rust_scenario, rust_paired_device):
    """A confirmed child exposes its native directory and retains the exact fork lineage."""
    scenario, device = rust_scenario, rust_paired_device
    work = scenario.directory / "fork-working-directory"
    work.mkdir()
    receipt = device.call("session", "create", "--host", scenario.host, "--cwd", str(work))["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    parent = receipt["session_id"]
    native_parent = scenario.only_native_session()
    device.send_confirmed(parent, "synthetic fork parent", delivery="start-if-idle")
    scenario.wait_for_assistant(native_parent)
    scenario.wait_for_idle(native_parent)

    result = device.call("session", "fork", parent)
    receipt = result["lifecycle_receipt"]
    assert receipt["operation"] == "fork" and receipt["parent_session_id"] == parent
    assert receipt["disposition"] == "READY"
    child = receipt["session_id"]
    assert child and child != parent
    assert result["working_directory"] == str(work)
    source = {row["sessionId"]: row for row in scenario.native_sessions()}
    native_child, = set(source) - {native_parent}
    assert source[native_child]["cwd"] == source[native_parent]["cwd"] == str(work)

    def public_child():
        return next(row for row in device.sessions(scenario.host) if row["session_id"] == child)

    listed = public_child()
    assert listed["parent_session_id"] == parent and listed["origin"] == "fork"
    assert listed["cwd"] == str(work)
    scenario.restart_source()
    retained = public_child()
    assert retained["parent_session_id"] == parent and retained["origin"] == "fork"
    assert retained["cwd"] == str(work)


@pytest.mark.description(
    "When a running source has no completed turn, session-fork reports a non-retryable FAILED lifecycle and creates no child."
)
def test_fork_without_a_completed_turn_is_a_proven_failure(rust_scenario, rust_paired_device, rust_session_id):
    """A running native parent with no committed turn cannot be forked."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic unfinished parent", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        before = {row["session_id"] for row in device.sessions(scenario.host)}
        code, values = device.invoke("session", "fork", session, success=False)
        assert code == 8
        receipt = values[-1]["data"]["lifecycle_receipt"]
        assert receipt["operation"] == "fork" and receipt["disposition"] == "FAILED"
        assert receipt["reason_code"] == "SOURCE_NO_COMPLETE_TURN"
        assert not receipt["retryable"] and not receipt["session_id"]
        assert {row["session_id"] for row in device.sessions(scenario.host)} == before
        assert scenario.only_native_session() == native and scenario.model.calls == 1
        assert scenario.request("session.state", session_id=native)["state"]["running"]
    finally:
        scenario.model.release.set()


@pytest.mark.description(
    "When two independently paired devices fork the same completed parent concurrently, each gets a distinct child and no fork is replayed."
)
@pytest.mark.source_operation_counter
def test_two_devices_fork_the_same_parent_concurrently(rust_scenario, rust_paired_device, rust_session_id):
    """Concurrent encrypted forks create independent children with the same native transcript."""
    scenario, first, session = rust_scenario, rust_paired_device, rust_session_id
    parent = scenario.only_native_session()
    second = scenario.pair(namespace="concurrent-fork-peer")
    assert first.identity["device_id"] != second.identity["device_id"]
    scenario.model.plan()
    first.send_confirmed(session, "synthetic concurrent fork parent", delivery="start-if-idle")
    scenario.wait_for_assistant(parent)
    scenario.wait_for_idle(parent)

    def transcript(native):
        rows = scenario.request("session.history", session_id=native)["events"]
        evidence = []
        for row in rows:
            kind = row["type"]
            data = row["data"]
            if kind == "user/message" and data.get("source", {}).get("kind") == "user":
                content = data["content"]
            elif kind == "assistant/message":
                content = data["message"]["content"]
            else:
                continue
            evidence.append((kind, sha256(json.dumps(content, sort_keys=True).encode()).hexdigest()))
        return evidence

    before = {row["session_id"] for row in first.sessions(scenario.host)}
    assert before == {row["session_id"] for row in second.sessions(scenario.host)} == {session}
    original = transcript(parent)
    assert [kind for kind, _ in original] == ["user/message", "assistant/message"]

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        futures = [pool.submit(device.call, "session", "fork", session) for device in (first, second)]
        receipts = [future.result(timeout=30)["lifecycle_receipt"] for future in futures]

    children = {receipt["session_id"] for receipt in receipts}
    assert len(children) == 2 and session not in children and all(children)
    assert all(receipt["disposition"] == "READY" and receipt["parent_session_id"] == session for receipt in receipts)
    native_children = {row["sessionId"] for row in scenario.native_sessions()} - {parent}
    assert len(native_children) == 2 and transcript(parent) == original
    for child in native_children:
        assert transcript(child) == original
        assert not scenario.request("session.state", session_id=child)["state"]["running"]
    for device in (first, second):
        assert {row["session_id"] for row in device.sessions(scenario.host)} == before | children
    counters = scenario.directory / "source" / "source-counters"
    assert counters.read_text().splitlines().count("fork") == 2 and scenario.model.calls == 1
