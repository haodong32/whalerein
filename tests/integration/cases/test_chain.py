"""Independent CLI journeys through the real Linux product stack."""

import json
import re
import pytest

from environment import wait

pytestmark = pytest.mark.chain


def test_host_offline_presence_fails_fast_and_recovers_after_restart(
    rust_scenario, rust_paired_device
):
    """Access's 101 presence header and presence feed let Core detect an offline Host fast and recover on restart."""
    import time

    scenario, device = rust_scenario, rust_paired_device
    live = device.call("host", "status", "--host", scenario.host)
    assert live["connection"]["state"] == "connected", f"expected connected host status: {live}"

    # Stop the real Rust Host while Access stays up; wait until Access sees the
    # Host offline so the next client dial observes X-WhaleRein-Host-Online: 0.
    scenario.plugin.close()
    wait(
        lambda: any(
            host["host_id"] == scenario.host and not host["online"]
            for host in device.hosts()
        ),
        timeout=15,
        process=scenario.access,
    )

    started = time.monotonic()
    offline = device.call("host", "status", "--host", scenario.host)
    elapsed = time.monotonic() - started
    assert offline["connection"]["state"] == "offline", (
        f"expected offline host status: {offline}"
    )
    assert offline["connection"]["code"] == "host_offline", (
        f"expected host_offline code: {offline}"
    )
    assert elapsed < 3.0, (
        f"host status waited {elapsed:.2f}s instead of failing fast on the offline presence header"
    )

    # Restart the real Host and verify end-to-end status recovers to connected.
    scenario.start_plugin()
    wait(
        lambda: any(
            host["host_id"] == scenario.host and host["online"]
            for host in device.hosts()
        ),
        timeout=30,
        process=scenario.plugin,
    )
    recovered = device.call("host", "status", "--host", scenario.host)
    assert recovered["connection"]["state"] == "connected", (
        f"expected recovered host status: {recovered}"
    )


def test_invitation_directory_discloses_display_metadata_before_pairing(rust_scenario):
    """A valid invitation can discover the Host display name and OS family without creating a grant."""
    import urllib.parse

    from environment import http

    scenario = rust_scenario
    invitation = scenario.create_invitation()
    token = urllib.parse.parse_qs(urllib.parse.urlparse(invitation["pairingUri"]).query)["token"][0]
    directory = http(f"/v1/hosts/{scenario.host}/directory", token=token)
    assert directory["hostId"] == scenario.host
    assert directory["displayName"], "HostReady carried no display name"
    assert directory["osFamily"] == "Linux"
    # The directory read is not consumption: the same invitation still pairs.
    device = scenario.pair("directory-device", invitation=invitation["pairingUri"])
    assert device.sessions(scenario.host) == []


def test_self_status_answers_from_the_live_host(rust_scenario, rust_paired_device):
    """Service admission loss preserves the exact grant for a Host-authenticated status check."""
    import sqlite3
    from contextlib import closing

    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]
    grant = scenario.active_grant(device_id)
    assert grant and any(host["host_id"] == scenario.host for host in device.hosts())
    assert device.has_secret("device-identity")

    # Remove only the case-owned Access credential. The device retains its
    # signing identity, and the Rust Host still owns the original grant.
    with closing(sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"])) as db, db:
        removed = db.execute("DELETE FROM device_credentials WHERE device_id=?", (device_id,))
        assert removed.rowcount > 0

    def observed_status(expected):
        # Session admission runs the authenticated bootstrap check after an
        # Access rejection. The read-only Host directory deliberately skips it.
        code, values, stderr = device.invoke_captured(
            "--verbose", "session", "list", "--host", scenario.host, success=False,
        )
        if code != 4:
            return False
        assert values[-1]["error"]["code"] in {"revoked", "unauthorized", "forbidden"}
        # Core emits this stage only after verifying the paired Host's pin,
        # the exact grant and the fresh challenge in the encrypted response.
        for line in stderr.splitlines():
            if not line.startswith("{"):
                continue
            event = json.loads(line)
            if event.get("stage") == "self_status" and event.get("outcome") == expected:
                return True
        return False

    wait(lambda: observed_status("grant_active"), timeout=25)
    assert scenario.active_grant(device_id) == grant
    scenario.revoke_from_host(device)
    wait(lambda: not scenario.active_grant(device_id), timeout=25)
    wait(lambda: observed_status("grant_revoked"), timeout=25)
    assert device.has_secret("device-identity")


def test_pair(rust_scenario):
    """When an unpaired device accepts a valid invitation, its host-bound credentials authorize a session query."""
    import sqlite3

    scenario = rust_scenario
    device = scenario.pair()
    assert device.identity["device_id"]
    assert any(
        host.get("host_id", host.get("hostId")) == scenario.host
        for host in device.hosts()
    ), "Pairing did not authorize the invited host"
    assert device.sessions(scenario.host) == []
    # The Host grant identity crosses the real COMMIT ack and is durable on
    # both sides: Access keeps the confirmed outcome for retries and the Host's
    # peer row keeps the same committed grant. The session query above proves
    # the channel installed for that grant.
    with sqlite3.connect(scenario.env["WHALEREIN_DATABASE_PATH"]) as connection:
        access_grant = connection.execute(
            "SELECT grant_id, host_confirmed FROM pairing_outcomes WHERE device_id=?",
            (device.identity["device_id"],),
        ).fetchone()
    host_grant = scenario.active_grant(device.identity["device_id"])
    assert access_grant is not None and access_grant[1] == 1, "Access did not keep the confirmed outcome"
    assert host_grant, "Host did not store the committed grant"
    assert access_grant[0] == host_grant, "Access outcome and Host grant disagree"
    assert re.fullmatch(r"[0-9a-f]{32}", host_grant)


def is_native_user_input(message):
    # The RFC v1 projection keeps runtime/skill/time context out of the user
    # lane, so every committed user message is a submitted prompt.
    return message["role"] == "user"


def test_send(rust_scenario, rust_paired_device, rust_session_id):
    """A detached CLI send eventually records one user message in the native session."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    submission = device.send(session, "synthetic detached fixture")
    assert submission["receipt"]["status"] in ("received", "host_accepted", "succeeded")
    device.confirm_detached_delivery(submission, session, "synthetic detached fixture", None)
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    messages = scenario.request("session.history", session_id=native)["messages"]
    assert sum(map(is_native_user_input, messages)) == 1


def test_revoke(rust_scenario, rust_paired_device):
    """When the paired device is revoked, Access rejects its old token and authenticated remote
    session queries fail.
    """
    rust_paired_device.revoke()
    wait(rust_paired_device.cli_access_denied, timeout=25)
    assert rust_paired_device.sessions_exit(rust_scenario.host) != 0


# Attachment fixture helpers. The authority and this module share one
# deterministic byte rule; the expected file is rebuilt locally rather than
# trusting the relay's digest alone.
