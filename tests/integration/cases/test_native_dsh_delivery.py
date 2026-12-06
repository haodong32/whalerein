"""Native DSH integration scenarios for delivery."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from hashlib import sha256
from pathlib import Path
from threading import Barrier
import json
import sqlite3
import subprocess
import time

import pytest

from environment import wait
from native_delivery_receipt_helpers import assert_unconfirmed_delivery_recovery
from native_queue_helpers import (
    arm_queue_fault,
    held_native_queue,
    native_user_messages,
    queue_journal_state,
    queue_update_count,
    retained_native_queue,
)

from _native_dsh_support import events

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_delivery_queue_and_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Queued and steering deliveries preserve distinct identities and native placement."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued delivery") as (native, [queued]):
        receipt = device.send_confirmed(session, "synthetic steering delivery", delivery="steer")
        steer_id = receipt["delivery_id"]
        assert steer_id != queued["rpcId"]
        pending = scenario.request("queue.read", session_id=native)["items"]
        by_rpc_id = {item["rpcId"]: item for item in pending}
        assert by_rpc_id[queued["rpcId"]] == queued
        assert by_rpc_id[steer_id]["placement"] == "steering"
        assert by_rpc_id[steer_id]["id"] != queued["id"]
        expected = {rpc_id: by_rpc_id[rpc_id]["id"] for rpc_id in (queued["rpcId"], steer_id)}
        assert set(expected).isdisjoint({message["source"].get("rpcId") for message in native_user_messages(scenario, native)})
    wait(lambda: set(expected) <= {message["source"].get("rpcId") for message in native_user_messages(scenario, native)}, timeout=30)
    scenario.wait_for_idle(native)
    committed = [message for message in native_user_messages(scenario, native) if message["source"].get("rpcId") in expected]
    assert len(committed) == 2 and len({message["id"] for message in committed}) == 2
    # The command may supply the native RPC identity. The DSH occurrence
    # still has its own identity, preserved from the queue into history.
    assert all(native_id != rpc_id for rpc_id, native_id in expected.items())
    assert {message["source"]["rpcId"]: message["id"] for message in committed} == expected


def test_native_idle_steer(rust_scenario, rust_paired_device, rust_session_id):
    """Native steering wakes an idle agent and returns an acceptance identity."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    assert not scenario.request("session.state", session_id=native)["state"]["running"]
    receipt = device.send_confirmed(session, "synthetic idle steer", delivery="steer")
    assert receipt["delivery_id"]
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert [message["source"].get("rpcId") for message in native_user_messages(scenario, native)] == [
        receipt["delivery_id"],
    ]


def test_native_start_if_idle_busy(rust_scenario, rust_paired_device, rust_session_id):
    """A sampled running state rejects explicit start-if-idle before native submission."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        before = [message["id"] for message in native_user_messages(scenario, native)]
        text = "synthetic busy delivery"
        code, values = device.invoke(
            "session", "send", session, "--detach", "--delivery", "start-if-idle", "--", text,
            success=False,
        )
        code, result = device.settle_detached_delivery(code, values[-1], session, text, "start-if-idle")
        assert code == 8 and result["error"]["code"] == "conflict"
        assert scenario.model.calls == 1
        assert scenario.request("queue.read", session_id=native)["items"] == []
        assert [message["id"] for message in native_user_messages(scenario, native)] == before
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)


def test_native_interrupt_keeps_queued_delivery(rust_scenario, rust_paired_device, rust_session_id):
    """An accepted queue item survives cancellation and is committed by a later turn."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic retained delivery") as (native, [item]):
        assert device.interrupt(session)["status"] == "succeeded"
        scenario.wait_for_idle(native)
        assert item["id"] in retained_native_queue(scenario, native)[0]

    # Native cancellation parks pending work. The next delivery wakes the
    # queue, so observe the original item rather than using event counts.
    device.send_confirmed(session, "synthetic wake after interruption", delivery="start-if-idle")
    wait(lambda: item["id"] in retained_native_queue(scenario, native)[1], timeout=30)
    scenario.wait_for_idle(native)
    committed = native_user_messages(scenario, native)
    assert [message["id"] for message in committed].count(item["id"]) == 1
    assert [message["source"].get("rpcId") for message in committed].count(item["rpcId"]) == 1


def test_native_steer_after_interrupt(rust_scenario, rust_paired_device, rust_session_id):
    """Steering after interruption wakes the native agent without an idle-state conflict."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        first = device.send_confirmed(session, "synthetic running turn", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        assert device.interrupt(session)["status"] == "succeeded"
        scenario.wait_for_idle(native)
        steer = device.send_confirmed(session, "synthetic steer after interruption", delivery="steer")
        assert steer["delivery_id"] != first["delivery_id"]
    finally:
        scenario.model.release.set()
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    assert [message["source"].get("rpcId") for message in native_user_messages(scenario, native)] == [
        first["delivery_id"], steer["delivery_id"],
    ]


@pytest.mark.source_queue_probe
def test_native_start_if_idle_after_local_start_race(rust_scenario, rust_paired_device, rust_session_id):
    """A local start after the remote precheck follows native queue rather than inventing a conflict."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    counters = scenario.directory / "source" / "source-counters"
    hold = counters.with_suffix(".hold-idle-sample")
    local_id = "synthetic-local-race"
    scenario.model.plan(hold=True)
    hold.touch(exist_ok=False)
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(device.send_confirmed, session, "synthetic remote race", "start-if-idle")
        try:
            wait(lambda: "idle-sample-held" in counters.read_text().splitlines(), timeout=10)
            local = scenario.request(
                "session.send", session_id=native, request_id=local_id, content="synthetic local race",
            )
            assert local["outcome"] == "accepted"
            assert scenario.model.started.wait(timeout=10)
            hold.unlink()
            receipt = pending.result(timeout=20)
            queued, = scenario.request("queue.read", session_id=native)["items"]
            assert queued["rpcId"] == receipt["delivery_id"]
        finally:
            hold.unlink(missing_ok=True)
            scenario.model.release.set()
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    assert [message["source"].get("rpcId") for message in native_user_messages(scenario, native)] == [
        local_id, receipt["delivery_id"],
    ]


