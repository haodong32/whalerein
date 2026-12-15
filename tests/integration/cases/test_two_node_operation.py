"""Operations and ciphertext routing through two Access nodes on a shared case database."""
import base64
import hashlib
import json
import urllib.error
import urllib.request
import pytest
from environment import Process, RelayDirectory, wait
import ws_lane

pytestmark = pytest.mark.chain

# The first node keeps its public listener on 18080 and its WebSocket listener
# on 18082; the second node needs its own free public port.
NODE_B = 18086
NODE_A_OWNER = "node-integration"
NODE_B_OWNER = "node-b-integration"


def second_node(model, owner=None):
    """Start a second Access node on the same database as the first.

    Only the listeners change. The database path and the admin and provisioning
    tokens stay shared, so the two processes are front ends of one region rather
    than two regions.

    When ``owner`` is given the second node gets its own storage root and
    owner/node identity. It is then a genuinely different owner in the same
    region: it can store its own objects but must refuse another owner's
    route. Its cleanup and reconciliation stay at their configured cadence:
    maintenance is owner-scoped, so it must never fence the first node's rows.
    """
    directory = model.directory / 'node-b'
    directory.mkdir()
    config = directory / 'access-b.yaml'
    text = model.config.read_text()
    # Replace through a placeholder: the public listener moves onto the port the
    # first node uses for WebSocket, so a chained replace would rewrite the new
    # public port again and collide with the second node's own WS listener.
    text = text.replace('127.0.0.1:18080', '127.0.0.1:__NODE_B_PUBLIC__')
    text = text.replace('127.0.0.1:18081', '127.0.0.1:18084')
    text = text.replace('127.0.0.1:18082', '127.0.0.1:18085')
    text = text.replace('__NODE_B_PUBLIC__', str(NODE_B))
    if owner is not None:
        root = directory / 'payloads'
        root.mkdir()
        rewritten = []
        for line in text.splitlines():
            if line.startswith('  root_dir:'):
                line = '  root_dir: ' + json.dumps(str(root))
            elif line.startswith('  node_id:'):
                line = f'  node_id: "{owner}"'
            elif line.startswith('  owner_id:'):
                line = f'  owner_id: "{owner}"'
            rewritten.append(line)
        text = '\n'.join(rewritten) + '\n'
    config.write_text(text)
    node = Process(['/workspace/.verification/bin/whalerein-access', '--config', str(config)],
                   directory, model.env)
    model.processes.append(node)
    return node


def _dump_lane_error(which, error):
    try:
        from pathlib import Path as _Path
        reports = _Path('/reports')
        if reports.is_dir():
            (reports / f'ws-lane-{which}.txt').write_text(str(error), encoding='utf-8')
    except OSError:
        pass


def await_ready(node):
    try:
        wait(lambda: status_at(NODE_B, '/readyz') == 200, process=node)
    except Exception:
        try:
            from pathlib import Path as _Path
            node.output.flush()
            node.output.seek(0)
            reports = _Path('/reports')
            if reports.is_dir():
                (reports / 'node-b.log').write_text(node.output.read(), encoding='utf-8')
        except (OSError, ValueError):
            pass
        raise


def status_at(port, path):
    request = urllib.request.Request(f'http://127.0.0.1:{port}{path}')
    try:
        with urllib.request.urlopen(request, timeout=3) as response:
            return response.status
    except (OSError, urllib.error.URLError):
        return None


def read_at(port, path, token):
    request = urllib.request.Request(
        f'http://127.0.0.1:{port}{path}',
        headers={'Authorization': 'Bearer ' + token})
    with urllib.request.urlopen(request, timeout=5) as response:
        return response.status, json.load(response)


def ciphertext(size, seed=0):
    return bytes((seed + index * 13) & 0xFF for index in range(size))


def header(headers, name):
    for key, value in headers.items():
        if key.lower() == name.lower():
            return value
    raise AssertionError(f'missing relay response header {name}')


def error(payload):
    try:
        return json.loads(payload)
    except (TypeError, ValueError):
        return {}


def directory_at(port):
    return RelayDirectory(origin=f'http://127.0.0.1:{port}')


