"""Two independent native Hosts and one authenticated Device."""

import pytest

from environment import wait
from native_creation_helpers import native_session_ids, public_session_ids, second_native_host, shared_session_alias
from native_history_helpers import wait_for_cached_window

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_two_native_hosts_colliding_session_ids_require_explicit_routing(rust_scenario, rust_paired_device):
    """A fixture alias collision requires Host selection even after restart or inventory failure."""
    scenario, device = rust_scenario, rust_paired_device
    native = "fixture-shared-session"
    with second_native_host(scenario, "second-native-routing", observe_source=True) as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        shared = shared_session_alias(scenario, other, device, native)
        assert device.call("status")["default_host"] == other.host
        (device.data_dir / "default-host.json").unlink()

        def ambiguous():
            code, values = device.invoke("session", "interrupt", shared, success=False)
            assert code == 8 and values[-1]["error"]["code"] == "conflict"

        ambiguous()
        for target, peer in ((scenario, other), (other, scenario)):
            peer_calls = peer.model.calls
            target.model.plan()
            result = device.call("session", "send", shared, "synthetic route", "--delivery", "start-if-idle",
                                 "--host", target.host, "--detach")
            assert result["target"] == {"host_id": target.host, "session_id": shared}
            sent = device.confirm_detached_delivery(result, shared, "synthetic route", "start-if-idle")
            assistant, = target.wait_for_assistant(native)
            target.wait_for_idle(native)
            assert target.model.calls == 1 and peer.model.calls == peer_calls

            scope = ("--host", target.host)
            assert "default_is_fallback" in device.call("session", "model", "get", shared, *scope)
            assert device.call("session", "queue", "list", shared, *scope)["session_id"] == shared
            assert device.call("session", "wait", shared, "--timeout", "3", *scope)["reason"] == "idle"
            assert device.call("session", "show", shared, *scope)["session"]["session_id"] == shared
            assert device.call("session", "question", "list", shared, *scope)["batches"] == []

            watch = device.start_watch("session", "watch", shared, *scope, "--once", "--timeout", "20")
            try:
                watch.wait_for_baseline(shared, host=target.host)
                wait_for_cached_window(device, target.host, shared, (sent["delivery_id"], assistant["data"]["message"]["id"]))
                assert target.request("session.send", session_id=native, request_id="routing-watch-turn",
                                      content="synthetic scoped watch")["outcome"] == "accepted"
                assert watch.wait_exit(timeout=20) == 0
                events = [value.get("data", {}).get("event", {}) for value in watch.values]
                assert any(event.get("type") in {"message", "preview"} for event in events)
                assert all(event["session"] == {"host_id": target.host, "session_id": shared} for event in events if event)
                target.wait_for_idle(native)
                assert peer.model.calls == peer_calls
            finally:
                watch.close()

        other.fail_next_inventory_read()
        # Trigger an actual source inventory read synchronously rather than
        # relying on ListSessions' 5-second background refresh debounce.
        assert not other.owner("refresh_inventory")["complete"]
        ambiguous()
        assert device.call("session", "wait", shared, "--timeout", "3", "--host", scenario.host)["reason"] == "idle"
        fork = device.call("session", "fork", shared, "--host", other.host)["lifecycle_receipt"]
        child = fork["session_id"]
        assert fork["parent_session_id"] == shared and child and child != shared
        assert public_session_ids(device, other) == {shared, child}
        assert public_session_ids(device, scenario) == {shared}
        assert len(native_session_ids(other)) == 2 and native_session_ids(scenario) == {native}
        code, values = device.invoke("session", "interrupt", shared, "--host", "fixture-unauthorized", success=False)
        assert code != 0 and values[-1]["error"]["code"] == "not_found"

        scenario.restart_source()
        other.restart_source()
        ambiguous()
        other.revoke_from_host(device)
        wait(lambda: other.host not in {row["host_id"] for row in device.hosts()}, timeout=20)
        code, values = device.invoke("session", "interrupt", shared, "--host", other.host, success=False)
        # The CLI can observe the revoked grant through its cached route or
        # through a refreshed inventory in which the Host is no longer visible.
        assert code != 0
        assert values[-1]["error"]["code"] in {
            "not_found", "forbidden", "revoked", "unauthorized", "unavailable", "host_offline", "authority_closed",
        }
        assert not other.active_grant(device.identity["device_id"])
        assert device.send_confirmed(shared, "synthetic route after scoped revoke", delivery="start-if-idle")["status"] == "succeeded"
