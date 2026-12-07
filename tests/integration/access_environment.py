"""Node-local Access infrastructure for isolated integration cases."""

import time
import uuid
from pathlib import Path

from environment import BROKER_PASSWORD, INTERNAL_TOKEN, ROOT, Process, RelayDirectory, http, owns_listener, wait

DATABASE_BY_SCHEMA = {}


class AccessEnvironment:
    """Own the node-local Access configuration shared across integration stacks."""

    def __init__(self, directory, schema):
        self.directory = directory
        self.schema = schema
        DATABASE_BY_SCHEMA.setdefault(schema, str(Path(directory) / "access.db"))
        self.processes = []
        self.admin = uuid.uuid4().hex
        # Case-unique namespace: no broker session, subscription or topic can
        # collide with another case even when a warm broker is shared.
        self.host = "host-" + uuid.uuid4().hex[:16]
        self.access_client_id = "access-" + uuid.uuid4().hex[:16]
        # Test-only Host attachment policy overrides, injected before start.
        self.attachment_policy = None
        self.env = {
            "WHALEREIN_DATABASE_PATH": str(Path(directory) / "access.db"),
            "WHALEREIN_ADMIN_TOKEN": self.admin,
            "WHALEREIN_HOST_PROVISIONING_TOKEN": uuid.uuid4().hex,
            "WHALEREIN_BROKER_PASSWORD": BROKER_PASSWORD,
            "WHALEREIN_INTERNAL_TOKEN": INTERNAL_TOKEN,
        }
        self.config = directory / "access.yaml"
        self.config.write_text("""listen: "127.0.0.1:18080"
internal_listen: "127.0.0.1:18081"
public_url: "http://127.0.0.1:18080"
database_path: "${WHALEREIN_DATABASE_PATH}"
admin_token: "${WHALEREIN_ADMIN_TOKEN}"
host_provisioning_token: "${WHALEREIN_HOST_PROVISIONING_TOKEN}"
broker:
  url: "mqtt://127.0.0.1:1883"
  public_url: "mqtt://127.0.0.1:1883"
  client_id: "__ACCESS_CLIENT_ID__"
  username: access
  password: "${WHALEREIN_BROKER_PASSWORD}"
line:
  policy_ttl: 10s
  reconcile_interval: 30s
  heartbeat_interval: 5s
  operation_timeout: 5s
presence:
  cache_ttl: 60s
admission:
  max_entries: 10000
  ttl: 5m
  load_timeout: 250ms
  max_background_loads: 64
internal:
  callback_token: "${WHALEREIN_INTERNAL_TOKEN}"
storage:
  backend: "access-http"
  enabled: false
log:
  level: error
""".replace("__ACCESS_CLIENT_ID__", self.access_client_id))

    def query(self, statement):
        """Run one read statement against the node-local SQLite file."""
        import sqlite3

        connection = sqlite3.connect(
            f"file:{self.env['WHALEREIN_DATABASE_PATH']}?mode=ro", uri=True, timeout=30
        )
        try:
            return connection.execute(statement).fetchall()
        finally:
            connection.close()

    def sql(self, statement):
        """Run one read/write statement against the node-local SQLite file.

        Integration assertions that inspect Access state must use the runtime
        backend, never a separate PostgreSQL schema.
        """
        import sqlite3

        connection = sqlite3.connect(self.env["WHALEREIN_DATABASE_PATH"])
        try:
            row = connection.execute(statement).fetchone()
            connection.commit()
            return "" if row is None else str(row[0]) if len(row) == 1 else row
        finally:
            connection.close()

    def sql_script(self, statements):
        """Apply a case-owned SQLite fault or cleanup atomically."""
        import sqlite3

        with sqlite3.connect(self.env["WHALEREIN_DATABASE_PATH"], timeout=30) as connection:
            connection.executescript("BEGIN IMMEDIATE;\n" + statements.rstrip(";") + ";\nCOMMIT;")

    def configure_relay_directory(self, **limits):
        """Enable the node-scoped ciphertext directory for one relay case.

        The storage root stays inside the case directory. Limits default to a
        small, fast directory; a case can lower one bound through the marker
        keyword without changing product defaults.
        """
        import json as _json

        root = self.directory / "payloads"
        root.mkdir(parents=True, exist_ok=True)
        values = {
            "max_object_bytes": limits.get("max_object_bytes", 20 << 20),
            "max_host_bytes": limits.get("max_host_bytes", 64 << 20),
            "max_node_bytes": limits.get("max_node_bytes", 128 << 20),
            "max_objects": limits.get("max_objects", 8),
            "max_active_uploads": limits.get("max_active_uploads", 4),
            "free_space_reserve_bytes": limits.get("free_space_reserve_bytes", 1 << 20),
            "retention": limits.get("retention", "10m"),
            "cleanup_interval": limits.get("cleanup_interval", "2s"),
            "cleanup_batch": limits.get("cleanup_batch", 16),
            "upload_timeout": limits.get("upload_timeout", "10s"),
            "read_timeout": limits.get("read_timeout", "10s"),
        }
        # A production-shaped absolute root is required; values are YAML
        # scalars. The base fixture keeps storage disabled, so this replaces
        # that single block instead of appending a duplicate YAML key.
        text = self.config.read_text()
        marker = 'storage:\n  backend: "access-http"\n  enabled: false\n'
        assert marker in text, "base Access fixture storage block missing"
        text = text.replace(
            marker,
            'storage:\n  backend: "access-http"\n  enabled: true\n'
            + f'  root_dir: {_json.dumps(str(root))}\n'
            + '  node_id: "node-integration"\n'
            + '  owner_id: "node-integration"\n'
            + "".join(f"  {key}: {value}\n" for key, value in values.items()),
            1,
        )
        self.config.write_text(text)
        self.access_url = "http://127.0.0.1:18080"
        self.relay_directory = RelayDirectory()

    def configure_access_transport(self, profile):
        """Select one packaged transport profile for the Access hop."""
        assert profile in {"default", "compact", "roomy"}
        text = self.config.read_text().rstrip("\n")
        assert "\ntransport:\n" not in text
        self.config.write_text(text + f"\ntransport:\n  profile: {profile}\n")

    def configure_tls(self, ca_file, broker_url="mqtts://127.0.0.1:8883"):
        """Point Access and future connections at the case TLS listener.

        Idempotent: cases re-run it with a different trust bundle after a
        certificate rotation, so an existing ca_file/server_name pair is
        replaced rather than duplicated (duplicate YAML keys fail validation).
        """
        ca_file = str(ca_file)
        lines = [
            line
            for line in self.config.read_text().splitlines()
            if not line.strip().startswith(("ca_file:", "server_name:"))
        ]
        updated = "\n".join(lines) + "\n"
        updated = updated.replace('url: "mqtt://127.0.0.1:1883"', f'url: "{broker_url}"', 1)
        updated = updated.replace(
            'public_url: "mqtt://127.0.0.1:1883"', f'public_url: "{broker_url}"', 1
        )
        updated = updated.replace(
            "broker:\n", f'broker:\n  ca_file: "{ca_file}"\n  server_name: "localhost"\n', 1
        )
        self.config.write_text(updated)
        self.tls_ca = ca_file
        self.tls_url = broker_url

    def start_access_process(self):
        """Start Access without waiting for readiness.

        The internal auth listener is up in well under a second, while the
        broker starts later. Starting Access first means the Host's first
        deferred CONNECT callback already finds a live endpoint instead of
        failing admission and retrying.
        """
        self.access = Process(
            ["/workspace/.verification/bin/whalerein-access", "--config", str(self.config)],
            self.directory,
            self.env,
        )
        self.processes.append(self.access)

    def wait_access_ready(self, *, listener_port=18080, wildcard=False):
        binary = ROOT / ".verification/bin/whalerein-access"
        executable = Path(f"/proc/{self.access.child.pid}/exe")
        wait(
            lambda: executable.samefile(binary)
            and owns_listener(self.access, listener_port, wildcard=wildcard)
            and http("/readyz"),
            process=self.access,
        )

    def start_access(self, *, listener_port=18080, wildcard=False):
        self.start_access_process()
        self.wait_access_ready(listener_port=listener_port, wildcard=wildcard)

    def fixture_bearer(self, device):
        """Issue a synthetic HTTP credential in this case's isolated database."""
        import hashlib
        import re
        from contextlib import contextmanager

        device_id = device.identity["device_id"]
        if not re.fullmatch(r"case_[0-9a-f]{32}", self.schema):
            raise ValueError("Invalid fixture schema")
        if not re.fullmatch(r"[A-Za-z0-9_-]+", device_id):
            raise ValueError("Invalid fixture Device identity")

        import sqlite3

        database = Path(self.env["WHALEREIN_DATABASE_PATH"])

        @contextmanager
        def credential():
            token = uuid.uuid4().hex + uuid.uuid4().hex
            digest = hashlib.sha256(token.encode()).digest()
            with sqlite3.connect(database) as connection:
                connection.execute(
                    "INSERT INTO device_credentials(auth_hash,device_id) VALUES (?,?)",
                    (digest, device_id),
                )
            try:
                yield token
            finally:
                with sqlite3.connect(database) as connection:
                    connection.execute(
                        "DELETE FROM device_credentials WHERE auth_hash=?", (digest,)
                    )

        return credential()

    def replay_command(self, device, changed=False, token_override=None, route_host_override=None, include_conflict_code=False):
        import base64
        import hashlib

        row = self.query(
            """SELECT request_id,host_id,device_id,command_id,kind,protocol_version,
               channel_id,relay_version,hex(request_body),hex(payload_digest)
               FROM requests WHERE command_id <> '' ORDER BY created_at DESC LIMIT 1"""
        )[0]
        payload = {
            "requestId": row[0], "hostId": row[1], "deviceId": row[2],
            "commandId": row[3], "kind": row[4], "protocolVersion": row[5],
            "channelId": row[6], "relayVersion": row[7],
            "body": base64.b64encode(bytes.fromhex(row[8])).decode(),
            "payloadDigest": base64.b64encode(bytes.fromhex(row[9])).decode(),
        }
        payload["requestId"] = uuid.uuid4().hex
        payload["expiresAtUnixMs"] = str(int((time.time() + 60) * 1000))
        if changed:
            body = base64.b64decode(payload["body"]) + b"changed"
            payload["body"] = base64.b64encode(body).decode()
            payload["payloadDigest"] = base64.b64encode(
                hashlib.sha256(body).digest()
            ).decode()
        from contextlib import nullcontext

        credential = (
            nullcontext(token_override) if token_override is not None else self.fixture_bearer(device)
        )
        with credential as token:
            try:
                return http(
                    "/v1/hosts/" + (route_host_override or self.host) + "/requests",
                    payload,
                    token,
                    return_status=True,
                    include_conflict_code=include_conflict_code,
                )
            except RuntimeError as error:
                if "HTTP 409" in str(error):
                    return 409, {}
                raise

    def close(self):
        errors = []
        for process in reversed(self.processes):
            try:
                process.close()
            except Exception as error:  # noqa: BLE001 - release all remaining owned processes
                errors.append(error)
        if errors:
            raise ExceptionGroup("Fixture cleanup failed", errors)
