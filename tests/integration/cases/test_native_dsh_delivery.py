"""Native DSH integration scenarios for delivery."""

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import subprocess
import time

import pytest

from environment import wait

from _native_dsh_support import events

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_delivery_queue_and_steer(scenario, paired_device):
    """Exercise native queue and steer over the encrypted path in an isolated test profile."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    first = paired_device.send_confirmed(session, "synthetic initial", delivery="start-if-idle")
    assert first["delivery_id"]
    assert scenario.model.started.wait(timeout=15)
    queued = paired_device.send_confirmed(session, "synthetic queued")
    assert queued["delivery_id"] and queued["delivery_id"] != first["delivery_id"]
    wait(
        lambda: queued["delivery_id"] in scenario.request("inbox-metadata", sessionId=session)["ids"],
        process=scenario.native,
    )
    steered = paired_device.send_confirmed(session, "synthetic steer", delivery="steer")
    assert steered["delivery_id"] not in (first["delivery_id"], queued["delivery_id"])
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)
    paired_device.observe_history(session)
    _, message_ids = scenario.cached(paired_device, session)
    assert message_ids
    assert all(receipt["delivery_id"] not in message_ids for receipt in (first, queued, steered))
    assert all(receipt["delivery_id"] != receipt["command_id"] for receipt in (first, queued, steered))


def test_native_idle_steer(scenario, paired_device):
    """Native steering can wake an idle agent and returns an acceptance identity."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan()
    paired_device.send_confirmed(session, "synthetic idle steer", delivery="steer")
    scenario.wait_idle(session)


def test_native_start_if_idle_busy(scenario, paired_device):
    """A sampled running state rejects explicit start-if-idle before native submission."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic initial", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    text = "synthetic busy"
    code, values = paired_device.invoke(
        "session", "send", session, "--detach", "--delivery", "start-if-idle", "--", text,
        success=False,
    )
    code, result = paired_device.settle_detached_delivery(
        code, values[-1], session, text, "start-if-idle"
    )
    assert code == 8
    assert result["error"]["code"] == "conflict"
    assert scenario.model.calls == 1
    scenario.model.release.set()
    scenario.wait_idle(session)


def test_native_interrupt_keeps_queued_delivery(scenario, paired_device):
    """A native interruption retains an accepted queued message instead of silently dropping it."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic running", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    queued = paired_device.send_confirmed(session, "synthetic queued")
    wait(
        lambda: queued["delivery_id"] in scenario.request("inbox-metadata", sessionId=session)["ids"],
        process=scenario.native,
    )
    paired_device.interrupt(session)
    scenario.model.release.set()
    wait(
        lambda: scenario.request("events", sessionId=session)["types"].count("user/message") >= 2,
        timeout=30,
        process=scenario.native,
    )
    scenario.wait_idle(session)


def test_native_steer_after_interrupt(scenario, paired_device):
    """Steering after interruption follows native wakeup without an added idle-state conflict."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic running", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    paired_device.interrupt(session)
    receipt = paired_device.send_confirmed(session, "synthetic after interrupt", delivery="steer")
    assert receipt["delivery_id"]
    scenario.model.release.set()
    wait(
        lambda: scenario.request("events", sessionId=session)["types"].count("user/message") >= 2,
        timeout=30,
        process=scenario.native,
    )
    scenario.wait_idle(session)


def test_native_start_if_idle_after_local_start_race(scenario, paired_device):
    """A local start after the remote precheck follows native queue rather than inventing a conflict."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("arm-start-if-idle-race")
    receipt = paired_device.send_confirmed(session, "synthetic remote race", delivery="start-if-idle")
    assert receipt["delivery_id"]
    assert scenario.model.started.wait(timeout=15)
    wait(
        lambda: receipt["delivery_id"] in scenario.request("inbox-metadata", sessionId=session)["ids"],
        process=scenario.native,
    )
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)


