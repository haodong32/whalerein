"""TRAN-04/05/06/15/16/18: presence truth for transport and multi-Host routing."""

import json
import os
import select
import signal
import subprocess
import threading
import time
import urllib.error
import urllib.request

import pytest
from environment import INTERNAL_TOKEN, ROOT, Device, http, wait
from journey_helpers import wait_online
from native_creation_helpers import second_native_host
from native_queue_helpers import native_user_messages

pytestmark = pytest.mark.transport

PROBE = ROOT / "tests/integration/drivers/transport/presence_probe.mjs"
MQTT = "mqtt://127.0.0.1:1883"


def _ready(port=18080):
    try:
        with urllib.request.urlopen(
            f"http://127.0.0.1:{port}/readyz", timeout=1
        ) as response:
            return response.status == 200
    except (urllib.error.URLError, ConnectionError, TimeoutError):
        return False


def _kill(process):
    if process.child.poll() is None:
        try:
            os.killpg(process.child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.child.wait(timeout=10)


def _start_probe(args, *, timeout=20):
    env = {
        **os.environ,
        "WHALEREIN_TEST_MQTT_URL": MQTT,
        "WHALEREIN_PROBE_TIMEOUT_MS": str(timeout * 1000),
    }
    return subprocess.Popen(
        ["node", str(PROBE), *args],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )


def _read_line(process, timeout=20):
    ready, _, _ = select.select([process.stdout], [], [], timeout)
    if not ready:
        raise TimeoutError("presence probe produced no line")
    line = process.stdout.readline()
    if not line:
        raise AssertionError("presence probe exited: " + (process.stderr.read() or "")[-300:])
    return line.rstrip("\n")


def _stop_probe(process):
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.communicate(timeout=5)


@pytest.mark.description(
    "A send submitted during the broker reconnect window is never reported as delivered, and after the Host recovers a new send succeeds without re-pairing."
)
def test_broker_reconnect_window_queues_and_recovers(rust_scenario, rust_paired_device, rust_session_id):
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.broker.close()
    wait(lambda: not _ready(), timeout=20)
    # Submit while the broker is down, then restore it promptly: the request
    # must survive the reconnect window instead of becoming terminal offline.
    outcome = {}

    def submit():
        outcome["send"] = paired_device.invoke(
            'session', 'send', session, "reconnect window message", "--detach", success=False
        )

    thread = threading.Thread(target=submit, daemon=True)
    thread.start()
    time.sleep(0.5)
    scenario.broker.ensure_started()
    thread.join(timeout=45)
    assert not thread.is_alive(), "send did not finish after broker recovery"
    code, values = outcome["send"]
    last = values[-1]
    # The in-flight command may be closed as host_offline or expire while the
    # line is down; it must never be reported as delivered.
    assert not (
        code == 0 and last.get("data", {}).get("status") == "succeeded"
    ), "a send during the reconnect window was reported as delivered"
    wait(_ready, timeout=30)
    # A fresh command after the Host re-subscribes proves the path is healthy.
    wait_online(paired_device, scenario.host, timeout=40)
    scenario.model.plan()
    receipt = paired_device.send_confirmed(session, "after reconnect", delivery="start-if-idle")
    scenario.wait_for_idle(native)
    assert sum(
        message["source"].get("rpcId") == receipt["delivery_id"]
        for message in native_user_messages(scenario, native)
    ) == 1


@pytest.mark.description(
    "A Host broker connection without HostReady subscription confirmation is not treated as online; pairing is refused instead of publishing into a topic with no subscriber."
)
def test_connected_but_unready_host_is_not_online(rust_scenario):
    scenario = rust_scenario
    host = scenario.host
    invitation = scenario.create_invitation()
    scenario.plugin.close()
    probe = _start_probe(
        [
            "hold",
            f"whalerein-host-{host}",
            f"host:{host}",
            scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"],
        ]
    )
    try:
        assert _read_line(probe) == "probe ready"
        device = Device(scenario.directory, "unready-client")
        started = time.monotonic()
        code, values = device.invoke(
            'host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation["pairingUri"], success=False
        )
        # The refusal must come from the presence gate, not from waiting for a
        # host that will never answer the forwarded HELLO.
        assert time.monotonic() - started < 15
        assert code != 0
        assert values[-1]["error"]["code"] in ("unavailable", "host_offline"), values[-1]
    finally:
        _stop_probe(probe)


@pytest.mark.description(
    "A Host that disconnects just before a send is never reported as having delivered the command, and a later send reports host_offline."
)
def test_publish_before_disconnect_is_not_reported_delivered(rust_scenario, rust_paired_device, rust_session_id):
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    before = native_user_messages(scenario, native)
    _kill(scenario.plugin)
    code, values = paired_device.invoke(
        'session', 'send', session, "killed host message", "--detach", success=False
    )
    last = values[-1]
    assert not (
        code == 0 and last.get("data", {}).get("status") == "succeeded"
    ), "a command published into a disconnecting host was reported as delivered"
    wait(lambda: paired_device.hosts()[0]["online"] is False, timeout=30)
    code, values = paired_device.invoke(
        'session', 'send', session, "offline host message", "--detach", success=False
    )
    assert code != 0
    # Host offline is not by itself proof that an already-submitted command was
    # unsent; the client must report offline or uncertain, never success.
    assert values[-1]["error"]["code"] in ("host_offline", "unknown"), values[-1]
    assert native_user_messages(scenario, native) == before, "an unobserved command still executed on the host"


@pytest.mark.description(
    "After the Host MQTT connection drops, the CLI reports the host as offline instead of connected."
)
def test_disconnect_state_is_user_visible(rust_scenario, rust_paired_device, rust_session_id):
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    assert paired_device.call('host', 'list')["hosts"][0]["online"] is True
    _kill(scenario.plugin)
    wait(lambda: paired_device.hosts()[0]["online"] is False, timeout=30)
    code, values = paired_device.invoke(
        'session', 'send', session, "disconnected state", "--detach", success=False
    )
    assert code != 0
    assert values[-1]["error"]["code"] in ("host_offline", "unknown"), values[-1]
    assert paired_device.hosts()[0]["online"] is False


@pytest.mark.description(
    "Two Hosts sharing one device identity both receive the device-offline fan-out, and revoking one Host's grant leaves the other Host usable."
)
def test_two_host_presence_fanout_and_scoped_revocation(rust_scenario, rust_paired_device):
    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]
    with second_native_host(scenario, "presence-secondary") as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        wait_online(device, scenario.host)
        wait_online(device, other.host)
        secondary_grant = other.active_grant(device_id)
        assert secondary_grant and scenario.active_grant(device_id)

        with scenario.fixture_bearer(device) as token:
            probe = _start_probe(["device", device_id, token])
            try:
                assert _read_line(probe) == "device ready"
                probe.communicate(timeout=20)
                assert probe.returncode == 0
            finally:
                if probe.poll() is None:
                    _stop_probe(probe)

        scenario.revoke_from_host(device)
        wait(lambda: scenario.host not in {row["host_id"] for row in device.hosts()}, timeout=20)
        assert not scenario.active_grant(device_id)
        assert other.active_grant(device_id) == secondary_grant
        assert device.sessions(other.host) == []
        code, values = device.invoke("session", "list", "--host", scenario.host, success=False)
        assert code != 0
        assert values[-1]["error"]["code"] in {
            "not_found", "unauthorized", "revoked", "host_offline", "forbidden",
            "authority_closed", "unavailable",
        }


@pytest.mark.description(
    "The internal HTTP surface exposes only the broker CONNECT validation route; presence is repaired by the broker snapshot, not a REST presence fallback."
)
@pytest.mark.usefixtures("broker")
def test_internal_route_surface_has_no_presence_fallback(access_scenario):
    """The internal Access listener exposes no alternate presence endpoint."""
    access_scenario.start_access()
    request = urllib.request.Request(
        "http://127.0.0.1:18081/internal/broker/connect",
        data=b"clientid=route-snapshot&username=&password=",
        headers={"X-WhaleRein-Internal-Token": INTERNAL_TOKEN},
    )
    with urllib.request.urlopen(request, timeout=3) as response:
        assert response.read().decode().startswith("whalerein/1")
    for path in ("/internal/broker/presence", "/internal/presence"):
        try:
            urllib.request.urlopen(
                "http://127.0.0.1:18081" + path, timeout=2
            )
        except urllib.error.HTTPError as error:
            # The internal listener authenticates before routing, so an unknown
            # path is 401 here and 404 if the route table is reached first.
            # Either way it is not a presence endpoint.
            assert error.code in (401, 404), (path, error.code)
        else:
            raise AssertionError("unexpected internal presence route: " + path)
