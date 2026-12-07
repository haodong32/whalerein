"""Revocation reaches a Host that was disconnected when the grant was revoked."""
import select
import socket
import socketserver
import threading

import pytest
from environment import http, wait
from journey_helpers import wait_online

pytestmark = pytest.mark.__getattr__("native-dsh")


def grant_state(scenario, device_id):
    return scenario.sql(
        f"SELECT revoked_at IS NULL, replayed_at IS NOT NULL FROM grants "
        f"WHERE host_id='{scenario.host}' AND device_id='{device_id}'"
    )


def revoked_token_is_rejected(token):
    with pytest.raises(RuntimeError, match="HTTP (401|403)"):
        http("/v1/hosts", token=token)


class HostMqttRelay:
    """Loopback TCP relay for one Host's MQTT connection."""

    def __init__(self):
        self._lock = threading.Lock()
        self._online = True
        self._connections = set()
        relay = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                relay._forward(self.request)

        self._server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever)
        self._thread.start()

    def set_online(self, online):
        with self._lock:
            self._online = online
            if not online:
                for pair in self._connections:
                    for endpoint in pair:
                        try:
                            endpoint.shutdown(socket.SHUT_RDWR)
                        except OSError:
                            pass

    def _forward(self, client):
        client.settimeout(3)
        with self._lock:
            if not self._online:
                return
        try:
            with socket.create_connection(("127.0.0.1", 1883), timeout=3) as upstream:
                pair = (client, upstream)
                with self._lock:
                    if not self._online:
                        return
                    self._connections.add(pair)
                try:
                    while True:
                        readable, _, _ = select.select(pair, [], [])
                        for endpoint in readable:
                            chunk = endpoint.recv(65536)
                            if not chunk:
                                return
                            destination = upstream if endpoint is client else client
                            destination.sendall(chunk)
                finally:
                    with self._lock:
                        self._connections.remove(pair)
        except OSError:
            # Socket closure is the fault this relay is testing.
            return

    def close(self):
        self.set_online(False)
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)
        assert not self._thread.is_alive(), "Host MQTT relay did not stop"


@pytest.fixture
def host_mqtt_relay():
    relay = HostMqttRelay()
    try:
        yield relay
    finally:
        relay.close()


def revoke_while_offline(scenario, device, relay, revoke):
    device_id = device.identity["device_id"]
    observer = scenario.pair("revocation-observer")
    source, host = scenario.source_process, scenario.plugin
    with scenario.fixture_bearer(device) as token:
        assert grant_state(scenario, device_id) == (1, 0)
        assert scenario.active_grant(device_id)
        relay.set_online(False)
        try:
            wait_online(observer, scenario.host, online=False, timeout=30)
            assert http("/readyz")
            revoke()
            wait(lambda: grant_state(scenario, device_id) == (0, 0), timeout=30)
            revoked_token_is_rejected(token)
            assert source.child.poll() is None and host.child.poll() is None
        finally:
            relay.set_online(True)

        wait_online(observer, scenario.host, timeout=60)
        wait(lambda: grant_state(scenario, device_id) == (0, 1), timeout=60)
        wait(lambda: not scenario.active_grant(device_id), timeout=30)
        assert scenario.source_process is source and scenario.plugin is host
        assert source.child.poll() is None and host.child.poll() is None
        revoked_token_is_rejected(token)


@pytest.mark.description(
    "A device revocation committed while the Host is offline replays on reconnect, "
    "clears the Host peer and leaves the old token rejected"
)
def test_device_revocation_while_host_offline_replays_on_reconnect(
    rust_scenario, rust_paired_device, host_mqtt_relay
):
    revoke_while_offline(rust_scenario, rust_paired_device, host_mqtt_relay, rust_paired_device.revoke)


@pytest.mark.description(
    "A Host-signed revocation submitted while the Host has no broker session is "
    "accepted, queued and replayed when the Host reconnects"
)
def test_host_signed_revocation_while_disconnected_is_queued(
    rust_scenario, rust_paired_device, host_mqtt_relay
):
    revoke_while_offline(
        rust_scenario, rust_paired_device, host_mqtt_relay,
        lambda: rust_scenario.revoke_from_host(rust_paired_device),
    )
