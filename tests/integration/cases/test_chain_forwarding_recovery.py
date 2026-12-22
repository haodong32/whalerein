"""G12: a published command stays recoverable when Access loses Host confirmation.

The Access forwarding copy is an opaque status projection. Once it has been
published, losing the Host's acceptance or terminal result keeps it
``received`` through offline retries rather than finalizing it as
``host_offline``; a row without confirmation can still exhaust its retry budget
as ``unknown``. Neither state proves the command had no effect. The
authenticated Host journal remains the authority for the original terminal
outcome, and Core queries it without submitting the command again. A Host
rejection from a replayed request on a reconnected channel is pre-dispatch
evidence only and must never terminalize the ambiguous row as negative.
"""

import threading
import uuid

import pytest

from environment import wait
from forwarding_faults import AmbiguousHostRequestProxy, configure_requests
from journey_helpers import (
    host_online,
    pending_commands,
    restart_access,
    wait_online,
)

from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.chain

def _command_row(scenario, command):
    """Read the durable Access request copy for the sent command."""
    rows = scenario.query(
        "SELECT request_id,status,forward_state,forward_attempts,published_once,"
        "coalesce(error_code,0) FROM requests "
        f"WHERE kind=3 AND command_id='{command}' ORDER BY created_at, request_id"
    )
    if not rows:
        return None
    assert len(rows) == 1, (
        f"expected exactly one durable request row for command {command}, got {len(rows)}"
    )
    row = rows[0]
    return {
        "request_id": row[0], "status": row[1], "forward_state": row[2],
        "attempts": row[3], "published_once": row[4], "error_code": row[5],
    }


def _settled_command_row(scenario, command, timeout=30):
    """Wait until the ambiguous command row reaches a documented settled shape.

    Both shapes are legitimate: the fault proxy suppresses every Host→Access
    confirmation, so a row whose publish was never recorded exhausts its retry
    budget as ``unknown``, while a row with a recorded publish stays
    ``received`` in the ``published`` forward state until a later Host result
    settles it. A terminal negative status is never valid: it would contradict
    a possible source effect and block journal recovery.
    """
    def settled():
        row = _command_row(scenario, command)
        if row is None:
            return None
        # A terminal outcome is returned immediately so the caller's invariant
        # assertion reports the exact unexpected state instead of timing out.
        if row["status"] in {"rejected", "failed", "host_offline", "succeeded"}:
            return row
        # ``unknown`` is recorded only once the retry budget is exhausted
        # without any recorded publish.
        if row["status"] == "unknown":
            return row
        # An exhausted row that recorded one publish stays received/published.
        # Requiring the published state also skips the transient pending state
        # of an in-flight final claim.
        if (
            row["status"] == "received"
            and row["attempts"] >= 3
            and row["forward_state"] == "published"
        ):
            return row
        return None

    wait(settled, timeout=timeout)
    row = _command_row(scenario, command)
    assert row is not None
    return row


def _offline_retry_processed(scenario, command, request_id):
    """Advance the published row's retry time and wait for a real offline retry.

    Access has already confirmed the Host is offline, so this only models the
    elapsed retry interval; it does not rewrite the request status or publish
    on the request's behalf. A row that was published once must stay received
    while the Host is offline: reporting host_offline (never forwarded) would
    discard a later authenticated Host result.
    """
    row = _command_row(scenario, command)
    if row["attempts"] >= 2:
        assert row["status"] == "received", (
            "a published command was finalized as never forwarded after an offline retry"
        )
        assert row["published_once"] in (True, 1)
        return True
    scenario.sql(
        "UPDATE requests SET forward_after=(unixepoch()*1000) "
        f"WHERE request_id='{request_id}' AND status='received'",
    )
    return False


@pytest.mark.description(
    "A command published before Access loses its Host receipt is retried after the Host disconnects, and the original terminal outcome is recovered from the authenticated Host journal without a second source invocation."
)
def test_published_command_survives_offline_retry(rust_scenario, rust_paired_device, rust_session_id):
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    before = len(native_user_messages(scenario, native))
    command = uuid.uuid4().hex
    scenario.owner("drop_command_reply", command_id=command)
    outcome = {}

    def submit():
        outcome["send"] = paired_device.invoke(
            "session", "send", session, "--detach", "--operation-id", command,
            "published before disconnect fixture",
            success=False,
        )

    sender = threading.Thread(target=submit, daemon=True)
    sender.start()
    try:
        wait(lambda: _command_row(scenario, command) is not None, timeout=30)
        row = _command_row(scenario, command)
        request_id = row["request_id"]
        # The request was really published and executed once, while both the
        # Host acceptance and the terminal result were held away from Access.
        wait(
            lambda: (current := _command_row(scenario, command))["published_once"]
            and current["forward_state"] == "published",
            timeout=30,
        )
        row = _command_row(scenario, command)
        assert row["status"] == "received"
        assert row["attempts"] == 1
        assert row["error_code"] == 0
        wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=10, process=scenario.plugin)
        # DSH accepts session.send before its turn loop appends the user/message
        # event to session.history; wait for that async persistence under load.
        wait(lambda: len(native_user_messages(scenario, native)) >= before + 1, timeout=15)
        assert len(native_user_messages(scenario, native)) == before + 1

        # The Host disconnects before it can confirm the receipt. Access keeps
        # the published-but-still-received row until its retry becomes due.
        scenario.plugin.close()
        wait(lambda: host_online(paired_device, scenario.host) is False, timeout=40)
        wait(lambda: _offline_retry_processed(scenario, command, request_id), timeout=30)
        closed = _command_row(scenario, command)
        assert closed["status"] == "received"
        assert closed["forward_state"] in {"pending", "published"}
        assert closed["attempts"] >= 2
        assert closed["published_once"] in (True, 1)
        assert len(native_user_messages(scenario, native)) == before + 1
    finally:
        # A failed assertion must not leave the submitting CLI running.
        sender.join(timeout=90)

    assert not sender.is_alive(), "the submitting CLI did not settle after the offline copy"
    code, values = outcome["send"]
    assert code == 7 and values[-1]["error"]["code"] == "unknown"
    pending = pending_commands(paired_device)
    assert [entry["request_id"] for entry in pending] == [request_id]
    command_id = pending[0]["command_id"]
    assert command_id == command

    # Reconnect and deliver the authenticated original outcome through the real
    # Core command-recovery path; the source is asked only for its journal.
    scenario.start_plugin()
    wait_online(paired_device, scenario.host)
    recovered = paired_device.call("operation", "recover", request_id)["receipt"]
    assert recovered["command_id"] == command_id
    assert recovered["status"] == "succeeded"
    assert recovered.get("message_id")
    assert len(native_user_messages(scenario, native)) == before + 1
    assert pending_commands(paired_device) == []
    # Recovery established the business result through the authenticated Host
    # journal; the Access copy stayed received rather than being rewritten to
    # a misleading "never forwarded" outcome.
    assert _command_row(scenario, command)["status"] == "received"