def test_native_pending_queue_source(rust_scenario, rust_paired_device, rust_session_id):
    """A live native inbox can be read, edited and withdrawn. A cold queue is unavailable."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, [first]):
        identity = first["id"]
        assert first["placement"] == "queued"
        [advertised] = device.call("session", "queue", "list", session)["items"]
        assert advertised["item_id"] == identity
        assert set(advertised["actions"]) == {"EDIT", "REMOVE", "PROMOTE"}

        edit = scenario.request("queue.update", session_id=native, item_id=identity, op="edit", content="replacement fixture")
        assert edit["outcome"] == "accepted"
        [changed] = edit["items"]
        assert changed["id"] == identity and changed["content"] == [{"type": "text", "text": "replacement fixture"}]
        promoted = scenario.request("queue.update", session_id=native, item_id=identity, op="promote")
        assert promoted["outcome"] == "accepted"
        [item] = promoted["items"]
        assert item["id"] == identity and item["placement"] == "steering"
        removed = scenario.request("queue.update", session_id=native, item_id=identity, op="remove")
        assert removed["outcome"] == "accepted" and removed["items"] == []
    scenario.wait_for_idle(native)
    scenario.restart_source()
    assert scenario.request("session.state", session_id=native)["state"]["queue"] is None
    queue = device.call("session", "queue", "list", session)
    assert not queue["available"] and queue["items"] == []


def test_native_pending_queue_remote(rust_scenario, rust_paired_device, rust_session_id):
    """CLI reads and mutations reach the live native inbox over the encrypted path."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, [source]):
        initial = device.call("session", "queue", "list", session)
        assert initial["available"]
        [item] = initial["items"]
        identity = item["item_id"]
        assert identity == source["id"]
        edited = device.call("session", "queue", "edit", session, "--item", identity, "replacement fixture")
        assert edited["command"]["status"] == "succeeded" and edited["refresh"] == "current"
        [current] = scenario.request("queue.read", session_id=native)["items"]
        assert current["id"] == identity
        assert current["content"] == [{"type": "text", "text": "replacement fixture"}]
        removed = device.call("session", "queue", "remove", session, "--item", identity)
        assert removed["command"]["status"] == "succeeded"
        assert scenario.request("queue.read", session_id=native)["items"] == []


def test_native_pending_queue_attachment_replacement(scenario):
    """A native queued image exposes metadata, and an explicit edit replaces the whole item."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add-image", sessionId=session)
    before = scenario.request("queue-read", sessionId=session)
    assert before["available"] and len(before["items"]) == 1
    item = before["items"][0]
    assert item["attachments"] and item["attachments"][0]["mediaType"] == "image/png"
    assert item["attachments"][0]["size"] > 0 and not item["attachments"][0]["available"]
    identity = item["id"]
    metadata = scenario.request("queue-native-meta", sessionId=session)["items"][0]
    assert metadata["id"] == identity and metadata["rpcId"]
    assert scenario.request("queue-edit", sessionId=session)["id"] == identity
    after = scenario.request("queue-read", sessionId=session)
    assert after["items"][0]["id"] == identity and after["items"][0]["fixtureText"]
    assert after["items"][0]["attachments"] == []
    assert scenario.request("queue-native-meta", sessionId=session)["items"][0] == metadata
    scenario.model.release.set()


def test_native_pending_queue_concurrent_mutations(rust_scenario, rust_paired_device, rust_session_id):
    """Concurrent edits both succeed in native order. An edit cannot recreate a removed item."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    other = scenario.pair("queue-second-device")
    other.sessions(scenario.host)
    with held_native_queue(scenario, device, session, "synthetic queue contender") as (native, [item]):
        identity = item["id"]
        args = ("session", "queue", "edit", session, "--item", identity)
        texts = ("first fixture edit", "second fixture edit")
        barrier = Barrier(2, timeout=10)

        def edit(contender, text):
            barrier.wait()
            return contender.call(*args, text)["command"]["status"]

        with ThreadPoolExecutor(max_workers=2) as executor:
            results = [executor.submit(edit, contender, text) for contender, text in zip((device, other), texts, strict=True)]
            assert [result.result() for result in results] == ["succeeded", "succeeded"]
        [current] = device.call("session", "queue", "list", session)["items"]
        [observed] = scenario.request("queue.read", session_id=native)["items"]
        assert current["item_id"] == observed["id"] == identity
        assert current["blocks"][0]["text"] == observed["content"][0]["text"]
        assert observed["content"][0]["text"] in texts
        assert device.call("session", "queue", "remove", session, "--item", identity)["command"]["status"] == "succeeded"
        code, values = device.invoke(*args, "late fixture edit", success=False)
        assert code == 3 and values[-1]["error"]["code"] == "not_found"
        assert scenario.request("queue.read", session_id=native)["items"] == []


def test_native_pending_queue_local_remote_race(scenario, paired_device):
    """Concurrent local removal and remote edit never recreate the native occurrence."""
    from concurrent.futures import ThreadPoolExecutor

    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    item = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"]
    with ThreadPoolExecutor(max_workers=2) as executor:
        local = executor.submit(scenario.request, "queue-remove-direct", sessionId=session, itemId=item)
        remote = executor.submit(paired_device.invoke, "session", "queue", "edit", "--session", session, "--item", item, "race fixture", success=False)
        assert local.result()["accepted"]
        code, envelope = remote.result()
    assert code == 0 or envelope[-1]["error"]["code"] in ("not_found", "unknown")
    assert paired_device.call("session", "queue", "list", "--session", session)["items"] == []
    scenario.model.release.set()


def test_native_queue_replay_and_digest(rust_scenario, rust_paired_device, rust_session_id):
    """A replay cannot overwrite a later local edit. A changed digest is rejected."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, [item]):
        identity = item["id"]
        receipt = device.call("session", "queue", "edit", session, "--item", identity, "first fixture edit")
        assert receipt["command"]["status"] == "succeeded"
        later = scenario.request(
            "queue.update", session_id=native, item_id=identity, op="edit", content="later fixture edit",
        )
        assert later["outcome"] == "accepted"
        expected = later["items"]
        assert expected[0]["content"] == [{"type": "text", "text": "later fixture edit"}]
        status, replay = scenario.replay_command(device)
        assert status in (200, 202) and replay["commandId"] == receipt["command"]["command_id"]
        assert scenario.request("queue.read", session_id=native)["items"] == expected
        status, conflict = scenario.replay_command(device, changed=True, include_conflict_code=True)
        assert status == 409 and conflict["code"] == "payload_digest_mismatch"
        assert scenario.request("queue.read", session_id=native)["items"] == expected


def test_native_queue_revocation(rust_scenario, rust_paired_device, rust_session_id):
    """Revocation blocks reads and mutation while leaving native pending work unchanged."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, source):
        [item] = device.call("session", "queue", "list", session)["items"]
        assert item["item_id"] == source[0]["id"]
        device.revoke()
        wait(device.cli_access_denied, timeout=25)
        read_code, _ = device.invoke("session", "queue", "list", session, success=False)
        update_code, _ = device.invoke("session", "queue", "remove", session, "--item", item["item_id"], success=False)
        assert read_code != 0 and update_code != 0
        assert scenario.request("queue.read", session_id=native)["items"] == source


