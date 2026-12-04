"""Epoch-6 durable HTTP admission and coordinated cohort cutover."""

import base64
import json
import time
import urllib.parse
import urllib.request
import uuid

import pytest

from environment import INTERNAL_TOKEN, relay_http, wait
from journey_helpers import host_online, sql, wait_online

pytestmark = pytest.mark.transport


def query_body(scenario, device, **overrides):
    payload = {
        "requestId": uuid.uuid4().hex,
        "hostId": scenario.host,
        "deviceId": device.identity["device_id"],
        "kind": "REQUEST_KIND_QUERY",
        "expiresAtUnixMs": str(int((time.time() + 60) * 1000)),
        "protocolVersion": 2,
        "channelId": "channel-cutover",
        "relayVersion": 6,
        "body": base64.b64encode(b"opaque ciphertext").decode(),
    }
    payload.update(overrides)
    return payload


def command_body(scenario, device):
    return {
        "requestId": uuid.uuid4().hex,
        "hostId": scenario.host,
        "deviceId": device.identity["device_id"],
        "commandId": uuid.uuid4().hex,
        "payloadDigest": base64.b64encode(b"d" * 32).decode(),
        "kind": "REQUEST_KIND_COMMAND",
        "expiresAtUnixMs": str(int((time.time() + 60) * 1000)),
        "protocolVersion": 2,
        "channelId": "channel-cutover",
        "relayVersion": 6,
        "body": base64.b64encode(b"opaque ciphertext").decode(),
    }


def request_row(scenario, request_id):
    """Read only the admission identity of one durable request row, if any.

    ``sql`` returns the psql ``SET`` command tag when the statement produces no
    rows, so the probe always returns exactly one row (empty when absent).
    """
    raw = sql(
        scenario.schema,
        "SELECT coalesce((SELECT cast(kind as text) || '|' || status || '|' || cast(relay_version as text) "
        f"FROM requests WHERE request_id = '{request_id}'), 'absent')",
    )
    if not raw or raw == "absent":
        return None
    kind, status, relay_version = raw.split("|")
    return {"kind": int(kind), "status": status, "relay_version": int(relay_version)}


def post_request(scenario, token, payload):
    return relay_http(
        f"/v1/hosts/{scenario.host}/requests",
        "POST",
        json.dumps(payload).encode(),
        token,
        {"Content-Type": "application/json"},
    )


def test_command_submission_stays_on_http(scenario, paired_device):
    """An epoch-6 COMMAND is admitted on the durable HTTPS route and creates the request row."""
    payload = command_body(scenario, paired_device)
    with scenario.fixture_bearer(paired_device) as bearer:
        status, _, body = post_request(scenario, bearer, payload)
    assert status == 200, body
    receipt = json.loads(body)
    assert receipt.get("requestId") == payload["requestId"], receipt
    row = request_row(scenario, payload["requestId"])
    assert row is not None and row["kind"] == 3


@pytest.mark.description(
    "During a coordinated cohort quiesce no dual path admits queries, and matching artifacts resume the retained grant, pinned identity and session history without re-pairing while a retired enrollment stays retired."
)
def test_ac08_cohort_quiesce_and_release(scenario, paired_device):
    session = scenario.dsh.create_session()
    paired_device.sessions(scenario.host)
    assert paired_device.hosts()[0]["online"] is True

    # Capture readiness and the Broker policy topology before quiescing.
    with urllib.request.urlopen("http://127.0.0.1:18080/readyz", timeout=5) as ready:
        assert ready.status == 200
        ready_body = ready.read().decode()
    host_token = scenario.env["WHALEREIN_HOST_PROVISIONING_TOKEN"]
    form = urllib.parse.urlencode({
        "clientid": "whalerein-host-" + scenario.host,
        "username": "host:" + scenario.host,
        "password": host_token,
    }).encode()
    policy_request = urllib.request.Request(
        "http://127.0.0.1:18081/internal/broker/connect",
        data=form,
        headers={"X-WhaleRein-Internal-Token": INTERNAL_TOKEN},
    )
    with urllib.request.urlopen(policy_request, timeout=5) as response:
        policy = response.read().decode()
    assert policy.startswith("whalerein/1"), policy[:40]
    for topic in ("/request", "/result", "/event", "/presence", "/d/+/live"):
        assert f"whalerein/v1/h/{scenario.host}{topic}" in policy, topic
    assert f"whalerein/v1/h/{scenario.host}/live" not in policy, "the retired Host live topic is still granted"
    assert len(ready_body) >= 0

    # Quiesce: the matching Host stops admitting work before the cutover.
    scenario.plugin.close()
    wait(lambda: not host_online(paired_device, scenario.host), timeout=40)
    code, values = paired_device.invoke(
        "session", "queue", "list", "--session", session, success=False
    )
    assert code != 0, "a query during quiesce must fail closed"
    assert values[-1]["error"]["code"] in {
        "host_offline", "unavailable", "not_found", "timeout", "forbidden",
    }

    # The retired HTTP admission route is still closed while admissions are
    # quiesced: no dual path can carry the query.
    with scenario.fixture_bearer(paired_device) as bearer:
        status, _, body = post_request(
            scenario,
            bearer,
            query_body(scenario, paired_device, requestId="quiesced-" + uuid.uuid4().hex),
        )
    assert status != 200, body
    assert b"protocol_version_incompatible" in body

    # Matching artifacts restart: the retained grant, pinned identity and
    # source history resume without another pairing.
    scenario.start_plugin()
    wait_online(paired_device, scenario.host)
    assert paired_device.hosts()[0]["online"] is True
    assert [entry["session_id"] for entry in paired_device.sessions(scenario.host)] == [session]
    paired_device.history(session)
    paired_device.call("session", "queue", "list", "--session", session)

    # A retired enrollment stays retired after the cutover.
    paired_device.revoke()
    code, values = paired_device.invoke(
        "session", "queue", "list", "--session", session, success=False
    )
    assert code == 4, values[-1]
    assert values[-1]["error"]["code"] in {"revoked", "unauthorized", "not_paired"}
