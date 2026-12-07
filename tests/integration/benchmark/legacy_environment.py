"""Deterministic source and Host controls used by the legacy benchmark."""

import json
import socket
import uuid
from pathlib import Path

from access_environment import AccessEnvironment
from environment import ROOT, Process, wait


class FakeDsh:
    def __init__(self, process):
        self.process = process

    def create_session(self):
        session_id = "session-" + uuid.uuid4().hex
        self.process.control("create_session", session_id=session_id)
        return session_id

    def save_attachment(self, *, kind="file", size=0, seed=0, media_type="", name=""):
        """Store deterministic bytes in the authority and return the native ref."""
        return self.process.control(
            "save_attachment",
            attachment_kind=kind,
            size=int(size),
            seed=int(seed),
            media_type=media_type,
            name=name,
        )

    def commit_attachment(self, session_id, attachment, *, kind="file", role="user", text=""):
        """Emit one committed message carrying the occurrence."""
        return self.process.control(
            "commit_attachment",
            session_id=session_id,
            attachment=attachment,
            attachment_kind=kind,
            role=role,
            text=text,
        )


class BenchmarkEnvironment(AccessEnvironment):
    def __init__(self, directory, schema):
        super().__init__(directory, schema)
        self.owner_sockets = {}
        self.socket = directory / "dsh.sock"

    def start_dsh(self, extra_env=None):
        authority = Process(
            ["node", str(ROOT / "tests/integration/fixtures/dsh.mjs")],
            self.directory,
            {"WHALEREIN_DSH_SOCKET": str(self.socket), "WHALEREIN_HOST_ID": self.host, **(extra_env or {})},
            control=True,
        )
        self.processes.append(authority)
        self.dsh = FakeDsh(authority)
        wait(lambda: self.socket.exists(), process=authority)

    def start_plugin(self, extra_env=None):
        policy_env = {}
        policy = self.attachment_policy or {}
        if policy.get("total") is not None:
            policy_env["WHALEREIN_ATTACHMENT_MAX_TOTAL_BYTES"] = str(int(policy["total"]))
        if policy.get("chunk") is not None:
            policy_env["WHALEREIN_ATTACHMENT_MAX_CHUNK_BYTES"] = str(int(policy["chunk"]))
        overrides = dict(extra_env or {})
        host_id = overrides.get("WHALEREIN_HOST_ID", self.host)
        owner_socket = self.directory / f"owner-{host_id[-16:]}.sock"
        self.owner_sockets[host_id] = owner_socket
        overrides["WHALEREIN_FIXTURE_OWNER_SOCKET"] = str(owner_socket)
        self.plugin = Process(
            ["node", str(ROOT / "tests/integration/fixtures/plugin.mjs")],
            self.directory,
            {
                "WHALEREIN_DSH_SOCKET": str(self.socket),
                "WHALEREIN_MQTT_URL": getattr(self, "tls_url", "mqtt://127.0.0.1:1883"),
                "WHALEREIN_HOST_ID": self.host,
                "WHALEREIN_HOST_TOKEN": self.env["WHALEREIN_HOST_PROVISIONING_TOKEN"],
                "WHALEREIN_STATE_DIR": str(self.directory / "plugin"),
                "WHALEREIN_HOST_CREDENTIAL_FILE": str(
                    self.directory / "credentials.json"
                ),
                "WHALEREIN_LOG_LEVEL": getattr(self, "plugin_log_level", "warn"),
                "WHALEREIN_ACCESS_URL": getattr(self, "access_url", "http://127.0.0.1:18080"),
                **policy_env,
                **(
                    {
                        "WHALEREIN_CA_FILE": self.tls_ca,
                        "WHALEREIN_ALLOW_INSECURE_MQTT": "0",
                    }
                    if getattr(self, "tls_ca", None)
                    else {}
                ),
                **overrides,
            },
            control=False,
        )
        self.processes.append(self.plugin)
        # The fixture marker follows MQTT subscriptions and revocation replay.
        wait(
            lambda: "plugin ready" in Path(self.plugin.output.name).read_text(),
            process=self.plugin,
        )

    def owner_request(self, host, method, **fields):
        """Call the case-local Host owner socket without exposing Host credentials."""
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(15)
            connection.connect(str(self.owner_sockets[host]))
            connection.sendall((json.dumps({"method": method, **fields}) + "\n").encode())
            with connection.makefile("rb") as reply:
                response = json.loads(reply.readline(32768))
        if not response.get("ok"):
            raise RuntimeError("Host owner operation rejected")
        return response["result"]

    def create_invitation(self, host=None, *, approve=True, future_field=None):
        fields = {"approve": approve}
        if future_field is not None:
            fields["futureField"] = future_field
        return self.owner_request(host or self.host, "owner-invite", **fields)