def test_native_queue_consumed_item_cannot_return(rust_scenario, rust_paired_device, rust_session_id):
    """Once DSH consumes a queued turn, a late remote mutation cannot recreate it."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued second turn") as (native, [item]):
        identity = item["id"]
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    before = scenario.request("session.history", session_id=native)["head_seq"]
    commands = (
        ("edit", session, "--item", identity, "late fixture edit"),
        ("remove", session, "--item", identity),
    )
    for args in commands:
        code, values = device.invoke("session", "queue", *args, success=False)
        assert code == 3 and values[-1]["error"]["code"] == "not_found"
    assert scenario.request("session.history", session_id=native)["head_seq"] == before
    assert device.call("session", "queue", "list", session)["items"] == []


def test_native_queue_interrupt_retention(rust_scenario, rust_paired_device, rust_session_id):
    """Interruption retains accepted work, and removal still requires an explicit command."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic pending withdrawal") as (native, [item]):
        identity = item["id"]
        assert device.interrupt(session)["status"] == "succeeded"
        wait(lambda: identity in set.union(*retained_native_queue(scenario, native)), timeout=15)
        queue = device.call("session", "queue", "list", session)
        if queue["available"] and any(entry["item_id"] == identity for entry in queue["items"]):
            code, values = device.invoke("session", "queue", "remove", session, "--item", identity, success=False)
            if code == 0:
                assert values[-1]["data"]["command"]["status"] == "succeeded"
                assert identity not in set.union(*retained_native_queue(scenario, native))
                assert all(entry["item_id"] != identity for entry in device.call("session", "queue", "list", session)["items"])
                return
            assert code == 3 and values[-1]["error"]["code"] == "not_found"
        wait(lambda: identity in retained_native_queue(scenario, native)[1], timeout=15)


def test_native_queue_order_and_promotion_guard(rust_scenario, rust_paired_device, rust_session_id):
    """Native pending entries preserve order. Promoting an already steering item conflicts."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    messages = ("synthetic first queued turn", "synthetic second queued turn")
    with held_native_queue(scenario, device, session, *messages) as (native, source):
        identities = [item["id"] for item in source]
        assert len(set(identities)) == 2
        remote = device.call("session", "queue", "list", session)
        assert [item["item_id"] for item in remote["items"]] == identities
        assert all(item["placement"] == "QUEUED" for item in remote["items"])
        assert set(remote) == {"session_id", "available", "running", "items", "target"}
        assert remote["target"] == {"host_id": scenario.host, "session_id": session}
        assert all(set(item) == {"item_id", "placement", "delivery_id", "blocks", "actions"} for item in remote["items"])

        first, second = identities
        native_outcome = scenario.request("queue.update", session_id=native, item_id=first, op="promote")
        assert native_outcome["outcome"] == "accepted"
        promoted = device.call("session", "queue", "list", session)
        by_id = {item["item_id"]: item for item in promoted["items"]}
        assert by_id[first]["placement"] == "STEERING"
        assert by_id[second]["placement"] == "QUEUED"
        assert "PROMOTE" not in by_id[first]["actions"]
        code, values = device.invoke("session", "queue", "steer", session, "--item", first, success=False)
        assert code == 8 and values[-1]["error"]["code"] == "conflict"
        after = scenario.request("queue.read", session_id=native)["items"]
        assert {item["id"]: item["placement"] for item in after} == {first: "steering", second: "queued"}


def test_native_queue_idle_promotion_guard(rust_scenario, rust_paired_device, rust_session_id):
    """A retained native queue item cannot be promoted when the turn is idle."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic retained turn") as (native, [item]):
        identity = item["id"]
        assert device.interrupt(session)["status"] == "succeeded"
        scenario.wait_for_idle(native)
        assert identity in retained_native_queue(scenario, native)[0]
        code, values = device.invoke("session", "queue", "steer", session, "--item", identity, success=False)
        assert code == 8 and values[-1]["error"]["code"] == "conflict"
        assert identity in retained_native_queue(scenario, native)[0]


def test_native_queue_wrong_session_scope(rust_scenario, rust_paired_device, rust_session_id):
    """A queued item identity cannot mutate work in another native session."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic first-session pending item") as (native, source):
        other = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
        second, = {row["sessionId"] for row in scenario.native_sessions()} - {native}
        device.send_confirmed(other, "synthetic second-session running turn", delivery="start-if-idle")
        wait(lambda: scenario.request("session.state", session_id=second)["state"]["running"], timeout=15)
        code, values = device.invoke("session", "queue", "remove", other, "--item", source[0]["id"], success=False)
        assert code == 3 and values[-1]["error"]["code"] == "not_found"
        assert scenario.request("queue.read", session_id=native)["items"] == source
        assert scenario.request("queue.read", session_id=second)["items"] == []
        assert device.call("session", "queue", "list", other)["items"] == []


@pytest.mark.parametrize(
    "mode",
    [
        pytest.param("enqueue-after-run", marks=pytest.mark.description(
            "A held queued delivery reaches native after the current generation completes."
        )),
        pytest.param("steer", marks=pytest.mark.description(
            "A held steering delivery reaches native after the current generation completes."
        )),
    ],
)
def test_native_delivery_completion_race(scenario, paired_device, mode):
    """A held remote delivery reaches native after the current generation completes."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic running")
    assert scenario.model.started.wait(timeout=15)
    scenario.request("arm-delivery-barrier")
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(paired_device.send_confirmed, session, "synthetic raced delivery", mode)
        try:
            wait(lambda: scenario.request("delivery-barrier-state")["entered"], timeout=10, process=scenario.native)
            scenario.model.release.set()
            scenario.wait_idle(session)
        finally:
            scenario.request("release-delivery-barrier")
        receipt = pending.result(timeout=20)
    assert receipt["delivery_id"]
    scenario.wait_idle(session, assistant_count=2)
    assert scenario.request("events", sessionId=session)["types"].count("user/message") >= 2
    assert scenario.model.calls == 2