def reserve_at(directory, token, scenario, device, payload, **overrides):
    scope = {
        "host_id": scenario.host,
        "device_id": device.identity["device_id"],
        "channel_id": "channel-two-node",
        "purpose": "PAYLOAD_PURPOSE_RESULT",
        "ciphertext": payload,
    }
    scope.update(overrides)
    return directory.reserve(token, **scope)


def store_at(directory, token, scenario, device, payload, *, owner_node=None, **overrides):
    status, _, body = reserve_at(
        directory, token, scenario, device, payload,
        owner_node=owner_node, **overrides,
    )
    assert status == 200, body
    reservation = json.loads(body)
    status, _, body = directory.upload(
        token, reservation, payload, owner_node=owner_node)
    assert status == 204, body
    status, _, body = directory.finish(
        token, reservation["objectId"], payload, owner_node=owner_node)
    assert status == 200, body
    return reservation, json.loads(body)


def assert_exact(status, headers, body, payload):
    assert status == 200
    assert body == payload
    assert int(header(headers, 'Content-Length')) == len(payload)
    expected = 'sha-256=' + base64.b64encode(hashlib.sha256(payload).digest()).decode()
    assert header(headers, 'Digest') == expected
    assert int(header(headers, 'WhaleRein-Object-Expires-At-Unix-Ms')) > 0


def assert_refused(status, body, payload):
    assert status != 200, body
    assert body != payload


def test_second_node_serves_the_operation_recorded_by_the_first(rust_scenario, rust_paired_device, rust_session_id):
    """A request admitted through one node reports the same status through the other."""
    scenario, device = rust_scenario, rust_paired_device
    # The first node admits the command. Start its peer before comparing
    # the same durable receipt through the two independent WebSocket lanes.
    request_id = device.send_confirmed(
        rust_session_id, "synthetic two-node command", delivery="start-if-idle",
    )["request_id"]
    node = second_node(scenario)
    await_ready(node)
    with scenario.fixture_bearer(device) as token:
        status, hosts = read_at(NODE_B, '/v1/hosts', token)
    assert status == 200
    assert scenario.host in {row['hostId'] for row in hosts['hosts']}
    device_id = device.identity["device_id"]
    with scenario.fixture_bearer(device) as token:
        try:
            first_status, first_body = ws_lane.read(
                'ws://127.0.0.1:18082/v1/ws', token, request_id,
                host_id=scenario.host, device_id=device_id,
            )
        except Exception as error:
            _dump_lane_error('first', error)
            raise
        try:
            second_status, second_body = ws_lane.read(
                'ws://127.0.0.1:18085/v1/ws', token, request_id,
                host_id=scenario.host, device_id=device_id,
            )
        except Exception as error:
            _dump_lane_error('second', error)
            raise
    assert first_status == second_status == 200
    assert first_body['status'] == second_body['status']


@pytest.mark.storage
@pytest.mark.relay_directory
def test_two_node_ac09_attachment_part_round_trips(rust_scenario, rust_paired_device):
    """A 1 MiB attachment-part object crosses the two-node path with exact bytes and digest."""
    scenario, device = rust_scenario, rust_paired_device
    node = second_node(scenario)
    await_ready(node)
    payload = ciphertext(1024 * 1024, 7)
    assert len(payload) > 64 * 1024
    first = directory_at(18080)
    second = directory_at(NODE_B)
    with scenario.fixture_bearer(device) as token:
        reservation, stored = store_at(
            first, token, scenario, device, payload,
            channel_id='channel-attachment',
            purpose='PAYLOAD_PURPOSE_ATTACHMENT_PART',
            part_id='part-1',
        )
        assert stored['purpose'] == 'PAYLOAD_PURPOSE_ATTACHMENT_PART'
        assert int(stored['ciphertextBytes']) == len(payload)
        status, headers, body = second.fetch(token, reservation['objectId'])
        assert_exact(status, headers, body, payload)
        assert len(body) == 1024 * 1024
        status, _, body = second.delete(token, reservation['objectId'])
        assert status == 200, body
        assert json.loads(body)['cancelled'] is True
        status, _, body = second.fetch(token, reservation['objectId'])
        assert status in {404, 410}, body
        assert_refused(status, body, payload)