def test_native_pending_queue_source(scenario, paired_device):
    """A live native inbox can be passively read, edited and withdrawn; cold state is unavailable."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    first = scenario.request("queue-read", sessionId=session)
    assert first["available"] and first["running"] and len(first["items"]) == 1
    identity = first["items"][0]["id"]
    assert first["items"][0]["placement"] == "QUEUED"
    assert set(first["items"][0]["actions"]) == {"EDIT", "REMOVE", "PROMOTE"}
    assert scenario.request("queue-edit", sessionId=session)["id"] == identity
    changed = scenario.request("queue-read", sessionId=session)
    assert changed["items"][0]["id"] == identity and changed["items"][0]["fixtureText"]
    assert scenario.request("queue-promote", sessionId=session)["id"] == identity
    promoted = scenario.request("queue-read", sessionId=session)
    assert len(promoted["items"]) == 1 and promoted["items"][0]["id"] == identity
    assert promoted["items"][0]["placement"] == "STEERING"
    assert scenario.request("queue-remove", sessionId=session)["id"] == identity
    assert not scenario.request("queue-read", sessionId=session)["items"]
    scenario.model.release.set()
    scenario.wait_idle(session)
    scenario.native.close()
    scenario.start_native()
    assert scenario.request("queue-read", sessionId=session)["available"] is False


def test_native_pending_queue_remote(scenario, paired_device):
    """An isolated native inbox accepts explicitly gated CLI reads and mutations through encryption."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    # This fixture-only toggle is not part of the production configuration.
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    initial = paired_device.call("session", "queue", "list", "--session", session)
    assert initial["available"] and len(initial["items"]) == 1
    identity = initial["items"][0]["item_id"]
    edited = paired_device.call("session", "queue", "edit", "--session", session, "--item", identity, "replacement fixture")
    assert edited["command"]["status"] == "succeeded" and edited["refresh"] == "current"
    assert scenario.request("queue-read", sessionId=session)["items"][0]["fixtureText"]
    removed = paired_device.call("session", "queue", "remove", "--session", session, "--item", identity)
    assert removed["command"]["status"] == "succeeded"
    assert not scenario.request("queue-read", sessionId=session)["items"]
    scenario.model.release.set()


def test_native_pending_queue_attachment_replacement(scenario, paired_device):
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


def test_native_pending_queue_concurrent_mutations(scenario, paired_device):
    """Concurrent remote edits follow DSH order; removal never recreates a consumed item."""
    from concurrent.futures import ThreadPoolExecutor
    from environment import Device, http

    other_dir = scenario.directory / "queue-second-device"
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
    with ThreadPoolExecutor(max_workers=2) as executor:
        edits = [executor.submit(device.invoke, "session", "queue", "edit", "--session", session, "--item", item, value, success=False) for device, value in ((paired_device, "edit first fixture"), (other, "edit second fixture"))]
        results = [future.result() for future in edits]
    assert all(code == 0 for code, _ in results)
    current = paired_device.call("session", "queue", "list", "--session", session)
    assert len(current["items"]) == 1 and current["items"][0]["item_id"] == item
    final_text = current["items"][0]["blocks"][0]["text"]
    assert final_text in ("edit first fixture", "edit second fixture")
    assert paired_device.call("session", "queue", "remove", "--session", session, "--item", item)["command"]["status"] == "succeeded"
    code, results = paired_device.invoke("session", "queue", "edit", "--session", session, "--item", item, "late fixture", success=False)
    assert code != 0 and results[-1]["error"]["code"] == "not_found"
    assert paired_device.call("session", "queue", "list", "--session", session)["items"] == []
    scenario.model.release.set()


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


def test_native_queue_replay_and_digest(scenario, paired_device):
    """A replayed queue edit does not overwrite a later native edit; changed digest is rejected."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    item = paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"]
    receipt = paired_device.call("session", "queue", "edit", "--session", session, "--item", item, "replacement fixture")
    assert receipt["command"]["status"] == "succeeded"
    assert scenario.request("queue-edit-direct", sessionId=session, itemId=item)["accepted"]
    status, replay = scenario.replay_command(paired_device)
    assert status in (200, 202) and replay["commandId"] == receipt["command"]["command_id"]
    assert scenario.request("queue-read", sessionId=session)["items"][0]["laterText"]
    status, conflict = scenario.replay_command(paired_device, changed=True, include_conflict_code=True)
    assert status == 409 and conflict["code"] == "payload_digest_mismatch"
    assert scenario.request("queue-read", sessionId=session)["items"][0]["laterText"]
    scenario.model.release.set()


def test_native_queue_revocation(scenario, paired_device):
    """Revocation prevents queue read and mutation, leaving the native pending item unchanged."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    native = scenario.request("queue-read", sessionId=session)
    assert native["available"] and len(native["items"]) == 1
    item = native["items"][0]["id"]
    paired_device.sessions(scenario.host)
    assert paired_device.call("session", "queue", "list", "--session", session)["items"][0]["item_id"] == item
    paired_device.revoke()
    read_code, _ = paired_device.invoke("session", "queue", "list", "--session", session, success=False)
    edit_code, _ = paired_device.invoke("session", "queue", "remove", "--session", session, "--item", item, success=False)
    assert read_code != 0 and edit_code != 0
    assert scenario.request("queue-read", sessionId=session)["items"][0]["id"] == item
    scenario.model.release.set()