def test_native_queue_cold_reconnect_and_receipt_recovery(rust_scenario, rust_paired_device, rust_session_id):
    """A DSH restart makes the queue cold without replaying a confirmed receipt."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, [item]):
        receipt = device.call("session", "queue", "edit", session, "--item", item["id"], "replacement fixture")
        assert receipt["command"]["status"] == "succeeded"
        calls = scenario.model.calls
        scenario.restart_source()
        assert scenario.request("session.state", session_id=native)["state"]["queue"] is None
        current = device.call("session", "queue", "list", session)
        assert not current["available"] and current["items"] == []
        status, replay = scenario.replay_command(device)
        assert status in (200, 202) and replay["commandId"] == receipt["command"]["command_id"]
        assert scenario.request("session.state", session_id=native)["state"]["queue"] is None
        assert scenario.model.calls == calls


def test_native_queue_invalid_edit_preserves_item(rust_scenario, rust_paired_device, rust_session_id):
    """Whitespace and non-text queue replacements leave pending native work unchanged."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, source):
        identity = source[0]["id"]
        code, values = device.invoke("session", "queue", "edit", session, "--item", identity, "  ", success=False)
        assert code == 2 and values[-1]["error"]["code"] == "invalid_argument"
        with pytest.raises(subprocess.CalledProcessError) as failure:
            scenario.request(
                "queue.update", session_id=native, item_id=identity, op="edit",
                content=[{"type": "image", "mediaType": "image/png", "data": "AA=="}],
            )
        assert "probe failed: -32602 " in failure.value.stderr
        assert scenario.request("queue.read", session_id=native)["items"] == source


def test_native_queue_capability_open_by_default(rust_scenario, rust_paired_device, rust_session_id):
    """Queue reads and mutations work with the default App Server capabilities."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued item") as (native, [item]):
        identity = item["id"]
        listed = device.call("session", "queue", "list", session)
        assert listed["available"]
        assert [entry["item_id"] for entry in listed["items"]] == [identity]
        edited = device.call("session", "queue", "edit", session, "--item", identity, "replacement fixture")
        assert edited["command"]["status"] == "succeeded"
        assert [entry["id"] for entry in scenario.request("queue.read", session_id=native)["items"]] == [identity]
        removed = device.call("session", "queue", "remove", session, "--item", identity)
        assert removed["command"]["status"] == "succeeded"
        assert scenario.request("queue.read", session_id=native)["items"] == []


def test_native_queue_promote_after_remove_failure_is_unknown(scenario, paired_device):
    """A promotion fault after native removal is unknown, never a definitive rejection."""
    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source=scenario.request("queue-read", sessionId=session)
    item=source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    assert scenario.request("arm-queue-steer-failure",sessionId=session)["armed"]
    code, outcome = paired_device.invoke("session", "queue", "steer", "--session", session, "--item", item, success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "unknown"
    assert all(entry["id"] != item for entry in scenario.request("queue-read",sessionId=session)["items"])
    status, _ = scenario.replay_command(paired_device)
    assert status in (200,202)
    assert all(entry["id"] != item for entry in scenario.request("queue-read",sessionId=session)["items"])
    scenario.model.release.set()


def test_native_queue_splice_preserves_live_history_continuity(rust_scenario, rust_paired_device, rust_session_id):
    """A live watch advances over queue splices and still receives the later committed answer."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "45")
    try:
        watcher.wait_for_baseline(session, host=scenario.host)
        with held_native_queue(scenario, device, session, "synthetic queued for withdrawal") as (native, [item]):
            removed = scenario.request("queue.update", session_id=native, item_id=item["id"], op="remove")
            assert removed["outcome"] == "accepted" and removed["items"] == []

        def committed_answer(value):
            event, = events([value])
            return event.get("type") == "message" and event.get("role") == "ASSISTANT"

        watcher.wait(committed_answer, timeout=30)
        scenario.wait_for_idle(native)
        assert all(index == 0 for index, event in enumerate(events(watcher.values)) if event.get("type") == "reset")
        assert not any(message["id"] == item["id"] for message in native_user_messages(scenario, native))
    finally:
        watcher.close()


@pytest.mark.capture_delivery_replay
@pytest.mark.source_queue_probe
def test_native_queue_unknown_survives_restart(rust_scenario, rust_paired_device, rust_session_id):
    """A lost queue-edit receipt stays unknown across DSH restart and is never resubmitted."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued prompt") as (native, [queued]):
        count = queue_update_count(scenario)
        arm_queue_fault(scenario, "receipt")
        code, outcome = device.invoke(
            "session", "queue", "edit", session, "--item", queued["id"], "replacement fixture", success=False,
        )
        assert code == 7 and outcome[-1]["error"]["code"] == "unknown"
        edited, = scenario.request("queue.read", session_id=native)["items"]
        assert edited["id"] == queued["id"]
        assert edited["content"] == [{"type": "text", "text": "replacement fixture"}]
        assert queue_update_count(scenario) == count + 1
        pending, = device.call("operation", "list")["pending_commands"]
        command = pending["command_id"]
        assert queue_journal_state(scenario, command) == [("unknown",)]
        calls = scenario.model.calls
        scenario.restart_source()
        assert queue_journal_state(scenario, command) == [("unknown",)]
        status, receipt = scenario.delivery_replay.replay(command)
        assert status in (200, 202) and receipt["commandId"] == command
        code, outcome = device.invoke("operation", "recover", pending["request_id"], success=False)
        assert code == 7 and outcome[-1]["error"]["code"] == "unknown"
        assert not device.call("session", "queue", "list", session)["available"]
        assert queue_update_count(scenario) == count + 1
        assert scenario.model.calls == calls


def test_native_queue_privileged_next_turn_is_readonly(scenario, paired_device):
    """A native system prompt in next-turn is redacted and cannot be changed remotely."""
    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start",sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    item=scenario.request("queue-privileged-add",sessionId=session)["id"]
    observed=scenario.request("queue-read",sessionId=session)
    entry=next(value for value in observed["items"] if value["id"]==item)
    assert entry["placement"] == "QUEUED" and entry["actions"] == []
    paired_device.sessions(scenario.host)
    queue=paired_device.call("session", "queue","list","--session",session)
    remote=next(value for value in queue["items"] if value["item_id"]==item)
    assert remote["actions"] == [] and remote["delivery_id"] is None
    assert "synthetic privileged content" not in str(remote)
    for action in ("remove","steer"):
        code, values=paired_device.invoke("session", "queue",action,"--session",session,"--item",item,success=False)
        assert code != 0 and values[-1]["error"]["code"] == "conflict"
    code, values=paired_device.invoke("session", "queue","edit","--session",session,"--item",item,"replacement fixture",success=False)
    assert code != 0 and values[-1]["error"]["code"] == "conflict"
    assert any(value["id"]==item for value in scenario.request("queue-read",sessionId=session)["items"])
    scenario.model.release.set()


def test_native_queue_interrupt_retains_all_pending(rust_scenario, rust_paired_device, rust_session_id):
    """Interrupt preserves all accepted work, and withdrawal targets only one item."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    messages = tuple(f"synthetic pending turn {index}" for index in range(4))
    with held_native_queue(scenario, device, session, *messages) as (native, source):
        identities = {item["id"] for item in source}
        assert len(identities) == 4
        assert device.interrupt(session)["status"] == "succeeded"
        queued, committed = retained_native_queue(scenario, native)
        assert identities <= queued | committed
        remaining = identities & queued
        assert remaining
        target = next(item["id"] for item in source if item["id"] in remaining)
        removed = device.call("session", "queue", "remove", session, "--item", target)
        assert removed["command"]["status"] == "succeeded"
        queued, committed = retained_native_queue(scenario, native)
        assert target not in queued | committed
        assert identities - {target} <= queued | committed


