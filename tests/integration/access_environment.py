"""Node-local Access infrastructure for isolated integration cases."""

import json
import time
import uuid
import urllib.request
from pathlib import Path

from environment import (
    ACCESS_WS_PORT,
    ACCESS_WS_URL,
    FIXTURE_STARTUP_TIMEOUT,
    ROOT,
    Process,
    RelayDirectory,
    http,
    owns_listener,
    wait,
)

DATABASE_BY_SCHEMA = {}


class AccessEnvironment:
    """Own the node-local Access configuration shared across integration stacks."""

    def __init__(self, directory, schema):
        self.directory = directory
        self.schema = schema
        DATABASE_BY_SCHEMA.setdefault(schema, str(Path(directory) / "access.db"))
        self.processes = []
        self.admin = uuid.uuid4().hex
        # Case-unique namespace: no WebSocket session or channel can
        # collide with another case even when a warm relay is shared.
        self.host = "host-" + uuid.uuid4().hex[:16]
        self.ws_url = ACCESS_WS_URL
        # The loopback admin listener is the only way to mint a Standalone Host
        # enrollment code; it is never published outside the case.
        self.admin_url = "http://127.0.0.1:18081"
        # Test-only Host attachment policy overrides, injected before start.
        self.attachment_policy = None
        self.env = {
            "WHALEREIN_DATABASE_PATH": str(Path(directory) / "access.db"),
            "WHALEREIN_ADMIN_TOKEN": self.admin,
            "WHALEREIN_HOST_PROVISIONING_TOKEN": uuid.uuid4().hex,
        }
        self.config = directory / "access.yaml"
        self.config.write_text("""listen: "127.0.0.1:18080"
public_url: "http://127.0.0.1:18080"
database_path: "${WHALEREIN_DATABASE_PATH}"
admin_token: "${WHALEREIN_ADMIN_TOKEN}"
host_provisioning_token: "${WHALEREIN_HOST_PROVISIONING_TOKEN}"
admin_listen: "127.0.0.1:18081"
ws:
  listen: "127.0.0.1:18082"
  public_url: "ws://127.0.0.1:18082/v1/ws"
  max_frame: 1048576
  ping_interval: 20s
  idle_timeout: 60s
admission:
  max_entries: 10000
  ttl: 5m
  load_timeout: 250ms
  max_background_loads: 64
storage:
  backend: "access-http"
  enabled: false
log:
  level: debug
""")

    def close(self):
        try:
            self.access.output.flush()
            self.access.output.seek(0)
            reports = Path("/reports")
            if reports.is_dir():
                (reports / f"access-{self.schema}.log").write_text(
                    self.access.output.read(), encoding="utf-8"
                )
        except (AttributeError, OSError, ValueError):
            pass
        super().close()

    def query(self, statement, parameters=()):
        """Run one read statement against the node-local SQLite file."""
        import sqlite3

        connection = sqlite3.connect(
            f"file:{self.env['WHALEREIN_DATABASE_PATH']}?mode=ro", uri=True, timeout=30
        )
        try:
            return connection.execute(statement, parameters).fetchall()
        finally:
            connection.close()

    def sql(self, statement):
        """Run one read/write statement against the node-local SQLite file.

        Integration assertions that inspect Access state must use the runtime
        backend, never a separate PostgreSQL schema.
        """
        import sqlite3

        connection = sqlite3.connect(self.env["WHALEREIN_DATABASE_PATH"], timeout=30)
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
        self.relay_directory = RelayDirectory()

    def set_public_ws_url(self, url):
        """Advertise a case-owned WebSocket endpoint to enrolling Hosts."""
        lines = [
            line
            for line in self.config.read_text().splitlines()
            if not line.strip().startswith('public_url: "ws://')
        ]
        for index, line in enumerate(lines):
            if line.strip() == "ws:":
                lines.insert(index + 1, f'  public_url: "{url}"')
                break
        self.config.write_text("\n".join(lines) + "\n")
        # The Relay Host fixture connects to the same endpoint the directory
        # advertises, so fault relays must own the Host transport too.
        self.ws_url = url

    def mint_enroll_uri(self):
        """Mint one one-time Standalone Host enrollment code.

        The admin listener lives on loopback inside the disposable container and
        requires the case's admin bearer. The returned URI embeds a one-time
        token, so callers pass it only through a child process environment and
        never write or log it.
        """
        request = urllib.request.Request(
            self.admin_url + "/v1/standalone/host-enrollment-tokens",
            data=b"{}",
            method="POST",
            headers={
                "Authorization": "Bearer " + self.admin,
                "Content-Type": "application/json",
            },
        )
        with urllib.request.urlopen(request, timeout=FIXTURE_STARTUP_TIMEOUT) as response:
            payload = json.loads(response.read().decode("utf-8"))
        uri = payload.get("enrollUri")
        if not uri:
            raise RuntimeError("Access admin plane returned no enrollment URI")
        return uri

    def enroll_synthetic_host(self, host_id, *, display_name="WhaleRein integration Host"):
        """Register a synthetic Host for a raw WebSocket peer.

        A Node peer cannot produce the hybrid proof of possession the public
        enrollment endpoint requires, so this case writes the same row the
        endpoint writes: an active `hosts` entry plus the SHA-256 of the
        credential the peer will present. The production fail-closed gate then
        runs unchanged against this row; no server behavior is bypassed.
        """
        import hashlib
        import sqlite3

        credential = uuid.uuid4().hex + uuid.uuid4().hex
        digest = hashlib.sha256(credential.encode()).digest()
        with sqlite3.connect(self.env["WHALEREIN_DATABASE_PATH"], timeout=30) as connection:
            connection.execute(
                "INSERT INTO hosts (host_id, display_name, os_family, relay_credential_hash) "
                "VALUES (?, ?, 'linux', ?) "
                "ON CONFLICT(host_id) DO UPDATE SET "
                "display_name=excluded.display_name, os_family=excluded.os_family, "
                "disabled_at=NULL, relay_credential_hash=excluded.relay_credential_hash",
                (host_id, display_name, digest),
            )
        return credential

    def revoke_synthetic_host(self, host_id):
        """Revoke one enrolled Host through the documented loopback admin route.

        The route is the production admin plane, so the fail-closed WebSocket
        gate runs against the same disabled row an operator would create.
        """
        request = urllib.request.Request(
            self.admin_url + f"/v1/standalone/hosts/{host_id}/revoke",
            data=b"{}",
            method="POST",
            headers={
                "Authorization": "Bearer " + self.admin,
                "Content-Type": "application/json",
            },
        )
        with urllib.request.urlopen(request, timeout=FIXTURE_STARTUP_TIMEOUT) as response:
            payload = json.loads(response.read().decode("utf-8"))
        if payload.get("hostId") != host_id or not payload.get("disabledAtUnixMs"):
            raise RuntimeError("Access admin plane did not revoke the Host")
        return payload

    def configure_tls(self, cert_file, key_file, ca_file=None):
        """Serve the WebSocket listener over TLS for this case.

        Idempotent: a certificate rotation replaces the previous pair instead of
        duplicating YAML keys.
        """
        lines = [
            line
            for line in self.config.read_text().splitlines()
            if not line.strip().startswith(("tls_cert:", "tls_key:"))
        ]
        updated = "\n".join(lines) + "\n"
        updated = updated.replace(
            'ws:\n  listen: "127.0.0.1:18082"',
            f'ws:\n  listen: "127.0.0.1:18082"\n  tls_cert: "{cert_file}"\n  tls_key: "{key_file}"',
            1,
        )
        self.config.write_text(updated)
        self.ws_url = f"wss://127.0.0.1:{ACCESS_WS_PORT}/v1/ws"
        # The peer trusts the case CA, not the leaf certificate.
        self.ws_ca = ca_file or cert_file

    def start_access_process(self):
        """Start Access without waiting for readiness.

        The internal auth listener is up in well under a second, while the
        relay starts later. Starting Access first means the Host's first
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
            timeout=FIXTURE_STARTUP_TIMEOUT,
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

    def close(self):
        errors = []
        for process in reversed(self.processes):
            try:
                process.close()
            except Exception as error:  # noqa: BLE001 - release all remaining owned processes
                errors.append(error)
        if errors:
            raise ExceptionGroup("Fixture cleanup failed", errors)