@pytest.mark.description(
    "A command whose publish return is ambiguous settles without a terminal negative status (documented unknown or received-published) while its source effect happened once, and the authenticated Host journal still returns the original terminal outcome."
)
def test_ambiguous_publish_recovers_authenticated_outcome(rust_scenario, rust_paired_device, rust_session_id):
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    proxy = AmbiguousHostRequestProxy(scenario.host)
    try:
        configure_requests(
            scenario,
            ws_url=proxy.url,
            forward_interval="100ms",
            retry_interval="200ms",
            max_attempts=3,
        )
        restart_access(scenario)
        # The Host must dial through the fault proxy: its WebSocket URL comes
        # from the fixture environment, not from Access's advertised pairing
        # URL, so restarting the plugin is what actually puts the proxy on the
        # command path.
        scenario.plugin.close()
        scenario.start_plugin(ws_url=proxy.url)
        wait_online(paired_device, scenario.host)
        before = len(native_user_messages(scenario, native))
        command = uuid.uuid4().hex
        scenario.owner("drop_command_reply", command_id=command)
        code, values = paired_device.invoke(
            "session", "send", session, "--detach", "--operation-id", command,
            "ambiguous publish fixture",
            success=False,
        )
        assert code == 7 and values[-1]["error"]["code"] == "unknown"
        # The proxy suppresses every Host→Access confirmation after faulting,
        # so the Access copy is never terminalized by a racing retry rejection.
        # Both settled shapes are legitimate: an unproven row exhausts its retry
        # budget as ``unknown``, while a recorded publish keeps ``received`` in
        # the ``published`` forward state until a Host result settles it. Pin
        # each shape's own observable invariants instead of widening the status
        # assertion, so a regression to either shape fails loudly.
        row = _settled_command_row(scenario, command)
        assert row["status"] not in {"rejected", "failed", "host_offline"}, (
            f"an ambiguous command must never settle as a terminal negative: {row}"
        )
        # The store guard only degrades unproven rows: a recorded publish can
        # never be reported as unknown.
        if row["published_once"] in (True, 1):
            assert row["status"] != "unknown", f"published row degraded to unknown: {row}"
        if row["status"] == "unknown":
            assert row["published_once"] in (False, 0)
            assert row["forward_state"] == "none"
            assert row["error_code"] == 18  # whalerein.v1.ErrorCode.unavailable
            assert row["attempts"] == 3
        else:
            assert row["status"] == "received", f"unexpected settled row: {row}"
            assert row["published_once"] in (True, 1)
            assert row["forward_state"] == "published"
            assert row["error_code"] in (0, 18)
            assert row["attempts"] == 3
        request_id = row["request_id"]
        # The proxy forwarded at least one command publish to the Host before
        # losing its acknowledgement, so the source effect really happened.
        # Later retries cannot leak a Host rejection into a terminal Access
        # state.
        wait(lambda: len(native_user_messages(scenario, native)) >= before + 1, timeout=15)
        assert len(native_user_messages(scenario, native)) == before + 1
        assert proxy.faults >= 1
        pending = pending_commands(paired_device)
        assert [entry["request_id"] for entry in pending] == [request_id]
        command_id = pending[0]["command_id"]
        assert command_id == command

        proxy.disarm()
        # The fault proxy closes every Host connection that receives a replayed
        # command while armed, and the Hub uses bounded exponential reconnect
        # backoff for ordinary connection loss. Wait for the Host to reconnect
        # and report online before asking it for the authenticated journal.
        wait_online(paired_device, scenario.host, timeout=45)
        recovered = paired_device.call("operation", "recover", request_id)["receipt"]
        assert recovered["command_id"] == command_id
        assert recovered["status"] == "succeeded"
        assert recovered.get("message_id")
        assert len(native_user_messages(scenario, native)) == before + 1
        assert pending_commands(paired_device) == []
        # Recovery reads the authenticated Host journal; it does not rewrite
        # the Access copy into a terminal outcome it cannot prove.
        recovered_row = _command_row(scenario, command)
        assert recovered_row["status"] in {"unknown", "received"}
        assert recovered_row["status"] not in {"rejected", "failed", "host_offline"}
    finally:
        proxy.close()