def test_native_pending_queue_attachment_remote_replacement(scenario, paired_device):
    """An encrypted remote edit replaces the complete native image item while preserving source identity."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add-image", sessionId=session)
    before = scenario.request("queue-read", sessionId=session)
    assert before["available"] and len(before["items"]) == 1
    item = before["items"][0]
    assert item["attachments"] and item["attachments"][0]["mediaType"] == "image/png"
    assert item["attachments"][0]["size"] > 0 and not item["attachments"][0]["available"]
    identity = item["id"]
    metadata = scenario.request("queue-native-meta", sessionId=session)["items"][0]
    assert metadata["id"] == identity and metadata["rpcId"]
    paired_device.sessions(scenario.host)
    result=paired_device.call("session", "queue","edit","--session",session,"--item",identity,"replacement fixture")
    assert result["command"]["status"] == "succeeded"
    after = scenario.request("queue-read", sessionId=session)
    assert after["items"][0]["id"] == identity and after["items"][0]["fixtureText"]
    assert after["items"][0]["attachments"] == []
    assert scenario.request("queue-native-meta", sessionId=session)["items"][0] == metadata
    scenario.model.release.set()


@pytest.mark.source_queue_probe
def test_native_queue_refresh_failure_keeps_receipt(rust_scenario, rust_paired_device, rust_session_id):
    """A confirmed native edit remains successful if its next refresh fails."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued prompt") as (native, [queued]):
        arm_queue_fault(scenario, "refresh")
        result = device.call("session", "queue", "edit", session, "--item", queued["id"], "replacement fixture")
        assert result["command"]["status"] == "succeeded" and result["refresh"] == "unavailable"
        assert "replacement fixture" not in str(result)
        counters = scenario.directory / "source" / "source-counters"
        assert counters.read_text(encoding="utf-8").splitlines().count("queue-refresh-failed") == 1
        remote = device.call("session", "queue", "list", session)
        assert remote["available"] and [item["item_id"] for item in remote["items"]] == [queued["id"]]
        native_item, = scenario.request("queue.read", session_id=native)["items"]
        assert native_item["content"] == [{"type": "text", "text": "replacement fixture"}]


def test_native_queue_live_empty_and_cold_passive(rust_scenario, rust_paired_device, rust_session_id):
    """An empty live queue is available; cold reads leave the session inactive."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan(hold=True)
    try:
        device.send_confirmed(session, "synthetic running without queued work", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        state = scenario.request("session.state", session_id=native)["state"]
        assert state["active"] and state["running"] and state["queue"] == []
        queue = device.call("session", "queue", "list", session)
        assert queue["available"] and queue["items"] == []
    finally:
        scenario.model.release.set()

    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    scenario.restart_source()
    state = scenario.request("session.state", session_id=native)["state"]
    assert not state["active"] and state["queue"] is None
    queue = device.call("session", "queue", "list", session)
    assert not queue["available"] and queue["items"] == []
    assert not scenario.request("session.state", session_id=native)["state"]["active"]
    assert scenario.model.calls == 1


def test_native_queue_context_rejects_every_mutation(scenario, paired_device):
    """All remote queue actions refuse a native context item without revealing its contents."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    context = scenario.request("queue-context-add", sessionId=session)["id"]
    source = scenario.request("queue-read", sessionId=session)
    assert source["items"][0]["id"] == context and source["items"][0]["placement"] == "CONTEXT"
    assert source["items"][0]["actions"] == []
    paired_device.sessions(scenario.host)
    visible = paired_device.call("session", "queue", "list", "--session", session)
    assert visible["items"][0]["item_id"] == context and visible["items"][0]["actions"] == []
    assert "synthetic hidden context" not in str(visible)
    for action in ("edit", "remove", "steer"):
        args=["session", "queue",action,"--session",session,"--item",context]
        if action == "edit": args.append("replacement fixture")
        code, outcome = paired_device.invoke(*args,success=False)
        assert code != 0 and outcome[-1]["error"]["code"] == "conflict"
    assert scenario.request("queue-read", sessionId=session)["items"][0]["id"] == context
    scenario.model.release.set()


def test_native_queue_context_is_readonly(scenario, paired_device):
    """Native producer context remains redacted and cannot be remotely mutated."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    context = scenario.request("queue-context-add", sessionId=session)["id"]
    source = scenario.request("queue-read", sessionId=session)
    assert source["items"][0]["id"] == context and source["items"][0]["placement"] == "CONTEXT"
    assert source["items"][0]["actions"] == []
    paired_device.sessions(scenario.host)
    visible = paired_device.call("session", "queue", "list", "--session", session)
    assert visible["items"][0]["item_id"] == context and visible["items"][0]["actions"] == []
    assert "synthetic hidden context" not in str(visible)
    code, outcome = paired_device.invoke("session", "queue", "remove", "--session", session, "--item", context, success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "conflict"
    assert scenario.request("queue-read", sessionId=session)["items"][0]["id"] == context
    scenario.model.release.set()


def test_native_queue_targeted_removal(rust_scenario, rust_paired_device, rust_session_id):
    """Withdrawing one occurrence keeps other work and committed conversation unchanged."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    device.send_confirmed(session, "synthetic completed baseline", delivery="start-if-idle")
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)

    def committed_fingerprint(native):
        rows = [
            (event["type"], event["data"])
            for event in scenario.request("session.history", session_id=native)["events"]
            if event["type"] in ("user/message", "assistant/message")
        ]
        return len(rows), sha256(json.dumps(rows, sort_keys=True).encode()).hexdigest()

    def recent_digest():
        # Watch certifies a recent window. The full offline cache has a
        # separate lifecycle and need not contain this watcher baseline.
        path = device.data_dir / "cache.sqlite3"
        if not path.is_file():
            return None
        with closing(sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True)) as cache:
            row = cache.execute(
                "SELECT payload FROM conversation_recent WHERE host_id=? AND session_id=?",
                (scenario.host, session),
            ).fetchone()
        return sha256(row[0]).hexdigest() if row else None

    def committed_ids():
        return [message["message_id"] for message in device.history(session)["messages"]]

    def observe_recent_history():
        watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "30")
        try:
            watcher.wait_for_baseline(session, host=scenario.host)
            wait(recent_digest, timeout=15)
        finally:
            watcher.close()

    # Duplicate content still represents distinct queue items.
    with held_native_queue(scenario, device, session, "synthetic duplicate", "synthetic duplicate") as (native, source):
        first, second = [item["id"] for item in source]
        assert first != second
        before = committed_fingerprint(native)
        observe_recent_history()
        baseline = recent_digest()
        message_ids = committed_ids()
        assert baseline and message_ids
        result = device.call("session", "queue", "remove", session, "--item", first)
        assert result["command"]["status"] == "succeeded"
        assert [item["id"] for item in scenario.request("queue.read", session_id=native)["items"]] == [second]
        assert committed_fingerprint(native) == before
        assert recent_digest() == baseline
        # A fresh watch can repersist the same logical page with another
        # ciphertext. Compare the committed identities after it reattaches.
        observe_recent_history()
        assert committed_ids() == message_ids


