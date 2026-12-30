"""Shared Rust Host and DSH App Server fixture for migrated Linux journeys."""

import json
import platform
import secrets
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from urllib.parse import urlsplit
from uuid import uuid4

from access_environment import AccessEnvironment
from environment import FIXTURE_STARTUP_TIMEOUT, ROOT, Device, Process, wait
from native_fixture_control import OwnerControl


class RustScenario(AccessEnvironment):
    """Use product APIs for source and owner operations in an isolated case.

    CLI session IDs are opaque Hub IDs. Tests that inspect DSH independently
    should obtain native IDs from the App Server rather than decode CLI IDs.
    """

    def __init__(self, directory, start_source, runtime, request, model):
        super().__init__(directory, f"case_{uuid4().hex}")
        self._start_source = start_source
        self._source = ExitStack()
        self.runtime = runtime
        self.request = request
        self.model = model
        self.host_key = secrets.token_hex(32)
        self.metrics_address = None
        self.hub_directory = directory / "hub"
        self.hub_database = self.hub_directory / "host" / "hub-state.sqlite"
        self.owner_directory = directory / "owner"
        self.owner_directory.mkdir(mode=0o700)
        self.owner_control = OwnerControl(self.owner_directory)

    def start_source(self):
        self.source_process = self._source.enter_context(self._start_source())

    def restart_source(self):
        # The direct connector used to restart together with DSH. Restart the
        # Rust Host too so it attaches to the new App Server incarnation.
        self.plugin.close()
        self._source.close()
        self.start_source()
        self.start_plugin()

    def close(self):
        try:
            self.access.output.flush()
            self.access.output.seek(0)
            reports = Path("/reports")
            if reports.is_dir():
                (reports / f"access-{self.schema}.log").write_text(
                    self.access.output.read(), encoding="utf-8"
                )
                try:
                    self.plugin.output.flush()
                    self.plugin.output.seek(0)
                    (reports / f"host-{self.schema}.log").write_text(
                        self.plugin.output.read(), encoding="utf-8"
                    )
                except (OSError, ValueError, AttributeError):
                    pass
                try:
                    import shutil
                    source = self.env["WHALEREIN_DATABASE_PATH"]
                    shutil.copyfile(source, reports / f"access-{self.schema}.db")
                    for suffix in ("-wal", "-shm"):
                        if Path(source + suffix).is_file():
                            shutil.copyfile(source + suffix, reports / f"access-{self.schema}.db{suffix}")
                except (OSError, KeyError, ValueError):
                    pass
        except (OSError, ValueError, AttributeError):
            pass
        try:
            super().close()
        finally:
            self._source.close()

    def start_plugin(self, *, ws_url=None, extra_env=None):
        endpoint = urlsplit(ws_url or self.ws_url)
        owner = self.owner_directory
        # A restarted Host must never pick up a file left by a stopped owner.
        for name in ("owner-command.json", "owner-reply.json", "owner-reply.tmp", "invitation-0.txt"):
            (owner / name).unlink(missing_ok=True)
        environment = {
            "DSH_APP_SERVER_RUN_DIR": self.runtime,
            "WHALEREIN_HUB_STATE_DIR": str(self.hub_directory),
            "WHALEREIN_HUB_HOST_ID": self.host,
            "WHALEREIN_HUB_DISPLAY_NAME": "WhaleRein integration Host",
            "WHALEREIN_HUB_OS": platform.system(),
            "WHALEREIN_HUB_HOST_KEY_HEX": self.host_key,
            "WHALEREIN_HUB_WS_URL": ws_url or self.ws_url,
            "WHALEREIN_HUB_WS_USER": f"host:{self.host}",
            # A Standalone Host authenticates with the per-Host credential issued
            # by enrollment; the shared provisioning token no longer works.
            "WHALEREIN_HUB_ENROLL_URI": self.mint_enroll_uri(),
            "WHALEREIN_HUB_ACCESS": "http://127.0.0.1:18080",
            "WHALEREIN_DSH_HOME": str(self.directory / "source" / "dsh-home"),
            "WHALEREIN_DSH_BUNDLE": str(ROOT / "host/plugins/dsh-app-server"),
            "WHALEREIN_HUB_INVITATION_DIR": str(owner),
            "WHALEREIN_HUB_FIXTURE_OWNER_DIR": str(owner),
        }
        policy = self.attachment_policy or {}
        if policy.get("total") is not None:
            environment["WHALEREIN_ATTACHMENT_MAX_BYTES"] = str(policy["total"])
        if policy.get("chunk") is not None:
            environment["WHALEREIN_ATTACHMENT_MAX_CHUNK_BYTES"] = str(policy["chunk"])
            environment["WHALEREIN_FIXTURE_ATTACHMENT_PULL_COUNTS"] = str(self.directory / "native-attachment-pulls")
        if endpoint.scheme == "wss":
            environment["WHALEREIN_HUB_WS_CA"] = str(self.ws_ca)
        if self.metrics_address:
            environment["WHALEREIN_HUB_METRICS_ADDR"] = self.metrics_address
        self.plugin = Process(
            [str(ROOT / "target/debug/examples/relay_host"), "--invitations=1"],
            self.directory,
            {**environment, **(extra_env or {})},
        )
        self.processes.append(self.plugin)
        wait(
            lambda: "RELAY_READY=1" in Path(self.plugin.output.name).read_text(),
            timeout=FIXTURE_STARTUP_TIMEOUT,
            process=self.plugin,
        )

    def owner(self, action, **fields):
        return self.owner_control.call(action, **fields)

    def create_invitation(self):
        initial = self.owner_directory / "invitation-0.txt"
        if initial.is_file():
            uri = initial.read_text(encoding="utf-8").strip()
            initial.unlink()
            return {"pairingUri": uri}
        return self.owner("invite")

    def pair(self, namespace="client", *, invitation=None):
        device = Device(self.directory, namespace, ca_certificate=getattr(self, "ws_ca", None))
        try:
            return self.pair_device(device, invitation or self.create_invitation()["pairingUri"])
        except Exception as error:
            # Surface the Access log for this case: a paired-device timeout is
            # otherwise indistinguishable from a fixture race.
            tail = ""
            try:
                self.access.output.flush()
                self.access.output.seek(0)
                tail = "\n".join(self.access.output.read().splitlines()[-12:])
            except (OSError, ValueError):
                pass
            try:
                reports = Path("/reports")
                if reports.is_dir():
                    (reports / ("pair-failure-" + uuid4().hex + ".txt")).write_text(
                        f"error: {error}\n\nACCESS LOG TAIL:\n{tail}\n",
                        encoding="utf-8",
                    )
            except OSError:
                pass
            raise AssertionError(f"{error}\nACCESS LOG TAIL:\n{tail}") from error

    def pair_device(self, device, invitation):
        if self.owner("snapshot")["pairing_requests"]:
            raise AssertionError("Unexpected pending claim before fixture pairing")
        with ThreadPoolExecutor(max_workers=1) as executor:
            paired = executor.submit(device.pair, invitation)
            self.approve_pending_pairing(paired)
            paired.result(timeout=FIXTURE_STARTUP_TIMEOUT)
        return device

    def approve_pending_pairing(self, paired):
        """Approve one real owner claim, including connects that lose their final response."""
        def pending():
            if paired.done():
                paired.result()
                raise AssertionError("Pairing completed before the fixture owner decided")
            return self.owner("snapshot")["pairing_requests"]

        wait(pending, timeout=FIXTURE_STARTUP_TIMEOUT, process=self.plugin)
        requests = self.owner("snapshot")["pairing_requests"]
        if len(requests) != 1:
            raise AssertionError("Expected one claim for the isolated pairing")
        self.owner("decide", claim_id=requests[0]["claim_id"], approve=True)

    def active_grant(self, device_id):
        import sqlite3
        from contextlib import closing

        with closing(sqlite3.connect(self.hub_database)) as connection:
            row = connection.execute(
                "SELECT grant_id FROM grants WHERE device_id=? AND revoked_at IS NULL",
                (device_id,),
            ).fetchone()
        return row[0] if row else None

    def revoke_from_host(self, device):
        self.owner("revoke", device_id=device.identity["device_id"])

    def fail_next_inventory_read(self):
        marker = self.directory / "source" / "source-counters.fail-list"
        marker.touch(exist_ok=False)

    def source_create_calls(self):
        counters = self.directory / "source" / "source-counters"
        return counters.read_text(encoding="utf-8").splitlines().count("create")

    def hold_history_reads(self):
        marker = self.directory / "source" / "source-counters.hold-history"
        marker.touch(exist_ok=False)
        return marker

    def held_history_reads(self):
        counters = self.directory / "source" / "source-counters"
        return counters.read_text(encoding="utf-8").splitlines().count("history-held")

    def native_sessions(self):
        return self.request("session.list")["items"]

    def only_native_session(self):
        sessions = self.native_sessions()
        assert len(sessions) == 1
        return sessions[0]["session_id"]

    def wait_for_assistant(self, native_id, count=1):
        def assistant_messages():
            # RFC v1 history pages return folded turn messages; one assistant
            # message is the committed assistant output of one turn.
            messages = self.request("session.history", session_id=native_id)["messages"]
            return [message for message in messages if message["role"] == "assistant"]

        wait(lambda: len(assistant_messages()) >= count, timeout=30)
        return assistant_messages()

    def wait_for_idle(self, native_id):
        # An assistant message can commit before the enclosing turn finishes.
        wait(
            lambda: not self.request("session.state", session_id=native_id)["state"]["running"],
            timeout=30,
        )

    def start_question(self, device, session, prompts, expected=None, *, host=None):
        """Start a source-owned question while its native Agent is running."""
        native = self.only_native_session()
        self.model.plan(hold=True)
        device.send_confirmed(session, "synthetic remote question", delivery="start-if-idle", host=host)
        assert self.model.started.wait(timeout=15)
        source = self.directory / "source"
        (source / "question-probe.ask").write_text(json.dumps({"prompts": prompts, "expected": expected}))
        self.request("session.state", session_id=native)
        wait(lambda: self.request("question.list", session_id=native)["items"], timeout=10)
        return source / "question-probe.facts"

    def start_approval(self, device, session_id, *, model="tool"):
        self.model.plan(model)
        device.send_confirmed(session_id, "synthetic approval turn", delivery="start-if-idle")
        cards = []

        def listed():
            cards[:] = device.approvals(session_id)
            return cards

        wait(listed, timeout=20, process=self.plugin)
        approval, = cards
        return approval

    def approval_facts(self):
        facts = self.directory / "source" / "approval-facts"
        return [json.loads(line) for line in facts.read_text(encoding="utf-8").splitlines()]
