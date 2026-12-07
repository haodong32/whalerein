"""Shared helpers for the JRNY cross-component journeys.

The cases in `cases/test_journeys*.py` exercise multi-step operator journeys.
Keeping the process, proxy, clock and database controls here leaves the case
bodies focused on the user-visible decision and expected outcome.

Nothing here exports message bodies, tokens or private keys. Proxy and browser
probes report only bounded stage codes and public identities.
"""

import json
import os
import signal
import sqlite3
import subprocess
import threading
import urllib.parse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from access_environment import DATABASE_BY_SCHEMA
from environment import wait

# --- PostgreSQL facts -------------------------------------------------------


def sql(schema, statement):
    """Run one statement against the case database and return its first value.

    The runtime backend is node-local SQLite. A schema registered by the Access fixture
    is resolved to its database file; an unregistered schema keeps the legacy
    PostgreSQL path for historical cases that still own one.
    """
    path = DATABASE_BY_SCHEMA.get(schema)
    if path:
        translated = (
            statement.replace("now() - interval '25 hours'", "(unixepoch()*1000 - 90000000)")
            .replace("now()", "(unixepoch()*1000)")
        )
        with sqlite3.connect(path) as connection:
            row = connection.execute(translated).fetchone()
        return "" if row is None else str(row[0]) if len(row) == 1 else row
    result = subprocess.run(
        [
            "psql",
            "-h",
            "127.0.0.1",
            "-p",
            "55432",
            "-U",
            "postgres",
            "-d",
            "whalerein_test",
            "-tAc",
            f"SET search_path TO {schema}; {statement}",
        ],
        check=True,
        capture_output=True,
        text=True,
        timeout=10,
    )
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    return lines[-1] if lines else ""


def live_grants(schema, device_id):
    return int(
        sql(
            schema,
            "SELECT count(*) FROM grants "
            f"WHERE device_id='{device_id}' AND revoked_at IS NULL",
        )
    )


def row_count(schema, table):
    return int(sql(schema, f"SELECT count(*) FROM {table}"))


def rewind_for_next_day(schema):
    """Move every retained record 25 hours into the past.

    A real overnight gap is not schedulable in the suite. Rewinding the
    persisted expiry/creation times exercises the same 24 hour retention and
    recovery code on the next Access start without weakening it.
    """
    sql(
        schema,
        "UPDATE requests SET expires_at = now() - interval '25 hours', "
        "created_at = now() - interval '25 hours'",
    )
    sql(
        schema,
        "UPDATE pairing_tokens SET expires_at = now() - interval '25 hours', "
        "created_at = now() - interval '25 hours'",
    )


# --- host presence ----------------------------------------------------------


def host_online(device, host):
    """Read one Host's presence, or None while the listing itself is unavailable."""
    try:
        rows = device.hosts()
    except (AssertionError, RuntimeError, TimeoutError):
        return None
    return next((row["online"] for row in rows if row["host_id"] == host), None)


def wait_online(device, host, online=True, timeout=30):
    wait(lambda: host_online(device, host) is online, timeout=timeout)


# --- invitations and pairing interruption ----------------------------------


def rewrite_invitation(uri, access_url):
    parts = urllib.parse.urlsplit(uri)
    query = dict(urllib.parse.parse_qsl(parts.query))
    query["access"] = access_url
    return urllib.parse.urlunsplit(parts._replace(query=urllib.parse.urlencode(query)))


def committed_pairing_reply(claim, status, payload):
    """Distinguish a v2 commit result from the initial pending-approval FINISH."""
    if status != 200 or claim.get("phase") not in {"PAIRING_PHASE_FINISH", "PAIRING_PHASE_STATUS"}:
        return False
    result = json.loads(payload)
    return result.get("status") == "PAIRING_CLAIM_STATUS_COMMITTED" and bool(result.get("deviceToken"))