def test_native_queue_consumed_item_cannot_return(scenario, paired_device):
    """Once DSH asynchronously consumes a queued turn, a late remote edit cannot recreate it."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    initial = scenario.request("queue-read", sessionId=session)
    item = initial["items"][0]["id"]
    paired_device.sessions(scenario.host)
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)
    before = scenario.request("events", sessionId=session)["types"].count("user/message")
    assert before >= 2
    code, result = paired_device.invoke("session", "queue", "edit", "--session", session, "--item", item, "late fixture", success=False)
    assert code != 0 and result[-1]["error"]["code"] == "not_found"
    code, result = paired_device.invoke("session", "queue", "remove", "--session", session, "--item", item, success=False)
    assert code != 0 and result[-1]["error"]["code"] == "not_found"
    assert scenario.request("events", sessionId=session)["types"].count("user/message") == before
    assert paired_device.call("session", "queue", "list", "--session", session)["items"] == []


def test_native_queue_interrupt_retention(scenario, paired_device):
    """Interruption retains accepted queued work; a fresh read never implies a stop-and-clear action."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    initial = scenario.request("queue-read", sessionId=session)
    item = initial["items"][0]["id"]
    paired_device.sessions(scenario.host)
    def wait_succeeded(receipt):
        assert receipt["status"] in ("succeeded", "host_accepted")
        if receipt["status"] == "host_accepted":
            wait(lambda: paired_device.call("operation", "recover", receipt["request_id"])["status"] == "succeeded", timeout=15)

    wait_succeeded(paired_device.interrupt(session))
    # The source may consume the retained item as soon as the interrupt settles.
    # Check the exact identity in either source state instead of an event count.
    def retained_or_committed():
        observed = scenario.request("queue-retention-evidence", sessionId=session)
        return item in observed["committed"] or (observed["available"] and item in observed["queued"])

    wait(retained_or_committed, timeout=15)
    current = paired_device.call("session", "queue", "list", "--session", session)
    if current["available"] and any(entry["item_id"] == item for entry in current["items"]):
        code, values = paired_device.invoke("session", "queue", "remove", "--session", session, "--item", item, success=False)
        if code == 0:
            wait_succeeded(values[-1]["data"]["command"])
            assert all(entry["item_id"] != item for entry in paired_device.call("session", "queue", "list", "--session", session)["items"])
        else:
            assert values[-1]["error"]["code"] == "not_found"
            wait(lambda: item in scenario.request("queue-retention-evidence", sessionId=session)["committed"], timeout=15)
    else:
        wait(lambda: item in scenario.request("queue-retention-evidence", sessionId=session)["committed"], timeout=15)
    scenario.model.release.set()