def test_native_steer_during_abort_targets_next_turn(scenario, paired_device):
    """A steering delivery admitted during native cancellation uses native next-turn placement."""
    from environment import Device, http
    other = Device(scenario.directory / "interrupt-device")
    invitation = scenario.create_invitation()
    other.pair(invitation["pairingUri"])
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    other.sessions(scenario.host)
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic running")
    assert scenario.model.started.wait(timeout=15)
    scenario.request("arm-delivery-barrier")
    scenario.request("arm-abort-steer-observation", sessionId=session)
    text = "synthetic during abort"
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(paired_device.send, session, text, "steer")
        try:
            wait(lambda: scenario.request("delivery-barrier-state")["entered"], timeout=10, process=scenario.native)
            other.interrupt(session)
            submission = pending.result(timeout=20)
        finally:
            scenario.request("release-delivery-barrier")
    paired_device.confirm_detached_delivery(submission, session, text, "steer")
    observation = scenario.request("abort-steer-observation")
    assert observation == {"aborted": True, "nextTurn": True}
    scenario.model.release.set()
    scenario.wait_idle(session)


@pytest.mark.capture_delivery_replay
@pytest.mark.source_prompt_receipt
def test_native_delivery_unknown_survives_restart(rust_scenario, rust_paired_device, rust_session_id):
    """After native acceptance and a lost reply, restart preserves unknown and does not resubmit."""
    assert_unconfirmed_delivery_recovery(
        rust_scenario, rust_paired_device, rust_session_id, "lost", delivery=None,
    )


@pytest.mark.capture_delivery_replay
def test_native_delivery_receipt_identity_after_restart(rust_scenario, rust_paired_device, rust_session_id):
    """A consumed native request identity and its confirmed Host receipt remain stable after restart."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queue") as (native, [queued]):
        command = queued["rpcId"]
        occurrence = queued["id"]

    def committed_occurrences():
        return [item["id"] for item in native_user_messages(scenario, native) if item["source"]["rpcId"] == command]

    def journal_receipt():
        with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
            return db.execute(
                "SELECT state, result FROM journal WHERE kind = 'send' AND operation_id = ?",
                (command,),
            ).fetchone()

    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    assert committed_occurrences() == [occurrence]
    receipt = journal_receipt()
    assert receipt[0] == "confirmed" and receipt[1]
    assert scenario.model.calls == 2
    scenario.restart_source()
    assert committed_occurrences() == [occurrence]
    assert journal_receipt() == receipt
    status, replay = scenario.delivery_replay.replay(command)
    assert status in (200, 202) and replay["commandId"] == command
    recovered = device.call("operation", "recover", command)["receipt"]
    assert recovered["command_id"] == recovered["delivery_id"] == command
    assert committed_occurrences() == [occurrence]
    assert scenario.model.calls == 2


def test_native_queue_real_receipt_correlation(rust_scenario, rust_paired_device, rust_session_id):
    """Native queue identities correlate to remote admission without claiming source origin."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    with held_native_queue(scenario, device, session, "synthetic queued") as (native, [queued]):
        remote, = device.call("session", "queue", "list", session)["items"]
        assert remote["delivery_id"] == queued["rpcId"]
        assert remote["item_id"] == queued["id"] and remote["item_id"] != remote["delivery_id"]
        local_id = "external-fixture"
        external = scenario.request("session.send", session_id=native, request_id=local_id, content="synthetic external")
        assert external == {"outcome": "accepted", "message_id": local_id}
        native_queue = scenario.request("queue.read", session_id=native)["items"]
        first, second = device.call("session", "queue", "list", session)["items"]
        assert (first["item_id"], first["delivery_id"]) == (remote["item_id"], remote["delivery_id"])
        assert (second["item_id"], second["delivery_id"]) == (native_queue[1]["id"], local_id)
        assert second["item_id"] != second["delivery_id"]
    scenario.wait_for_idle(native)


def test_native_start_if_idle_rejects_local_start_before_observation(rust_scenario, rust_paired_device, rust_session_id):
    """A local start before the idle precheck is observed rejects before native remote submission."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    local_id = "synthetic-local-first"
    scenario.model.plan(hold=True)
    try:
        local = scenario.request(
            "session.send", session_id=native, request_id=local_id, content="synthetic local first",
        )
        assert local["outcome"] == "accepted" and scenario.model.started.wait(timeout=15)
        text = "synthetic remote attempt"
        code, output = device.invoke(
            "session", "send", "--detach", session, "--delivery", "start-if-idle", text, success=False,
        )
        code, outcome = device.settle_detached_delivery(code, output[-1], session, text, "start-if-idle")
        assert code == 8 and outcome["error"]["code"] == "conflict"
        assert scenario.model.calls == 1
        assert scenario.request("queue.read", session_id=native)["items"] == []
        assert [message["source"].get("rpcId") for message in native_user_messages(scenario, native)] == [local_id]
    finally:
        scenario.model.release.set()
    scenario.wait_for_idle(native)


@pytest.mark.capture_delivery_replay
@pytest.mark.source_prompt_receipt
def test_native_delivery_unknown_after_completion_race(rust_scenario, rust_paired_device, rust_session_id):
    """A native delivery admitted after completion with a lost receipt remains unknown without replay."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    counters = scenario.directory / "source" / "source-counters"
    gate = counters.with_name("source-counters.hold-prompt")
    scenario.model.plan(hold=True)
    prompt = "synthetic raced unknown"
    try:
        first = device.send_confirmed(session, "synthetic running")["delivery_id"]
        assert scenario.model.started.wait(timeout=15)
        counters.with_name("source-counters.unconfirmed-prompt").write_text("lost", encoding="utf-8")
        gate.touch(exist_ok=False)
        with ThreadPoolExecutor(max_workers=1) as executor:
            pending = executor.submit(device.invoke, "session", "send", "--detach", session, prompt, success=False)
            try:
                wait(lambda: "prompt-held" in counters.read_text(encoding="utf-8").splitlines(), timeout=10)
                scenario.model.release.set()
                scenario.wait_for_assistant(native)
                scenario.wait_for_idle(native)
                assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [first]
            finally:
                gate.unlink(missing_ok=True)
            code, envelopes = pending.result(timeout=25)
        code, outcome = device.settle_detached_delivery(code, envelopes[-1], session, prompt, None)
        assert code == 7 and outcome["error"]["code"] == "unknown"
        scenario.wait_for_assistant(native, count=2)
        scenario.wait_for_idle(native)
        first_message, admitted = native_user_messages(scenario, native)
        assert first_message["source"]["rpcId"] == first
        command = admitted["source"]["rpcId"]
        assert command != first
        status, replay = scenario.delivery_replay.replay(command)
        assert status in (200, 202) and replay["commandId"] == command
        assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [first, command]
        assert scenario.model.calls == 2
        facts = counters.read_text(encoding="utf-8").splitlines()
        assert facts.count("prompt") == 2 and facts.count("prompt-admitted") == 1
    finally:
        scenario.model.release.set()