class PairingInterruption:
    """Loopback proxy that can lose one pairing claim reply.

    `drop_at="hello"` models a disconnect before any grant commit; the original
    invitation is not consumed. `drop_at="finish"` models a committed pairing
    whose reply never reached the client, which must then resume the retained
    FINISH instead of pairing again. `drop_at="status"` holds the first commit
    opportunity by discarding each STATUS request before it reaches Access.
    """

    def __init__(self, drop_at=None, listen_port=0, upstream_port=18080, *, observe_request=None, observe_response=None):
        self.drop_at = drop_at
        self.upstream_port = upstream_port
        self.lost = threading.Event()
        self.errors = []
        self.blocked_claim = None
        self.claim_responses = {}
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                return

            def forward(self):
                upstream = HTTPConnection("127.0.0.1", owner.upstream_port, timeout=25)
                try:
                    length = int(self.headers.get("Content-Length", "0") or "0")
                    body = self.rfile.read(length)
                    headers = {
                        key: value
                        for key, value in self.headers.items()
                        if key.lower() not in {"host", "connection"}
                    }
                    claim = {}
                    if self.path == "/v1/pairing/claims":
                        try:
                            claim = json.loads(body)
                        except ValueError:
                            pass
                    phase = claim.get("phase")
                    if observe_request is not None:
                        observe_request(self.command, self.path, body, self.headers)
                    if owner.drop_at == "status" and phase == "PAIRING_PHASE_STATUS":
                        owner.blocked_claim = claim["claimId"]
                        owner.lost.set()
                        self.close_connection = True
                        return
                    upstream.request(self.command, self.path, body, headers)
                    response = upstream.getresponse()
                    payload = response.read()
                    if phase:
                        owner.claim_responses[phase] = response.status
                    if observe_response is not None:
                        observe_response(self.path, response.status, payload)
                    drops = (
                        response.status == 200
                        and owner.drop_at == "hello"
                        and phase == "PAIRING_PHASE_HELLO"
                    ) or (
                        owner.drop_at == "finish"
                        and committed_pairing_reply(claim, response.status, payload)
                    )
                    if drops:
                        # The request reached Access; only the reply is lost.
                        owner.lost.set()
                        self.close_connection = True
                        return
                    self.send_response(response.status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                except (ConnectionError, OSError, ValueError):
                    owner.errors.append("pairing proxy request failed")
                    self.close_connection = True
                finally:
                    upstream.close()

            do_POST = forward
            do_GET = forward
            do_DELETE = forward

        self.server = ThreadingHTTPServer(("127.0.0.1", listen_port), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def access_url(self):
        return f"http://127.0.0.1:{self.server.server_port}"

    def route(self, uri):
        return rewrite_invitation(uri, self.access_url)

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def approval_args(approval):
    return [
        approval["approval_id"],
        "--digest",
        approval["digest"],
        "--version",
        str(approval["version"]),
    ]


def invoke_approval(device, decision, approval, success=False):
    return device.invoke("session", "approval", decision, *approval_args(approval), success=success)


def event_messages(values):
    events = [
        value["data"]["event"]
        for value in values
        if value.get("data", {}).get("event")
    ]
    return [event for event in events if event["type"] == "message"]


def message_texts(event):
    return [
        block.get("text", "")
        for block in event.get("blocks", [])
        if block.get("type") == "text"
    ]


def assistant_texts(values):
    return [
        text
        for event in event_messages(values)
        if event.get("role") == "ASSISTANT"
        for text in message_texts(event)
    ]


def pending_commands(device):
    return device.call("operation", "list")["pending_commands"]


# --- clock, process and transport controls ---------------------------------


def _process_id(process):
    """Return the group leader for a fixture Process or a raw subprocess."""
    return process.child.pid if hasattr(process, "child") else process.pid


def stop_process(process):
    os.killpg(_process_id(process), signal.SIGSTOP)


def continue_process(process):
    os.killpg(_process_id(process), signal.SIGCONT)


def restart_access(scenario):
    scenario.access.close()
    scenario.start_access()


def restart_plugin(scenario, extra_env=None):
    scenario.plugin.close()
    options = {} if extra_env is None else {"extra_env": extra_env}
    scenario.start_plugin(**options)


def restart_broker(scenario):
    """Restart the broker used by this case, keeping its configuration."""
    broker = getattr(scenario, "broker", None)
    assert broker is not None, "the scenario fixture must expose its broker"
    broker.close()
    broker.ensure_started()
    return broker


def stop_broker(scenario):
    broker = getattr(scenario, "broker", None)
    assert broker is not None, "the scenario fixture must expose its broker"
    broker.close()
    return broker


def start_broker(scenario):
    broker = getattr(scenario, "broker", None)
    assert broker is not None, "the scenario fixture must expose its broker"
    broker.ensure_started()
    return broker


def rotate_tls_certificate(scenario):
    """Restart the case TLS listener with a different leaf signed by the same CA."""
    broker = getattr(scenario, "tls_broker", None)
    assert broker is not None, "certificate rotation requires the tls marker"
    broker.close()
    from tls_environment import certificate

    broker.cert = certificate("server-rotated")
    broker.start()
    return broker


def rewrite_config(device, mutate):
    """Rewrite the local pairing config through a mutation function."""
    path = device.data_dir / "regional.json"
    config = json.loads(path.read_text())
    mutate(config)
    path.write_text(json.dumps(config))