def test_native_queue_order_and_promotion_guard(scenario, paired_device):
    """Native pending entries preserve order; promoting an already steering item is rejected."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    assert source["available"] and len(source["items"]) == 2
    source_ids = [item["id"] for item in source["items"]]
    assert len(set(source_ids)) == 2
    paired_device.sessions(scenario.host)
    remote = paired_device.call("session", "queue", "list", "--session", session)
    assert [item["item_id"] for item in remote["items"]] == source_ids
    assert all(item["placement"] == "QUEUED" for item in remote["items"])
    assert set(remote) == {"session_id", "available", "running", "items", "target"}
    assert remote["target"] == {"host_id": scenario.host, "session_id": session}
    assert all(set(item) == {"item_id", "placement", "delivery_id", "blocks", "actions"} for item in remote["items"])
    assert scenario.request("queue-promote", sessionId=session)["id"] == source_ids[0]
    promoted = paired_device.call("session", "queue","list","--session",session)
    by_id = {item["item_id"]:item for item in promoted["items"]}
    assert by_id[source_ids[0]]["placement"] == "STEERING"
    assert by_id[source_ids[1]]["placement"] == "QUEUED"
    assert "PROMOTE" not in by_id[source_ids[0]]["actions"]
    code, outcome = paired_device.invoke("session", "queue", "steer", "--session", session, "--item", source_ids[0], success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "conflict"
    after = scenario.request("queue-read", sessionId=session)
    assert len(after["items"]) == 2 and len({item["id"] for item in after["items"]}) == 2
    scenario.model.release.set()


def test_native_queue_idle_promotion_guard(scenario, paired_device):
    """A retained native item cannot be promoted when the turn is idle."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    item = source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    paired_device.interrupt(session)
    wait(lambda: not scenario.request("state", sessionId=session)["running"], timeout=15, process=scenario.native)
    after = scenario.request("queue-read", sessionId=session)
    assert any(entry["id"] == item for entry in after["items"])
    code, outcome = paired_device.invoke("session", "queue", "steer", "--session", session, "--item", item, success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "conflict"
    assert any(entry["id"] == item for entry in scenario.request("queue-read", sessionId=session)["items"])
    scenario.model.release.set()


def test_native_queue_wrong_session_scope(scenario, paired_device):
    """A queued item identity cannot mutate work in another native session."""
    first = scenario.create()
    second = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=first)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("start", sessionId=second)
    wait(lambda: scenario.model.calls >= 2, timeout=15, process=scenario.native)
    scenario.request("queue-add", sessionId=first)
    first_queue = scenario.request("queue-read", sessionId=first)
    scenario.request("queue-read", sessionId=second)
    item = first_queue["items"][0]["id"]
    paired_device.sessions(scenario.host)
    code, outcome = paired_device.invoke("session", "queue", "remove", "--session", second, "--item", item, success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "not_found"
    assert scenario.request("queue-read", sessionId=first)["items"][0]["id"] == item
    assert paired_device.call("session", "queue", "list", "--session", second)["items"] == []
    scenario.model.release.set()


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


def test_native_queue_cold_reconnect_and_receipt_recovery(scenario, paired_device):
    """After DSH restart, cold queue is unavailable and a confirmed receipt is never replayed."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    item = source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    receipt = paired_device.call("session", "queue", "edit", "--session", session, "--item", item, "replacement fixture")
    assert receipt["command"]["status"] == "succeeded"
    calls = scenario.model.calls
    scenario.native.close()
    scenario.start_native()
    source = scenario.request("queue-read", sessionId=session)
    assert not source["available"]
    paired_device.sessions(scenario.host)
    current = paired_device.call("session", "queue", "list", "--session", session)
    assert not current["available"] and current["items"] == []
    status, replay = scenario.replay_command(paired_device)
    assert status in (200, 202) and replay["commandId"] == receipt["command"]["command_id"]
    assert not scenario.request("queue-read", sessionId=session)["available"]
    assert scenario.model.calls == calls
    scenario.model.release.set()


def test_native_queue_invalid_edit_preserves_item(scenario, paired_device):
    """Whitespace and non-text queue replacements are rejected without changing source work."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    item = source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    code, outcome = paired_device.invoke("session", "queue", "edit", "--session", session, "--item", item, "  ", success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "invalid_argument"
    assert scenario.request("queue-invalid-nontext", sessionId=session, itemId=item)["rejected"]
    after = scenario.request("queue-read", sessionId=session)
    assert len(after["items"]) == 1 and after["items"][0]["id"] == item
    scenario.model.release.set()


def test_native_queue_capability_open_by_default(scenario, paired_device):
    """Queue reads and mutations are available to the CLI without a test-only capability switch."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    ids = scenario.request("queue-native-ids", sessionId=session)["ids"]
    assert len(ids) == 1
    paired_device.sessions(scenario.host)
    listed = paired_device.call("session", "queue", "list", "--session", session)
    assert listed["available"] and listed["items"][0]["item_id"] == ids[0]
    edited = paired_device.call("session", "queue", "edit", "--session", session, "--item", ids[0], "replacement fixture")
    assert edited["command"]["status"] == "succeeded"
    after_edit = scenario.request("queue-native-ids", sessionId=session)["ids"]
    assert after_edit == ids
    removed = paired_device.call("session", "queue", "remove", "--session", session, "--item", ids[0])
    assert removed["command"]["status"] == "succeeded"
    assert scenario.request("queue-native-ids", sessionId=session)["ids"] == []
    scenario.model.release.set()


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


def test_native_queue_splice_preserves_live_history_continuity(scenario, paired_device):
    """A live watch advances over queue splices and still receives the later committed answer."""
    session = scenario.create()
    paired_device.sessions(scenario.host)
    scenario.model.plan(hold=True)
    tail = scenario.tail(paired_device, session, baseline=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    item = source["items"][0]["id"]
    assert scenario.request("queue-remove-direct", sessionId=session, itemId=item)["accepted"]
    scenario.model.release.set()
    observed = events(scenario.finish_tail(tail))
    assert any(event.get("type") == "message" and event.get("role") == "ASSISTANT" for event in observed)
    # A fresh watch may emit an initial snapshot reset, never a later reset.
    assert all(index == 0 for index, event in enumerate(observed) if event.get("type") == "reset")


def test_native_queue_unknown_survives_restart(scenario, paired_device):
    """A lost queue-edit receipt stays unknown across DSH restart and is never resubmitted."""
    import sqlite3

    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    source=scenario.request("queue-read", sessionId=session)
    item=source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    scenario.request("arm-queue-receipt-loss")
    code, outcome = paired_device.invoke("session", "queue", "edit", "--session", session, "--item", item, "replacement fixture", success=False)
    assert code != 0 and outcome[-1]["error"]["code"] == "unknown"
    assert scenario.request("queue-read", sessionId=session)["items"][0]["fixtureText"]
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        row=db.execute("SELECT command_id, status FROM commands ORDER BY created_at DESC LIMIT 1").fetchone()
    assert row and row[1] == "unknown"
    calls=scenario.model.calls
    scenario.native.close()
    scenario.start_native()
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        recovered=db.execute("SELECT status FROM commands WHERE command_id=?",(row[0],)).fetchone()
    assert recovered == ("unknown",)
    assert scenario.request("count-queue-mutations")["armed"]
    status, receipt = scenario.replay_command(paired_device)
    assert status in (200,202) and receipt["commandId"] == row[0]
    assert scenario.request("queue-mutation-count")["calls"] == 0
    assert not scenario.request("queue-read", sessionId=session)["available"]
    assert scenario.model.calls == calls
    scenario.model.release.set()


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


def test_native_queue_interrupt_retains_all_pending(scenario, paired_device):
    """Interrupt preserves every accepted item as queued or source-committed, and withdrawal remains explicit."""
    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start",sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    for _ in range(4): scenario.request("queue-add",sessionId=session)
    before=scenario.request("queue-read",sessionId=session)
    ids={item["id"] for item in before["items"]}
    assert len(ids)==4
    paired_device.sessions(scenario.host)
    receipt=paired_device.interrupt(session)
    assert receipt["status"] in ("succeeded","host_accepted")
    if receipt["status"]=="host_accepted":
        wait(lambda: paired_device.call("operation", "recover",receipt["request_id"])["status"]=="succeeded",timeout=15)
    observation=scenario.request("queue-retention-evidence",sessionId=session)
    assert observation["available"]
    assert ids.issubset(set(observation["queued"])|set(observation["committed"]))
    remaining=ids.intersection(observation["queued"])
    assert remaining
    target=next(iter(remaining))
    removed=paired_device.call("session", "queue","remove","--session",session,"--item",target)
    command=removed["command"]
    assert command["status"] in ("succeeded","host_accepted")
    if command["status"] == "host_accepted":
        wait(lambda: paired_device.call("operation", "recover",command["request_id"])["status"] == "succeeded",timeout=15)
    after=scenario.request("queue-retention-evidence",sessionId=session)
    assert target not in after["queued"]
    assert (ids-{target}).issubset(set(after["queued"])|set(after["committed"]))
    scenario.model.release.set()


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


def test_native_queue_refresh_failure_keeps_receipt(scenario, paired_device):
    """A confirmed native edit remains successful if its next refresh fails, and a later refresh is current."""
    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start",sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add",sessionId=session)
    source=scenario.request("queue-read",sessionId=session)
    item=source["items"][0]["id"]
    paired_device.sessions(scenario.host)
    assert scenario.request("arm-queue-refresh-failure")["armed"]
    result=paired_device.call("session", "queue","edit","--session",session,"--item",item,"replacement fixture")
    assert result["command"]["status"] == "succeeded" and result["refresh"] == "unavailable"
    assert "replacement fixture" not in str(result)
    current=paired_device.call("session", "queue","list","--session",session)
    assert current["available"] and current["items"][0]["item_id"] == item
    assert scenario.request("queue-read",sessionId=session)["items"][0]["fixtureText"]
    scenario.model.release.set()


def test_native_queue_live_empty_and_cold_passive(scenario, paired_device):
    """An empty live queue is available, while cold reads neither activate a session nor claim emptiness."""
    session=scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start",sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    state=scenario.request("state",sessionId=session)
    assert state["active"] and state["running"]
    queue=scenario.request("queue-read",sessionId=session)
    assert queue["available"] and queue["items"] == []
    paired_device.sessions(scenario.host)
    remote=paired_device.call("session", "queue","list","--session",session)
    assert remote["available"] and remote["items"] == []
    scenario.model.release.set()
    scenario.wait_idle(session)
    calls=scenario.model.calls
    scenario.native.close()
    scenario.start_native()
    assert not scenario.request("state",sessionId=session)["active"]
    queue=scenario.request("queue-read",sessionId=session)
    assert not queue["available"] and queue["items"] == []
    paired_device.sessions(scenario.host)
    remote=paired_device.call("session", "queue","list","--session",session)
    assert not remote["available"] and remote["items"] == []
    assert not scenario.request("state",sessionId=session)["active"]
    assert scenario.model.calls == calls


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


def test_native_queue_targeted_removal(scenario, paired_device):
    """Withdrawing one occurrence keeps other work and committed conversation unchanged."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    scenario.request("queue-add", sessionId=session)
    scenario.request("queue-add", sessionId=session)
    source = scenario.request("queue-read", sessionId=session)
    identities = [item["id"] for item in source["items"]]
    assert len(identities) == 2 and len(set(identities)) == 2
    committed = [kind for kind in scenario.request("events", sessionId=session)["types"] if kind in ("user/message", "assistant/message")]
    fingerprint = scenario.request("queue-history-fingerprint", sessionId=session)
    paired_device.sessions(scenario.host)
    paired_device.observe_history(session)
    message_ids = scenario.cached(paired_device, session)[1]
    assert message_ids
    result = paired_device.call("session", "queue", "remove", "--session", session, "--item", identities[0])
    assert result["command"]["status"] == "succeeded"
    after = scenario.request("queue-read", sessionId=session)
    assert [item["id"] for item in after["items"]] == identities[1:]
    assert [kind for kind in scenario.request("events", sessionId=session)["types"] if kind in ("user/message", "assistant/message")] == committed
    paired_device.observe_history(session)
    assert scenario.cached(paired_device, session)[1] == message_ids
    assert scenario.request("queue-history-fingerprint", sessionId=session) == fingerprint
    scenario.model.release.set()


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


def test_native_delivery_unknown_survives_restart(scenario, paired_device):
    """After native acceptance and a lost reply, restart preserves unknown and does not resubmit."""
    import sqlite3

    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan()
    scenario.request("arm-delivery-receipt-loss")
    text = "synthetic lost reply"
    code, values = paired_device.invoke("session", "send", "--detach", session, text, success=False)
    code, outcome = paired_device.settle_detached_delivery(code, values[-1], session, text, None)
    assert code != 0
    assert outcome["error"]["code"] == "unknown"
    scenario.wait_idle(session)
    assert scenario.model.calls == 1
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        row = db.execute("SELECT command_id, status FROM commands ORDER BY created_at DESC LIMIT 1").fetchone()
    assert row and row[1] == "unknown"
    scenario.native.close()
    scenario.start_native()
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        recovered = db.execute("SELECT status FROM commands WHERE command_id=?", (row[0],)).fetchone()
    assert recovered == ("unknown",)
    status, receipt = scenario.replay_command(paired_device)
    assert status in (200, 202) and receipt["commandId"] == row[0]
    assert scenario.model.calls == 1


def test_native_delivery_receipt_identity_after_restart(scenario, paired_device):
    """A consumed native request identity and its confirmed Host receipt remain stable after restart."""
    import sqlite3

    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic initial")
    assert scenario.model.started.wait(timeout=15)
    queued = paired_device.send_confirmed(session, "synthetic queue")
    wait(
        lambda: queued["delivery_id"] in scenario.request("inbox-metadata", sessionId=session)["ids"],
        process=scenario.native,
    )
    scenario.model.release.set()
    scenario.wait_idle(session, assistant_count=2)
    assert scenario.request("delivery-event-identities", sessionId=session)["ids"].count(queued["delivery_id"]) == 1
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        receipt = db.execute("SELECT status, result_payload FROM commands WHERE command_id=?", (queued["command_id"],)).fetchone()
    assert receipt and receipt[0] == "succeeded" and receipt[1]
    calls = scenario.model.calls
    scenario.native.close()
    scenario.start_native()
    identities = scenario.request("delivery-event-identities", sessionId=session)["ids"]
    assert identities.count(queued["delivery_id"]) == 1
    with sqlite3.connect(scenario.directory / "plugin/state.sqlite") as db:
        restored = db.execute("SELECT status, result_payload FROM commands WHERE command_id=?", (queued["command_id"],)).fetchone()
    assert restored == receipt
    status, replay = scenario.replay_command(paired_device)
    assert status in (200, 202) and replay["commandId"] == queued["command_id"]
    assert scenario.model.calls == calls == 2


def test_native_queue_real_receipt_correlation(scenario, paired_device):
    """Native queue identities correlate to remote admission without claiming source origin."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("enable-delivery-for-test")
    scenario.request("start", sessionId=session)
    assert scenario.model.started.wait(timeout=15)
    assert scenario.request("queue-read", sessionId=session)["available"]
    paired_device.sessions(scenario.host)
    receipt = paired_device.send_confirmed(session, "synthetic queued", delivery="enqueue-after-run")
    assert receipt["status"] == "succeeded" and receipt["delivery_id"]
    queue=paired_device.call("session", "queue","list","--session",session)
    assert len(queue["items"]) == 1 and queue["items"][0]["delivery_id"] == receipt["delivery_id"]
    assert queue["items"][0]["item_id"] != receipt["delivery_id"]
    external=scenario.request("queue-add-external",sessionId=session)
    queue=paired_device.call("session", "queue","list","--session",session)
    assert len(queue["items"]) == 2 and queue["items"][1]["delivery_id"] == external["deliveryId"]
    scenario.model.release.set()


def test_native_start_if_idle_rejects_local_start_before_observation(scenario, paired_device):
    """A local start before the idle precheck is observed rejects before native remote submission."""
    session = scenario.create()
    scenario.model.plan(hold=True)
    scenario.request("arm-precheck-running-race")
    text = "synthetic remote attempt"
    code, output = paired_device.invoke(
        "session", "send", "--detach", session, "--delivery", "start-if-idle", text, success=False,
    )
    code, outcome = paired_device.settle_detached_delivery(
        code, output[-1], session, text, "start-if-idle"
    )
    assert code == 8 and outcome["error"]["code"] == "conflict"
    assert scenario.model.started.wait(timeout=15)
    assert scenario.model.calls == 1
    scenario.model.release.set()
    scenario.wait_idle(session)


def test_native_delivery_unknown_after_completion_race(scenario, paired_device):
    """A native delivery admitted after completion with a lost receipt remains unknown without replay."""
    scenario.request("enable-delivery-for-test")
    session = scenario.create()
    scenario.model.plan(hold=True)
    paired_device.send(session, "synthetic running")
    assert scenario.model.started.wait(timeout=15)
    scenario.request("arm-delivery-receipt-loss")
    scenario.request("arm-delivery-barrier")
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(
            paired_device.invoke, "session", "send", "--detach", session, "synthetic raced unknown", success=False,
        )
        try:
            wait(lambda: scenario.request("delivery-barrier-state")["entered"], timeout=10, process=scenario.native)
            scenario.model.release.set()
            scenario.wait_idle(session)
        finally:
            scenario.request("release-delivery-barrier")
        code, values = pending.result(timeout=20)
    code, outcome = paired_device.settle_detached_delivery(
        code, values[-1], session, "synthetic raced unknown", None
    )
    assert code != 0 and outcome["error"]["code"] == "unknown"
    scenario.wait_idle(session, assistant_count=2)
    calls = scenario.model.calls
    status, _receipt = scenario.replay_command(paired_device)
    assert status in (200, 202)
    assert scenario.model.calls == calls == 2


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