def _native_queue_revocation_barrier(scenario, paired_device, phase):
    """Run a test-only barrier without recording native queue content."""
    import sqlite3
    import time
    from concurrent.futures import ThreadPoolExecutor

    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start",sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add",sessionId=session)
    source=scenario.request("queue-read",sessionId=session)
    item=source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    assert scenario.request("arm-channel-queue-barrier",config={"phase":phase})["armed"]
    with ThreadPoolExecutor(max_workers=1) as executor:
        future=executor.submit(paired_device.invoke,"session","queue","remove","--session",session,"--item",item,success=False)
        try:
            wait(lambda:scenario.request("channel-queue-barrier")["entered"],timeout=15,process=scenario.native)
            before=scenario.request("queue-native-ids",sessionId=session)["ids"]
            assert (item in before) == (phase == "pre-native")
            # Allow the client to enter its accepted-command result polling path.
            time.sleep(1)
            assert scenario.request("channel-revoke-peer",deviceId=paired_device.identity["device_id"])["revoked"]
            code, outcome=future.result(timeout=25)
            assert code != 0
            assert outcome[-1]["error"]["code"] == "unknown"
        finally:
            scenario.request("release-channel-queue-barrier")
    after=scenario.request("queue-native-ids",sessionId=session)["ids"]
    assert (item in after) == (phase == "pre-native")
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        row=db.execute("SELECT command_id,status FROM commands ORDER BY created_at DESC LIMIT 1").fetchone()
    assert row and row[1] == "unknown"
    pending=paired_device.call("operation", "list")["pending_commands"]
    assert len(pending) == 1 and pending[0]["command_id"] == row[0] and pending[0]["request_id"]
    scenario.model.release.set()


def test_native_queue_revoked_before_native_does_not_mutate(scenario, paired_device):
    """Revocation during the queue precheck stops before DSH mutation and retains an uncertain receipt."""
    _native_queue_revocation_barrier(scenario,paired_device,"pre-native")


def test_native_queue_revoked_after_native_keeps_unknown(scenario, paired_device):
    """Revocation after native queue removal does not claim rollback and retains an unknown receipt."""
    _native_queue_revocation_barrier(scenario,paired_device,"post-native")


def test_native_queue_unknown_nested_block_is_redacted(scenario, paired_device):
    """The encrypted queue projection redacts a synthetic future block and nested parameters."""
    import uuid

    marker = "synthetic-unknown-" + uuid.uuid4().hex
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    assert scenario.request("queue-inject-unknown-block", sessionId=session, config={"marker": marker})["armed"]
    result = paired_device.call("session", "queue", "list", "--session", session)
    assert len(result["items"]) == 1
    assert [block.get("type") for block in result["items"][0]["blocks"]] == ["text", "unavailable"]
    assert marker not in str(result)
    for process in scenario.processes:
        assert marker not in Path(process.output.name).read_text(errors="replace")
    scenario.model.release.set()


def test_native_queue_unknown_receipt_is_bound_to_origin_device(scenario, paired_device):
    """A second paired device cannot recover another device's uncertain queue command."""
    from environment import Device, http

    other_dir = scenario.directory / "queue-recovery-other"
    other_dir.mkdir()
    other = Device(other_dir)
    invitation = scenario.create_invitation()
    other.pair(invitation["pairingUri"])
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    other.sessions(scenario.host)
    item = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"]
    assert scenario.request("count-queue-mutations")["armed"]
    assert scenario.request("arm-queue-receipt-loss")["armed"]
    code, result = paired_device.invoke("session", "queue", "edit", "--session", session, "--item", item, "replacement fixture", success=False)
    assert code != 0 and result[-1]["error"]["code"] == "unknown"
    pending = paired_device.call("operation", "list")["pending_commands"]
    assert len(pending) == 1
    request_id = pending[0]["request_id"]
    assert scenario.request("queue-mutation-count")["calls"] == 1
    with scenario.fixture_bearer(other) as bearer:
        with pytest.raises(RuntimeError, match="HTTP (403|404)"):
            http("/v1/requests/" + request_id, token=bearer)
        with pytest.raises(RuntimeError, match="HTTP (401|403|404)"):
            scenario.replay_command(paired_device, token_override=bearer)
    other_code, other_result = other.invoke("operation", "recover", request_id, success=False)
    assert other_code != 0
    assert other_result[-1]["error"]["code"] in ("not_found", "unauthorized", "forbidden")
    assert other.call("operation", "list")["pending_commands"] == []
    assert paired_device.call("operation", "list")["pending_commands"][0]["request_id"] == request_id
    assert scenario.request("queue-mutation-count")["calls"] == 1
    assert scenario.request("queue-read", sessionId=session)["items"][0]["fixtureText"]
    scenario.model.release.set()


def test_native_queue_unpaired_and_revoked_wire_do_not_reach_source(scenario, paired_device):
    """Unpaired clients and revoked encrypted queue requests never reach the native source."""
    import base64
    import uuid
    from environment import Device, http

    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    item = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"]
    query = f"""SELECT json_build_object(
      'requestId',request_id,'hostId',host_id,'deviceId',device_id,'commandId',command_id,
      'kind',kind,'protocolVersion',protocol_version,'channelId',channel_id,
      'relayVersion',relay_version,'body',encode(request_body,'base64'),
      'payloadDigest',encode(payload_digest,'base64')) FROM {scenario.schema}.requests
      WHERE kind=3 AND device_id='{paired_device.identity["device_id"]}' ORDER BY created_at DESC LIMIT 1"""
    row = subprocess.run(["psql", "-h", "127.0.0.1", "-p", "55432", "-U", "postgres", "-d", "whalerein_test", "-tAc", query], capture_output=True, text=True, timeout=5, check=True)
    saved = json.loads(row.stdout)
    for field in ("body", "payloadDigest"):
        saved[field] = base64.b64encode(base64.b64decode(saved[field] or "")).decode()
    saved["requestId"] = uuid.uuid4().hex
    saved["expiresAtUnixMs"] = str(int((time.time() + 60) * 1000))
    assert paired_device.call("session", "queue", "edit", "--session", session, "--item", item, "replacement fixture")["command"]["status"] == "succeeded"
    assert scenario.request("count-queue-reads")["armed"]
    assert scenario.request("count-queue-mutations")["armed"]
    with scenario.fixture_bearer(paired_device) as bearer:
        assert any(host["hostId"] == scenario.host for host in http("/v1/hosts", token=bearer)["hosts"])
        paired_device.revoke()

        stranger = Device(scenario.directory / "unpaired-native-queue")
        for args in (("session", "queue", "list", "--session", session), ("session", "queue", "remove", "--session", session, "--item", item)):
            code, _ = stranger.invoke(*args, success=False)
            assert code != 0
        with pytest.raises(RuntimeError, match="HTTP (401|403)"):
            http("/v1/hosts/" + scenario.host + "/requests", saved, bearer)
        with pytest.raises(RuntimeError, match="HTTP (401|403)"):
            scenario.replay_command(paired_device, token_override=bearer)
    assert scenario.request("queue-read-count")["calls"] == 0
    assert scenario.request("queue-mutation-count")["calls"] == 0
    scenario.model.release.set()


@pytest.mark.privacy_debug_logging
def test_native_queue_concurrent_replays_and_private_receipts(scenario, paired_device):
    """Concurrent encrypted replays execute once and do not publish content in logs or receipts."""
    import sqlite3
    import uuid
    from concurrent.futures import ThreadPoolExecutor

    marker = "synthetic-private-" + uuid.uuid4().hex
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    item = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"]
    assert scenario.request("count-queue-mutations")["armed"]
    assert scenario.request("arm-channel-queue-barrier", config={"phase":"pre-native"})["armed"]
    with ThreadPoolExecutor(max_workers=3) as executor:
        original = executor.submit(paired_device.invoke, "session", "queue", "edit", "--session", session, "--item", item, marker)
        try:
            wait(lambda: scenario.request("channel-queue-barrier")["entered"], timeout=15, process=scenario.native)
            replays = [executor.submit(scenario.replay_command, paired_device) for _ in range(2)]
            outcomes = [future.result(timeout=15) for future in replays]
            assert all(status in (200, 202) for status, _ in outcomes)
            assert outcomes[0][1]["commandId"] == outcomes[1][1]["commandId"]
        finally:
            scenario.request("release-channel-queue-barrier")
        code, result = original.result(timeout=25)
    assert code == 0 and result[-1]["data"]["command"]["status"] == "succeeded"
    assert scenario.request("queue-mutation-count")["calls"] == 1
    assert paired_device.call("session", "queue", "list", "--session", session)["items"][0]["blocks"][0]["text"] == marker
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        receipt = db.execute("SELECT result_payload FROM commands WHERE command_id=?", (outcomes[0][1]["commandId"],)).fetchone()
    assert receipt and marker.encode() not in (receipt[0] or b"")
    assert any("mqtt_publish_started" in Path(process.output.name).read_text(errors="replace") for process in scenario.processes)
    for process in scenario.processes:
        assert marker not in Path(process.output.name).read_text(errors="replace")
    scenario.model.release.set()


@pytest.mark.privacy_debug_logging
def test_native_delivery_privacy_in_receipt_or_diagnostics(scenario, paired_device):
    """A native encrypted delivery excludes message content from CLI output, logs and its durable receipt."""
    import json
    import os
    import sqlite3
    import subprocess
    import uuid
    from environment import ROOT

    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan()
    marker = "synthetic-private-" + uuid.uuid4().hex
    result = subprocess.run(
        paired_device.args("session", 'send', '--detach', session, marker),
        cwd=ROOT,
        env=paired_device.env(),
        capture_output=True, text=True, timeout=90, check=False,
    )
    assert result.returncode == 0
    assert marker not in result.stdout and marker not in result.stderr
    envelope = json.loads(result.stdout.splitlines()[-1])
    receipt = paired_device.confirm_detached_delivery(envelope["data"], session, marker, None)
    assert receipt["delivery_id"] and receipt["command_id"]
    scenario.wait_idle(session)
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        row = db.execute("SELECT result_payload FROM commands WHERE command_id=?", (receipt["command_id"],)).fetchone()
    assert row and marker.encode() not in (row[0] or b"")
    for process in scenario.processes:
        assert marker not in Path(process.output.name).read_text(errors="replace")
    assert any("mqtt_publish_started" in Path(process.output.name).read_text(errors="replace") for process in scenario.processes)


@pytest.mark.parametrize("mode", [
    pytest.param("enqueue-after-run", marks=pytest.mark.description(
        "Concurrent encrypted queue replays cause exactly one native user message."
    )),
    pytest.param("start-if-idle", marks=pytest.mark.description(
        "Concurrent encrypted start-if-idle replays cause exactly one native user message."
    )),
    pytest.param("steer", marks=pytest.mark.description(
        "Concurrent encrypted steer replays cause exactly one native user message."
    )),
])
def test_native_delivery_concurrent_replays_reach_source_once(scenario, paired_device, mode):
    """Held native delivery deduplicates simultaneous encrypted replays in every mode."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    paired_device.sessions(scenario.host)
    baseline = scenario.request("gx-user-delivery-count", sessionId=session)["count"]
    scenario.model.plan()
    scenario.request("arm-delivery-barrier")
    text = "synthetic delivery"
    with ThreadPoolExecutor(max_workers=3) as executor:
        original = executor.submit(paired_device.send, session, text, mode)
        try:
            wait(lambda: scenario.request("delivery-barrier-state")["entered"], timeout=15, process=scenario.native)
            futures = [executor.submit(scenario.replay_command, paired_device) for _ in range(2)]
            outcomes = [future.result(timeout=15) for future in futures]
            assert all(status in (200, 202) for status, _ in outcomes)
            assert outcomes[0][1]["commandId"] == outcomes[1][1]["commandId"]
        finally:
            scenario.request("release-delivery-barrier")
        submission = original.result(timeout=25)
    receipt = paired_device.confirm_detached_delivery(submission, session, text, mode)
    assert receipt["command_id"] == outcomes[0][1]["commandId"]
    assert receipt["delivery_id"]
    scenario.wait_idle(session)
    assert scenario.request("gx-user-delivery-count", sessionId=session)["count"] == baseline + 1
    assert scenario.model.calls == 1
