#!/usr/bin/env python3
"""Disposable loopback WhaleRein stack for the iOS Simulator Integration plan.

The stack runs the real components over loopback on one macOS host:

- WhaleRein Access built from this worktree (Go, stock server) serving the
  plaintext HTTP API and the in-process WebSocket transport on loopback.
- A node-local Access SQLite database in the disposable run directory.
- The Rust relay Host and pinned DSH with the shipped App Server bundle.

Commands:

    ios_stack.py up            start the stack and print the JSON contract
    ios_stack.py status        report readiness without secrets
    ios_stack.py invitation    print the current pairing invitation
    ios_stack.py seed-event    drive the fixture (output, stream, approval, ...)
    ios_stack.py restart       restart Access (the transport lives in-process)
    ios_stack.py down          stop everything and verify cleanup

Only Python's standard library is used. Runtime state lives under
`.data/ios-stack/` and is Git-ignored. Secrets are written with mode 0600 and
never logged.
"""

from __future__ import annotations

import argparse
import errno
import fcntl
import hashlib
import hmac
import json
import os
import shlex
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests" / "integration"))
from native_app_server import BUNDLE, app_server
from native_fixture_control import OwnerControl, source_control

DATA_DIR = ROOT / ".data" / "ios-stack"
BIN_DIR = DATA_DIR / "bin"
CURRENT_DIR = DATA_DIR / "current"
RUN_MARKER_ARG = "--ios-stack-run"

ACCESS_BIN = BIN_DIR / "whalerein-access"
ACCESS_SOURCE = "services/access/cmd/server"
HOST_BIN = ROOT / "target/debug/examples/relay_host"
NATIVE_TOOLS = ROOT / "tests/integration/native"
DSH_BIN = NATIVE_TOOLS / "node_modules/.bin/dsh"

WORKTREE_ID = hashlib.sha256(os.fsencode(ROOT)).hexdigest()[:12]
# Earlier runs may still need their labeled fixture container removed.
LEGACY_POSTGRES_CONTAINER = f"whalerein-ios-stack-{WORKTREE_ID}-pg"
LEGACY_MOSQUITTO_CONTAINER = f"whalerein-ios-stack-{WORKTREE_ID}-mqtt"
LEGACY_CONTAINERS = (LEGACY_POSTGRES_CONTAINER, LEGACY_MOSQUITTO_CONTAINER)
LABEL_STACK = "com.whalerein.ios-stack"
LABEL_RUN = "com.whalerein.ios-stack.run"
LABEL_WORKTREE = "com.whalerein.ios-stack.worktree"

SCHEMA = "whalerein/ios-stack/v1"
INITIAL_TRANSCRIPT = ("fixture output", "fixture output")
STREAM_PREVIEW_TEXT = "x"
STREAM_FINAL_TEXT = "xy"

DEFAULT_UP_TIMEOUT = 300.0
READY_TIMEOUT = 90.0
ACCESS_READY_TIMEOUT = 60.0
PLUGIN_READY_TIMEOUT = 45.0
CONTROL_TIMEOUT = 15.0
# The Host relay reconnects with bounded backoff, so a restarted Access needs a
# bounded wait before the run is genuinely ready again.
HOST_ONLINE_TIMEOUT = 30.0
# macOS `sockaddr_un.sun_path` is 104 bytes including the terminating NUL.
UNIX_SOCKET_PATH_MAX_BYTES = 103


class StackError(Exception):
    """A bounded, user-facing stack failure."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


def open_private_append(path: Path, *, code: str = "log_unsafe") -> int:
    """Open a 0600 append-only file without following a planted symlink.

    The descriptor is tightened to 0600, so an existing broader file is not
    trusted as-is. A symlink at the predictable log or lock path raises
    ``StackError`` with ``code`` instead of redirecting the append into its
    target.
    """
    try:
        descriptor = os.open(
            path,
            os.O_CREAT | os.O_APPEND | os.O_WRONLY | os.O_NOFOLLOW,
            0o600,
        )
    except OSError as error:
        if error.errno == errno.ELOOP:
            raise StackError(code, f"refusing to follow a symlink at {path}") from error
        raise
    try:
        os.fchmod(descriptor, 0o600)
    except BaseException:
        os.close(descriptor)
        raise
    return descriptor


def log_line(directory: Path, message: str) -> None:
    """Append one timestamped line; callers never pass secrets here."""
    try:
        path = directory / "supervisor.log"
        fd = open_private_append(path)
        with os.fdopen(fd, "a", encoding="utf-8") as stream:
            stream.write(f"{time.strftime('%Y-%m-%dT%H:%M:%S%z')} {message}\n")
    except (OSError, StackError):
        pass


def atomic_write(path: Path, text: str, mode: int = 0o600) -> None:
    """Atomically replace ``path`` from a unique private temporary beside it.

    ``mkstemp`` creates the temporary 0600 under an unpredictable name, so a
    planted ``<name>.tmp`` symlink cannot redirect the write, a generated
    secret is never briefly readable by others, and a failed write or replace
    removes the temporary instead of leaving credentials behind. The caller's
    mode is applied to the descriptor before any content is written.
    """
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(prefix=path.name + ".", dir=path.parent)
    try:
        os.fchmod(descriptor, mode)
        handle = os.fdopen(descriptor, "w", encoding="utf-8")
        descriptor = -1
        with handle:
            handle.write(text)
        os.replace(temporary, path)
    except BaseException:
        if descriptor >= 0:
            os.close(descriptor)
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise


def _read_private_secret(path: Path) -> str:
    """Read (creating if absent) one private secret without following symlinks.

    A planted symlink or a foreign/non-regular file is refused before its
    target can be chmodded or trusted as a credential. An existing regular
    file with group/world bits is tightened to 0600 through its descriptor.
    """
    try:
        info = path.lstat()
    except FileNotFoundError:
        atomic_write(path, uuid.uuid4().hex + uuid.uuid4().hex)
        info = path.lstat()
    except OSError as error:
        raise StackError("secret_unsafe", f"cannot inspect secret file {path}: {error}") from error
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
        raise StackError(
            "secret_unsafe",
            f"secret file {path} must be a regular file owned by this user",
        )
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError as error:
        raise StackError(
            "secret_unsafe",
            f"cannot open secret file {path} without following links: {error}",
        ) from error
    with os.fdopen(descriptor, "r", encoding="utf-8") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
            raise StackError(
                "secret_unsafe",
                f"secret file {path} must be a regular file owned by this user",
            )
        if info.st_mode & 0o077:
            os.fchmod(stream.fileno(), 0o600)
        return stream.read().strip()


def atomic_write_json(path: Path, value, mode: int = 0o600) -> None:
    atomic_write(path, json.dumps(value, indent=2, sort_keys=True) + "\n", mode)


def read_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def port_open(port: int, timeout: float = 0.5) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=timeout):
            return True
    except OSError:
        return False


def wait_until(
    description: str,
    predicate,
    timeout: float,
    *,
    child=None,
    interval: float = 0.05,
) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if child is not None and child.poll() is not None:
            raise StackError(
                "process_exited",
                f"{description}: process exited with status {child.returncode}",
            )
        try:
            if predicate():
                return
        except (OSError, ValueError, StackError):
            pass
        time.sleep(interval)
    raise StackError("timeout", f"timed out after {int(timeout)}s waiting for {description}")


def run(
    argv: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 60.0,
    check: bool = True,
) -> subprocess.CompletedProcess:
    try:
        completed = subprocess.run(
            argv,
            cwd=str(cwd or ROOT),
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except FileNotFoundError as error:
        raise StackError("missing_command", f"{argv[0]} was not found") from error
    except subprocess.TimeoutExpired as error:
        raise StackError("timeout", f"{argv[0]} timed out after {int(timeout)}s") from error
    if check and completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()[-2000:]
        raise StackError(
            "command_failed",
            f"{Path(argv[0]).name} exited {completed.returncode}: {detail}",
        )
    return completed


def docker_available() -> bool:
    return shutil.which("docker") is not None


def docker(*args: str, timeout: float = 60.0, check: bool = True) -> subprocess.CompletedProcess:
    if not docker_available():
        if check:
            raise StackError("missing_command", "docker is required for this operation")
        return subprocess.CompletedProcess(["docker", *args], 1, "", "docker is not installed")
    return run(["docker", *args], timeout=timeout, check=check)


def container_info(name: str):
    if not docker_available():
        # Docker is only used to clean up containers left by older runs.
        return None
    completed = docker(
        "container", "inspect", name, "--format", "{{.Id}}|{{.Image}}|{{json .State}}|{{json .Config.Labels}}",
        check=False,
    )
    if completed.returncode != 0:
        listing = docker(
            "ps", "-aq", "--no-trunc", "--filter", f"name=^/{name}$", check=False,
        )
        if listing.returncode == 0 and not listing.stdout.strip():
            return None
        raise StackError("container_unverified", f"Cannot verify container {name}")
    try:
        identity, image, state_text, labels_text = completed.stdout.strip().split("|", 3)
        state = json.loads(state_text)
        labels = json.loads(labels_text)
    except ValueError as error:
        raise StackError("container_unverified", f"Cannot verify container {name}") from error
    return {"id": identity, "image": image, "state": state, "labels": labels or {}}


def remove_owned_container(name: str, run_id: str | None) -> bool:
    """Remove the inspected container ID only when it belongs to this run."""
    info = container_info(name)
    if info is None:
        return False
    if (
        not run_id
        or info["labels"].get(LABEL_STACK) != "1"
        or info["labels"].get(LABEL_WORKTREE) != WORKTREE_ID
        or info["labels"].get(LABEL_RUN) != run_id
    ):
        raise StackError(
            "container_conflict",
            f"Docker container {name} does not belong to this run",
        )
    docker("rm", "-f", info["id"], timeout=60, check=False)
    if container_info(name) is not None:
        raise StackError("container_unverified", f"Cannot verify removal of {name}")
    return True


class Child:
    """One owned process in its own process group."""

    def __init__(
        self,
        name: str,
        argv: list[str],
        *,
        env: dict[str, str],
        log_path: Path,
        quiet_stdout: bool = False,
        cwd: Path = ROOT,
    ):
        self.name = name
        self.argv = argv
        self.log_path = log_path
        self._log = None
        materialized = [str(value) for value in argv]
        materialized[0] = shutil.which(materialized[0]) or materialized[0]
        self.argv = materialized
        try:
            descriptor = open_private_append(self.log_path)
        except OSError as error:
            raise StackError(
                "log_failed", f"cannot open private log {self.log_path}: {error}"
            ) from error
        self._log = os.fdopen(descriptor, "a", encoding="utf-8")
        stdout = subprocess.DEVNULL if quiet_stdout else self._log
        self.process = subprocess.Popen(
            self.argv,
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=stdout,
            stderr=self._log,
            text=True,
            start_new_session=True,
            bufsize=1,
        )
        self.child = self.process

    def alive(self) -> bool:
        return self.process.poll() is None

    def close(self, grace: float = 8.0) -> None:
        try:
            if self.process.poll() is None:
                try:
                    os.killpg(self.process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    self.process.wait(timeout=grace)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(self.process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    try:
                        self.process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
        finally:
            if self.process.stdin is not None:
                self.process.stdin.close()
            if self.process.stdout is not None:
                self.process.stdout.close()
            if self._log is not None:
                self._log.close()

    def tail(self, limit: int = 1200) -> str:
        try:
            return self.log_path.read_text(encoding="utf-8", errors="replace").strip()[-limit:]
        except OSError:
            return ""


class Supervisor:
    """Owns one Access process, its local SQLite file and the fixture Host."""

    def __init__(self, directory: Path, control_socket: Path | None = None):
        self.directory = directory
        self.control_socket = (
            control_socket
            if control_socket is not None
            else control_socket_path(directory)
        )
        self.run_id = uuid.uuid4().hex
        self.secrets: dict[str, str] = {}
        self.ports: dict[str, int] = {}
        self.control_port = 0
        self.http_server: ThreadingHTTPServer | None = None
        self.host_id = f"host-ios-stack-{self.run_id[:10]}"
        self.expected: list[str] = list(INITIAL_TRANSCRIPT)
        self.last_approval: dict | None = None
        self.access: Child | None = None
        self.dsh: Child | None = None
        self.source = ExitStack()
        self.native_session = None
        self.session_id = None
        self.owner_thread: threading.Thread | None = None
        self.owner_dir = directory / "owner"
        self.owner = OwnerControl(self.owner_dir)
        self.plugin: Child | None = None
        self.ready = False
        self.stopping = threading.Event()
        self.lock = threading.RLock()
        self.state: dict | None = None

    # ---- configuration and secrets -------------------------------------

    def _secret_path(self, name: str) -> Path:
        return self.directory / "secrets" / f"{name}.txt"

    def _load_or_create_secrets(self) -> None:
        directory = self.directory / "secrets"
        try:
            directory.mkdir(parents=True, exist_ok=True)
        except OSError as error:
            raise StackError(
                "secret_unsafe", f"cannot create secrets directory {directory}: {error}"
            ) from error
        try:
            dir_fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        except OSError as error:
            raise StackError(
                "secret_unsafe", f"secrets path {directory} must be a real directory"
            ) from error
        try:
            os.fchmod(dir_fd, 0o700)
        finally:
            os.close(dir_fd)
        for name in (
            "admin-token",
            "host-token",
            "host-key",
            "control-token",
        ):
            self.secrets[name] = _read_private_secret(self._secret_path(name))

    def _access_config(self) -> Path:
        path = self.directory / "access.yaml"
        text = f"""mode: standalone
listen: "127.0.0.1:{self.ports['access']}"
public_url: "http://127.0.0.1:{self.ports['access']}"
database_path: "{self.directory}/access.db"
admin_token: "${{WHALEREIN_ADMIN_TOKEN}}"
host_provisioning_token: "${{WHALEREIN_HOST_PROVISIONING_TOKEN}}"
admin_listen: "127.0.0.1:{self.ports['admin']}"
ws:
  listen: "127.0.0.1:{self.ports['ws']}"
  public_url: "ws://127.0.0.1:{self.ports['ws']}/v1/ws"
  max_frame: 1048576
  ping_interval: 20s
  idle_timeout: 60s
admission:
  max_entries: 10000
  ttl: 5m
  load_timeout: 250ms
  max_background_loads: 64
storage:
  backend: access-http
  enabled: false
pairing:
  invitation_ttl: 30m
  claim_timeout: 15s
  claim_ttl: 5m
  max_failures: 5
log:
  level: error
"""
        atomic_write(path, text, 0o600)
        return path

    def _access_environment(self) -> dict[str, str]:
        return {
            **os.environ,
            "WHALEREIN_ADMIN_TOKEN": self.secrets["admin-token"],
            "WHALEREIN_HOST_PROVISIONING_TOKEN": self.secrets["host-token"],
        }

    def _mint_enroll_uri(self) -> str:
        """Mint one one-time Standalone Host enrollment code.

        The admin listener is loopback-only and requires the run's admin bearer.
        The returned URI embeds a one-time token, so it is only handed to the
        Host child process environment and is never logged or persisted.
        """
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.ports['admin']}/v1/standalone/host-enrollment-tokens",
            data=b"{}",
            method="POST",
            headers={
                "Authorization": f"Bearer {self.secrets['admin-token']}",
                "Content-Type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(request, timeout=ACCESS_READY_TIMEOUT) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except (urllib.error.URLError, OSError, ValueError) as error:
            raise StackError(
                "enrollment_failed", f"Access admin plane did not mint an enrollment code: {error}"
            ) from error
        uri = payload.get("enrollUri")
        if not uri:
            raise StackError(
                "enrollment_failed", "Access admin plane returned no enrollment URI"
            )
        return uri

    def start_access(self) -> None:
        config = self.directory / "access.yaml"
        if not config.exists():
            config = self._access_config()
        self.access = Child(
            "access",
            [str(ACCESS_BIN), "--config", str(config)],
            env=self._access_environment(),
            log_path=self.directory / "access.log",
        )
        self._write_pids()
        log_line(self.directory, "access process started")

        def health() -> bool:
            return self._http_status(f"http://127.0.0.1:{self.ports['access']}/healthz") == 200

        try:
            wait_until("Access health", health, ACCESS_READY_TIMEOUT, child=self.access.process)
            wait_until(
                "Access readiness",
                lambda: self._http_status(f"http://127.0.0.1:{self.ports['access']}/readyz")
                == 200,
                ACCESS_READY_TIMEOUT,
                child=self.access.process,
            )
        except StackError as error:
            raise StackError("access_failed", f"{error.message}: {self.access.tail()}") from error
        log_line(self.directory, "access ready")

    def start_fixture(self) -> None:
        def launch(argv, cwd, environment):
            child = Child("dsh", argv, cwd=cwd, env={**os.environ, **environment},
                          log_path=self.directory / "dsh.log", quiet_stdout=True)
            self.dsh = child
            self._write_pids()
            return child

        work = (self.directory / "source").resolve()
        start, _, self.source_request, self.model, self.runtime = self.source.enter_context(
            app_server(work, executable=DSH_BIN, control_probe=True, approval_probe={}, process_factory=launch)
        )
        self.source.enter_context(start())
        self.native_session = self.source_request("session.create", cwd=str(work))["session_id"]
        for _ in INITIAL_TRANSCRIPT:
            self._source_control("emit")
        log_line(self.directory, "native fixture session seeded")

    def _source_control(self, method):
        return source_control(self.runtime, method, session_id=self.native_session)

    def _native_call(self, method, **fields):
        return self.source_request(method, session_id=self.native_session, **fields)

    def start_plugin(self) -> None:
        self.owner_dir.mkdir(mode=0o700)
        self.plugin = Child(
            "plugin",
            [str(HOST_BIN), "--invitations=0", RUN_MARKER_ARG, self.run_id],
            env={
                **os.environ,
                "DSH_APP_SERVER_RUN_DIR": self.runtime,
                "WHALEREIN_DSH_HOME": str((self.directory / "source/dsh-home").resolve()),
                "WHALEREIN_DSH_BUNDLE": str(BUNDLE),
                "WHALEREIN_HUB_HOST_ID": self.host_id,
                "WHALEREIN_HUB_HOST_KEY_HEX": self.secrets["host-key"],
                "WHALEREIN_HUB_DISPLAY_NAME": "WhaleRein iOS fixture",
                "WHALEREIN_HUB_STATE_DIR": str(self.directory / "plugin"),
                # A Standalone Host enrolls once with the one-time code minted on
                # the loopback admin plane and then presents the per-Host relay
                # credential. The shared provisioning token is not a Host
                # credential; the URI is handed over only through this pipe.
                "WHALEREIN_HUB_ENROLL_URI": self._mint_enroll_uri(),
                "WHALEREIN_HUB_WS_URL": f"ws://127.0.0.1:{self.ports['ws']}/v1/ws",
                "WHALEREIN_HUB_ACCESS": f"http://127.0.0.1:{self.ports['access']}",
                "WHALEREIN_HUB_INVITATION_DIR": str(self.owner_dir),
                "WHALEREIN_HUB_FIXTURE_OWNER_DIR": str(self.owner_dir),
            },
            log_path=self.directory / "plugin.log",
        )
        self._write_pids()
        wait_until(
            "Rust Host readiness",
            lambda: "RELAY_READY=1" in self.plugin.log_path.read_text(encoding="utf-8"),
            PLUGIN_READY_TIMEOUT,
            child=self.plugin.process,
        )
        self.session_id = self.owner.call("resolve_session", native_id=self.native_session)["session_id"]
        self.owner_thread = threading.Thread(target=self._approve_fixture_pairings, daemon=True)
        self.owner_thread.start()
        log_line(self.directory, "Rust Host ready")

    def _approve_fixture_pairings(self) -> None:
        # The disposable loopback stack owns both the invitation and the
        # approval mailbox. Keep the owner decision off the simulator API.
        decided = set()
        while not self.stopping.wait(0.15) and self.plugin.alive():
            try:
                current = self.owner.call("snapshot")["pairing_requests"]
                pending = {claim["claim_id"] for claim in current}
                for claim_id in pending - decided:
                    self.owner.call("decide", claim_id=claim_id, approve=True)
                decided = pending
            except (OSError, RuntimeError, TimeoutError):
                if not self.stopping.is_set():
                    log_line(self.directory, "fixture owner decision unavailable")

    # ---- invitation and contract ---------------------------------------

    def _http_status(self, url: str, timeout: float = 2.0) -> int:
        try:
            with urllib.request.urlopen(url, timeout=timeout) as response:
                return response.status
        except (urllib.error.URLError, OSError, ValueError):
            return 0

    def create_invitation(self) -> None:
        value = self.owner.call("invite")
        uri = value.get("pairingUri")
        if not uri:
            raise StackError("invitation_failed", "Access returned no pairing URI")
        atomic_write(self.directory / "invitation.txt", uri + "\n", 0o600)
        self.invitation = {
            "invitation_uri": uri,
            "invitation_expires_at_unix_ms": value.get("expiresAtUnixMs"),
        }
        log_line(self.directory, "pairing invitation created")

    def _start_http_control(self) -> None:
        supervisor = self
        token = self.secrets["control-token"]

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, _format, *_args):
                log_line(supervisor.directory, f"http control {self.command} {self.path.split('?')[0]}")

            def _send(self, status: int, value) -> None:
                body = json.dumps(value).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _authorized(self) -> bool:
                header = self.headers.get("Authorization", "")
                expected = "Bearer " + token
                return hmac.compare_digest(header, expected)

            def _read_body(self) -> dict:
                try:
                    length = int(self.headers.get("Content-Length", "0") or "0")
                except ValueError:
                    length = 0
                if length <= 0 or length > 2048:
                    return {}
                try:
                    value = json.loads(self.rfile.read(length))
                except ValueError:
                    return {}
                return value if isinstance(value, dict) else {}

            def do_GET(self):
                if not self._authorized():
                    self._send(401, {"ok": False, "error": {"code": "unauthorized"}})
                    return
                path = self.path.split("?")[0]
                try:
                    with supervisor.lock:
                        if path == "/v1/status":
                            self._send(200, {"ok": True, "data": supervisor.status()})
                            return
                        if path == "/v1/invitation":
                            if "refresh=1" in self.path:
                                data = supervisor.refresh_invitation()
                            else:
                                data = {
                                    "invitation_uri": supervisor.invitation["invitation_uri"],
                                    "invitation_expires_at_unix_ms": supervisor.invitation[
                                        "invitation_expires_at_unix_ms"
                                    ],
                                }
                            self._send(200, {"ok": True, "data": data})
                            return
                    self._send(404, {"ok": False, "error": {"code": "not_found"}})
                except StackError as error:
                    self._send(500, {"ok": False, "error": {"code": error.code, "message": error.message}})

            def do_POST(self):
                if not self._authorized():
                    self._send(401, {"ok": False, "error": {"code": "unauthorized"}})
                    return
                path = self.path.split("?")[0]
                body = self._read_body()
                try:
                    with supervisor.lock:
                        if path == "/v1/seed-event":
                            data = supervisor.seed_event(body.get("kind"))
                        elif path == "/v1/restart":
                            data = supervisor.restart(body.get("target"))
                        else:
                            self._send(404, {"ok": False, "error": {"code": "not_found"}})
                            return
                    self._send(200, {"ok": True, "data": data})
                except StackError as error:
                    self._send(400, {"ok": False, "error": {"code": error.code, "message": error.message}})

        self.http_server = ThreadingHTTPServer(("127.0.0.1", self.control_port), Handler)
        self.http_server.daemon_threads = True
        thread = threading.Thread(target=self.http_server.serve_forever, daemon=True)
        thread.start()
        log_line(self.directory, "http control endpoint started")

    def _contract(self, *, host_online: bool | None = None) -> dict:
        host_online = self.host_online() if host_online is None else host_online
        state_path = self.directory / "state.json"
        client_config = self.directory / "client.toml"
        if not client_config.exists():
            atomic_write(
                client_config,
                'version = 1\nservice = "standalone"\ndata_dir = "./client"\n',
            )
        expected = [
            {"role": "assistant", "text": text, "source": "seed"} for text in self.expected
        ]
        return {
            "schema": SCHEMA,
            "ready": self.health(host_online=host_online),
            "host_online": host_online,
            "run_id": self.run_id,
            "state_path": str(state_path),
            "state_dir": str(self.directory),
            "access_url": f"http://127.0.0.1:{self.ports['access']}",
            "ws_url": f"ws://127.0.0.1:{self.ports['ws']}/v1/ws",
            "invitation_uri": self.invitation["invitation_uri"],
            "invitation_expires_at_unix_ms": self.invitation[
                "invitation_expires_at_unix_ms"
            ],
            "control_url": f"http://127.0.0.1:{self.control_port}",
            "control_token": self.secrets["control-token"],
            "host_id": self.host_id,
            "session_id": self.session_id,
            "expected_transcript": list(self.expected),
            "expected_transcript_detail": expected,
            "expected_message_count": len(self.expected),
            "stream_expectation": {
                "stream_id": "fixture-attempt",
                "preview_text": STREAM_PREVIEW_TEXT,
                "final_text": STREAM_FINAL_TEXT,
            },
            "teardown_marker": self.run_id,
            "teardown_marker_file": str(self.directory / "run.marker"),
            "cleanup_command": [
                sys.executable,
                str(Path(__file__).resolve()),
                "down",
                "--state",
                str(state_path),
            ],
            "cli": {"config": str(client_config)},
            "containers": {},
            "ports": dict(self.ports),
            "known_limitations": [
                "Loopback plaintext HTTP and WebSocket only; no TLS listener.",
                "The WebSocket transport runs inside Access, so it shares the Access process lifetime.",
                "The DSH profile uses a deterministic local provider and disposable state.",
                "Only one ios-stack instance is active at a time.",
                "A physical device cannot reach this host loopback stack.",
            ],
        }

    def write_contract(self, *, host_online: bool | None = None) -> None:
        contract = self._contract(host_online=host_online)
        atomic_write_json(self.directory / "state.json", contract, 0o600)
        lines = [
            f"WHALEREIN_IOS_STACK_STATE={shlex.quote(contract['state_path'])}",
            f"WHALEREIN_IOS_STACK_ACCESS_URL={shlex.quote(contract['access_url'])}",
            f"WHALEREIN_IOS_STACK_WS_URL={shlex.quote(contract['ws_url'])}",
            f"WHALEREIN_IOS_STACK_INVITATION_URI={shlex.quote(contract['invitation_uri'])}",
            f"WHALEREIN_IOS_STACK_CONTROL_URL={shlex.quote(contract['control_url'])}",
            f"WHALEREIN_IOS_STACK_CONTROL_TOKEN={shlex.quote(contract['control_token'])}",
            f"WHALEREIN_IOS_STACK_HOST_ID={contract['host_id']}",
            f"WHALEREIN_IOS_STACK_SESSION_ID={contract['session_id']}",
            f"WHALEREIN_IOS_STACK_TEARDOWN_MARKER={contract['teardown_marker']}",
            f"WHALEREIN_IOS_STACK_STATE_DIR={shlex.quote(contract['state_dir'])}",
        ]
        atomic_write(self.directory / "contract.env", "\n".join(lines) + "\n", 0o600)
        atomic_write(self.directory / "expected.json", json.dumps(
            {"messages": contract["expected_transcript_detail"]}, indent=2
        ) + "\n", 0o600)
        atomic_write(self.directory / "run.marker", self.run_id + "\n", 0o600)
        self.state = contract

    def _write_pids(self) -> None:
        pids = {
            "supervisor": os.getpid(),
            "access": self.access.process.pid if self.access else None,
            "dsh": self.dsh.process.pid if self.dsh else None,
            "plugin": self.plugin.process.pid if self.plugin else None,
        }
        pids["starts"] = {
            str(pid): _process_start(pid) for pid in pids.values() if pid is not None
        }
        pids["control_socket"] = str(self.control_socket)
        atomic_write_json(self.directory / "pids.json", pids, 0o600)

    # ---- lifecycle ------------------------------------------------------

    def start(self) -> None:
        os.makedirs(self.directory, exist_ok=True)
        os.chmod(self.directory, 0o711)
        atomic_write(self.directory / "run.marker", self.run_id + "\n")
        self._write_pids()
        self._load_or_create_secrets()
        self.ports = {
            "access": free_port(),
            "internal": free_port(),
            "ws": free_port(),
            "admin": free_port(),
        }
        self.control_port = free_port()
        self._access_config()
        for name in ("client", "client-secrets", "plugin"):
            path = self.directory / name
            path.mkdir(exist_ok=True)
            os.chmod(path, 0o700)
        self.start_access()
        wait_until("WebSocket readiness", lambda: port_open(self.ports["ws"]), READY_TIMEOUT)
        self.start_fixture()
        self.start_plugin()
        self.create_invitation()
        # Process liveness alone is not readiness: the Host's WebSocket relay
        # must be registered with Access before an XCTest can pair or read.
        wait_until(
            "Host relay registration",
            self.host_online,
            HOST_ONLINE_TIMEOUT,
            child=self.plugin.process,
        )
        self._start_http_control()
        self.ready = True
        self.write_contract()
        self._write_pids()
        log_line(self.directory, f"stack ready run={self.run_id}")

    def host_online(self, timeout: float = 2.0) -> bool:
        """Whether Access reports this run's Host WebSocket relay registered.

        The loopback admin listener is the authoritative relay-presence view:
        `GET /v1/standalone/hosts` reports the WebSocket registry's `online`
        flag. It is independent of process liveness, so a restarted Access
        reports false until the Host's relay reconnects, and a disabled or
        rejected Host also reports false.
        """
        if not self.ports.get("admin") or not self.secrets.get("admin-token"):
            return False
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.ports['admin']}/v1/standalone/hosts",
            headers={"Authorization": f"Bearer {self.secrets['admin-token']}"},
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except (urllib.error.URLError, OSError, ValueError):
            return False
        hosts = payload.get("hosts")
        if not isinstance(hosts, list):
            return False
        return any(
            isinstance(host, dict)
            and host.get("hostId") == self.host_id
            and host.get("online") is True
            for host in hosts
        )

    def health(self, *, host_online: bool | None = None) -> bool:
        """Whether the stack is genuinely usable, not just process-alive.

        Readiness requires every owned process alive, the public WebSocket
        listener open and a proven Host relay registration. A restarted Access
        must not look ready while the Host is still reconnecting. Callers that
        already resolved the presence probe pass `host_online` to avoid a
        second request.
        """
        if not (
            self.ready
            and bool(self.access and self.access.alive())
            and bool(self.dsh and self.dsh.alive())
            and bool(self.plugin and self.plugin.alive())
            and port_open(self.ports["ws"])
        ):
            return False
        return self.host_online() if host_online is None else host_online

    def status(self) -> dict:
        host_online = self.host_online()
        fixture = None
        if self.dsh is not None and self.dsh.alive():
            try:
                fixture = self._source_control("snapshot")
                fixture["running"] = bool(self._native_call("session.state")["state"]["running"])
            except (OSError, RuntimeError, subprocess.SubprocessError):
                fixture = {"error": "fixture_control_failed"}
        pending_approval = None
        if self.last_approval and self.dsh is not None and self.dsh.alive():
            try:
                approvals = self._native_call("approval.list")["items"]
                if any(item["approval_id"] == self.last_approval["approval_id"] for item in approvals):
                    pending_approval = self.last_approval
            except (OSError, RuntimeError, subprocess.SubprocessError):
                pass
        containers: dict[str, str] = {}
        artifacts: dict[str, str] = {}
        if ACCESS_BIN.is_file():
            with ACCESS_BIN.open("rb") as binary:
                artifacts["access"] = hashlib.file_digest(binary, "sha256").hexdigest()
        return {
            "schema": SCHEMA,
            "ready": self.health(host_online=host_online),
            "host_online": host_online,
            "run_id": self.run_id,
            "state_path": str(self.directory / "state.json"),
            "access_url": f"http://127.0.0.1:{self.ports.get('access')}",
            "ws_url": f"ws://127.0.0.1:{self.ports.get('ws')}/v1/ws",
            "control_url": f"http://127.0.0.1:{self.control_port}",
            "host_id": self.host_id,
            "session_id": self.session_id,
            "teardown_marker": self.run_id,
            "processes": {
                "access": bool(self.access and self.access.alive()),
                "dsh": bool(self.dsh and self.dsh.alive()),
                "plugin": bool(self.plugin and self.plugin.alive()),
            },
            "containers": containers,
            "artifacts": artifacts,
            "fixture": fixture,
            "pending_approval": pending_approval,
            "invitation_expires_at_unix_ms": getattr(self, "invitation", {}).get(
                "invitation_expires_at_unix_ms"
            ),
            "expected_transcript": list(self.expected),
        }

    def seed_event(self, kind: str) -> dict:
        if self.dsh is None:
            raise StackError("not_ready", "the fixture is not running")
        result: dict = {"kind": kind}
        if kind == "output":
            result["seq"] = self._source_control("emit")["seq"]
            result["appended_message"] = "fixture output"
            self.expected.append("fixture output")
        elif kind in {"stream", "preview", "final"}:
            if kind != "final":
                self._source_control("preview")
                result["preview_text"] = STREAM_PREVIEW_TEXT
            if kind == "stream":
                try:
                    pause = int(os.environ.get("WHALEREIN_IOS_STACK_PREVIEW_PAUSE_MS", "600"))
                except ValueError:
                    pause = 600
                time.sleep(max(0, min(pause, 5000)) / 1000)
            if kind != "preview":
                self._source_control("final")
                self.expected.append(STREAM_FINAL_TEXT)
                result["appended_message"] = STREAM_FINAL_TEXT
        elif kind == "approval":
            self._make_idle()
            self.model.plan("tool")
            self._native_call("session.send", content="Synthetic simulator approval")
            items = []
            def approval_pending():
                items[:] = self._native_call("approval.list")["items"]
                return len(items) == 1
            wait_until("native approval", approval_pending, CONTROL_TIMEOUT, child=self.dsh.process)
            item = items[0]
            self.last_approval = {
                "approval_id": item["approval_id"], "version": item["version"],
                "tool_name": item["tool_name"], "expires_at_unix_ms": item["expires_at_unix_ms"],
            }
            result["approval"] = self.last_approval
        elif kind == "running":
            self._make_idle()
            self.model.plan(hold=True, hold_before_output=True, hold_timeout=120)
            self._native_call("session.send", content="Synthetic simulator running turn")
            wait_until("native running state", self._is_running, CONTROL_TIMEOUT, child=self.dsh.process)
            result["session_running"] = True
        elif kind == "idle":
            self._make_idle()
            result["session_running"] = False
        else:
            raise StackError("invalid_argument", f"unknown seed event {kind}")
        self.write_contract()
        result["expected_transcript"] = list(self.expected)
        log_line(self.directory, f"seed event {kind}")
        return result

    def _is_running(self):
        return bool(self._native_call("session.state")["state"]["running"])

    def _make_idle(self):
        if self._is_running():
            self._native_call("session.cancel")
            self.model.release.set()
            wait_until("native idle state", lambda: not self._is_running(), CONTROL_TIMEOUT, child=self.dsh.process)

    def refresh_invitation(self) -> dict:
        self.create_invitation()
        self.write_contract()
        return {
            "invitation_uri": self.invitation["invitation_uri"],
            "invitation_expires_at_unix_ms": self.invitation[
                "invitation_expires_at_unix_ms"
            ],
        }

    def restart(self, target: str) -> dict:
        if target == "access":
            if self.access is not None:
                self.access.close()
            self.start_access()
            log_line(self.directory, "access restarted")
            # Do not block on the Host reconnect, but never report the previous
            # run's readiness either: report only what is proven now. The
            # refreshed contract carries the same fields so a consumer reading
            # state.json cannot see a stale `ready: true`.
            host_online = self.host_online()
            self.write_contract(host_online=host_online)
            return {
                "restarted": "access",
                "ready": self.health(host_online=host_online),
                "host_online": host_online,
            }
        if target == "ws":
            # The WebSocket transport lives inside Access, so a transport
            # restart is an Access restart and both recoveries are one path.
            return self.restart("access")
        raise StackError("invalid_argument", f"unknown restart target {target}")

    def shutdown(self) -> dict:
        errors: list[str] = []
        self.stopping.set()
        if self.owner_thread is not None:
            self.owner_thread.join(timeout=2)
        if self.http_server is not None:
            try:
                self.http_server.shutdown()
                self.http_server.server_close()
            except OSError as error:
                errors.append(f"http control: {error}")
            self.http_server = None
        removed: list[str] = []
        for child in (self.plugin, self.access):
            if child is None:
                continue
            try:
                child.close()
            except OSError as error:
                errors.append(f"{child.name}: {error}")
        try:
            self.source.close()
        except OSError:
            errors.append("DSH fixture cleanup failed")
        for name in LEGACY_CONTAINERS:
            try:
                if remove_owned_container(name, self.run_id):
                    removed.append(name)
            except StackError as error:
                errors.append(error.message)
        result = {
            "run_id": self.run_id,
            "removed_containers": removed,
            "processes_stopped": [
                name
                for name, child in (
                    ("plugin", self.plugin),
                    ("dsh", self.dsh),
                    ("access", self.access),
                )
                if child is not None
            ],
            "errors": errors,
        }
        atomic_write_json(self.directory / "down-result.json", result, 0o600)
        log_line(self.directory, "stack stopped")
        return result


# ---- supervisor socket and entry point --------------------------------


def _control_socket_basename(directory: Path) -> str:
    resolved = os.fsencode(str(directory.resolve()))
    digest = hashlib.sha256(resolved).hexdigest()[:12]
    return f"whalerein-ios-{os.getuid()}-{digest}.sock"


def control_socket_path(
    directory: Path, temp_base: str | os.PathLike[str] | None = None
) -> Path:
    """Return the deterministic, short control-socket path for a state directory.

    macOS limits `AF_UNIX` `sun_path` to 104 bytes including the trailing NUL,
    which `.data/ios-stack/current/control.sock` can exceed in a long worktree.
    The supervisor, socket client, `down`, and crash cleanup all derive the same
    per-user, per-state-directory path under the user temp directory before
    `state.json` exists. `temp_base` optionally overrides the caller's current
    `$TMPDIR` with the directory recorded at `up` time. Only the socket moves;
    the state directory layout is unchanged.
    """
    base = Path(temp_base) if temp_base is not None else Path(tempfile.gettempdir())
    return base / _control_socket_basename(directory)


def ensure_control_socket_path(path: Path) -> None:
    """Fail fast when an `AF_UNIX` control socket path cannot be bound."""
    size = len(os.fsencode(str(path)))
    if size > UNIX_SOCKET_PATH_MAX_BYTES:
        raise StackError(
            "control_socket_path_too_long",
            f"control socket path {path} is {size} bytes; the macOS AF_UNIX "
            f"limit is {UNIX_SOCKET_PATH_MAX_BYTES} bytes. Set TMPDIR to a "
            "shorter directory or use a shorter worktree path.",
        )


def validate_control_socket_path(directory: Path, path: Path) -> Path:
    """Validate a recorded or explicitly supplied control-socket location."""
    path = Path(path)
    if not path.is_absolute():
        raise StackError(
            "control_socket_path_invalid",
            f"control socket path {path} must be absolute",
        )
    expected = _control_socket_basename(directory)
    if path.name != expected:
        raise StackError(
            "control_socket_path_invalid",
            f"control socket path {path} must end with {expected}",
        )
    resolved = path.resolve(strict=False)
    state_directory = directory.resolve()
    if resolved == state_directory or state_directory in resolved.parents:
        raise StackError(
            "control_socket_path_invalid",
            "the control socket must stay out of the state directory",
        )
    ensure_control_socket_path(path)
    return path


def read_control_socket_record(directory: Path) -> Path | None:
    """Return the validated socket path recorded by `up`, if one is present."""
    pids = read_json(directory / "pids.json")
    if not isinstance(pids, dict):
        return None
    recorded = pids.get("control_socket")
    if not isinstance(recorded, str) or not recorded:
        return None
    try:
        return validate_control_socket_path(directory, Path(recorded))
    except StackError:
        return None


def resolve_control_socket(directory: Path) -> Path:
    """Resolve the control socket from the run record, or derive it pre-run.

    The socket may live under a different temp directory than the caller's
    current `$TMPDIR` (for example when `up` ran with a short `TMPDIR` and a
    later `status`/`down` does not). A recorded path is used only when it has
    the expected per-state-directory name, stays outside the state directory,
    and fits the platform `AF_UNIX` limit; otherwise the pre-run derivation is
    used.
    """
    recorded = read_control_socket_record(directory)
    if recorded is not None:
        return recorded
    path = control_socket_path(directory)
    ensure_control_socket_path(path)
    return path


def validate_control_socket_file(path: Path) -> None:
    """Refuse to connect to a missing, foreign or group/world-accessible socket."""
    try:
        info = path.lstat()
    except FileNotFoundError as error:
        raise StackError("not_running", "the ios-stack supervisor is not running") from error
    except OSError as error:
        raise StackError(
            "control_socket_unsafe",
            f"cannot inspect the control socket: {error}",
        ) from error
    if not stat.S_ISSOCK(info.st_mode):
        raise StackError(
            "control_socket_unsafe",
            f"control socket path {path} is not a Unix socket",
        )
    if info.st_uid != os.getuid():
        raise StackError(
            "control_socket_unsafe",
            f"control socket {path} is owned by another user",
        )
    if info.st_mode & 0o077:
        raise StackError(
            "control_socket_unsafe",
            f"control socket {path} is group/world accessible",
        )


def remove_control_socket(directory: Path) -> None:
    """Best-effort removal of a stale control socket for a state directory."""
    try:
        path = resolve_control_socket(directory)
        path.unlink()
    except (FileNotFoundError, StackError, OSError):
        pass


def _record_control_failure(directory: Path, error: BaseException) -> None:
    code = error.code if isinstance(error, StackError) else "control_socket_failed"
    message = error.message if isinstance(error, StackError) else str(error)
    atomic_write_json(
        directory / "error.json",
        {"schema": SCHEMA, "code": code, "message": message},
        0o600,
    )
    log_line(directory, f"control socket failed: {code}")


def _control_server(supervisor: Supervisor) -> None:
    path = supervisor.control_socket
    try:
        ensure_control_socket_path(path)
    except StackError as error:
        _record_control_failure(supervisor.directory, error)
        return
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    except OSError as error:
        _record_control_failure(supervisor.directory, error)
        return
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        server.bind(str(path))
        os.chmod(path, 0o600)
        server.listen(8)
        server.settimeout(0.5)
    except OSError as error:
        server.close()
        _record_control_failure(supervisor.directory, error)
        return

    def handle(connection: socket.socket) -> None:
        try:
            with connection, connection.makefile("rwb") as stream:
                line = stream.readline()
                if not line:
                    return
                try:
                    request = json.loads(line)
                except ValueError:
                    response = {"ok": False, "error": {"code": "invalid_request"}}
                else:
                    response = _dispatch(supervisor, request)
                stream.write((json.dumps(response) + "\n").encode("utf-8"))
                stream.flush()
        except (OSError, ValueError):
            pass

    while not supervisor.stopping.is_set():
        try:
            connection, _ = server.accept()
        except TimeoutError:
            continue
        except OSError:
            break
        thread = threading.Thread(target=handle, args=(connection,), daemon=True)
        thread.start()
    server.close()
    try:
        path.unlink()
    except OSError:
        pass


def _dispatch(supervisor: Supervisor, request: dict) -> dict:
    command = request.get("command")
    try:
        with supervisor.lock:
            if command == "ping":
                return {
                    "ok": True,
                    "data": {
                        "ready": supervisor.health(),
                        "run_id": supervisor.run_id,
                    },
                }
            if command == "status":
                return {"ok": True, "data": supervisor.status()}
            if command == "invitation":
                if request.get("refresh"):
                    return {"ok": True, "data": supervisor.refresh_invitation()}
                return {
                    "ok": True,
                    "data": {
                        "invitation_uri": getattr(supervisor, "invitation", {}).get(
                            "invitation_uri"
                        ),
                        "invitation_expires_at_unix_ms": getattr(
                            supervisor, "invitation", {}
                        ).get("invitation_expires_at_unix_ms"),
                    },
                }
            if command == "seed-event":
                return {"ok": True, "data": supervisor.seed_event(request.get("kind"))}
            if command == "restart":
                return {"ok": True, "data": supervisor.restart(request.get("target"))}
            if command == "shutdown":
                supervisor.stopping.set()
                return {"ok": True, "data": {"stopping": True}}
            return {"ok": False, "error": {"code": "unknown_command"}}
    except StackError as error:
        return {"ok": False, "error": {"code": error.code, "message": error.message}}
    except Exception as error:  # noqa: BLE001 - report a bounded failure to the caller
        return {"ok": False, "error": {"code": "internal", "message": str(error)}}


def supervise(directory: Path, control_socket: Path | None = None) -> int:
    directory = directory.resolve()
    try:
        chosen = (
            validate_control_socket_path(directory, control_socket)
            if control_socket is not None
            else control_socket_path(directory)
        )
        ensure_control_socket_path(chosen)
    except StackError as error:
        _record_control_failure(directory, error)
        return 1
    supervisor = Supervisor(directory, chosen)

    def request_stop(_signum, _frame):
        supervisor.stopping.set()

    signal.signal(signal.SIGTERM, request_stop)
    signal.signal(signal.SIGINT, request_stop)
    server_thread = threading.Thread(
        target=_control_server, args=(supervisor,), daemon=True
    )
    server_thread.start()
    try:
        supervisor.start()
    except Exception as error:  # noqa: BLE001 - startup must always clean up
        message = error.message if isinstance(error, StackError) else str(error)
        code = error.code if isinstance(error, StackError) else "internal"
        atomic_write_json(
            directory / "error.json",
            {"schema": SCHEMA, "code": code, "message": message},
            0o600,
        )
        log_line(directory, f"startup failed: {code}")
        supervisor.shutdown()
        return 1
    try:
        while not supervisor.stopping.wait(1.0):
            pass
    finally:
        supervisor.shutdown()
    return 0


# ---- client helpers ----------------------------------------------------


def socket_request(directory: Path, request: dict, timeout: float = 20.0) -> dict:
    path = resolve_control_socket(directory)
    validate_control_socket_file(path)
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.settimeout(timeout)
            client.connect(str(path))
            client.sendall((json.dumps(request) + "\n").encode("utf-8"))
            stream = client.makefile("rb")
            line = stream.readline()
    except (OSError, ValueError) as error:
        raise StackError("not_running", "the ios-stack supervisor is not running") from error
    if not line:
        raise StackError("not_running", "the ios-stack supervisor closed the control socket")
    try:
        response = json.loads(line)
    except ValueError as error:
        raise StackError("internal", "invalid control response") from error
    if not response.get("ok"):
        error = response.get("error") or {}
        raise StackError(error.get("code", "internal"), error.get("message", "control failed"))
    return response.get("data") or {}


def resolve_state(value: str | None) -> tuple[Path, Path]:
    if value is None:
        directory = CURRENT_DIR
    else:
        candidate = Path(value).expanduser()
        if candidate.is_dir():
            directory = candidate
        elif candidate.name == "state.json":
            directory = candidate.parent
        else:
            directory = candidate
    directory = directory.resolve()
    return directory, directory / "state.json"


def print_json(value) -> None:
    sys.stdout.write(json.dumps(value, indent=2, sort_keys=True) + "\n")


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except (ProcessLookupError, PermissionError):
        return False


def _pid_matches(pid: int, needles: list[str]) -> bool:
    completed = run(["ps", "-p", str(pid), "-o", "command="], check=False, timeout=5)
    command = completed.stdout
    return bool(command) and any(needle and needle in command for needle in needles)


def _process_start(pid: int) -> str:
    completed = run(["ps", "-p", str(pid), "-o", "lstart="], check=False, timeout=5)
    return completed.stdout.strip() if completed.returncode == 0 else ""


def _terminate_pid(pid: int, start: str, needles: list[str], grace: float = 5.0) -> bool:
    if not start or start != _process_start(pid) or not _pid_matches(pid, needles):
        return False
    try:
        if os.getpgid(pid) == pid:
            os.killpg(pid, signal.SIGTERM)
        else:
            os.kill(pid, signal.SIGTERM)
    except ProcessLookupError:
        return False
    deadline = time.monotonic() + grace
    while time.monotonic() < deadline:
        if not _pid_alive(pid) or _process_start(pid) != start:
            return True
        time.sleep(0.1)
    if _process_start(pid) != start or not _pid_matches(pid, needles):
        return False
    try:
        if os.getpgid(pid) == pid:
            os.killpg(pid, signal.SIGKILL)
        else:
            os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    return True


def find_owned_pids(directory: Path, run_id: str | None) -> list[int]:
    """Return PIDs whose command line carries this run's unique markers."""
    completed = run(["ps", "-axo", "pid=,command="], check=False, timeout=10)
    found = []
    for line in completed.stdout.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        pid_text, _, command = stripped.partition(" ")
        if not pid_text.isdigit():
            continue
        pid = int(pid_text)
        if pid == os.getpid():
            continue
        markers = [
            f"_supervise --dir {directory}",
            f"{RUN_MARKER_ARG} {run_id}" if run_id else "",
            f"--ios-stack-state {directory}",
            f"--config {directory / 'access.yaml'}",
            f"--patch {directory / 'source/app-server.yml'}",
        ]
        if any(marker and marker in command for marker in markers):
            found.append(pid)
    return found


def resolve_run_id(directory: Path, state: dict | None = None) -> str | None:
    """Return the run identity recorded before an interrupted run became ready.

    The explicit command state and the persisted state file win, because they
    carry the run the caller asked about. An interrupted run (no state.json yet,
    or a down after a failed update) still leaves the teardown marker written
    before supervision started, so the marker is the fallback identity.
    """
    run_id = (state or {}).get("run_id") or (read_json(directory / "state.json") or {}).get(
        "run_id"
    )
    if not run_id:
        try:
            run_id = (directory / "run.marker").read_text().strip()
        except FileNotFoundError:
            pass
    return run_id


def cleanup_run(directory: Path, state: dict | None = None) -> dict:
    """Best-effort cleanup that only touches this run's labelled resources."""
    removed: list[str] = []
    errors: list[str] = []
    pids = read_json(directory / "pids.json") or {}
    run_id = resolve_run_id(directory, state)
    markers = [
        f"_supervise --dir {directory}",
        f"{RUN_MARKER_ARG} {run_id}" if run_id else "",
        f"--ios-stack-state {directory}",
        f"--config {directory / 'access.yaml'}",
        f"--patch {directory / 'source/app-server.yml'}",
    ]
    supervisor_pid = pids.get("supervisor")
    starts = pids.get("starts", {})
    candidates = find_owned_pids(directory, run_id)
    if supervisor_pid in candidates:
        candidates.remove(supervisor_pid)
        candidates.insert(0, supervisor_pid)
    for pid in candidates:
        start = starts.get(str(pid), "")
        if _pid_alive(pid) and not _terminate_pid(pid, start, markers) and _pid_alive(pid):
            errors.append(f"process ownership unverified: {pid}")
    for name in LEGACY_CONTAINERS:
        try:
            if remove_owned_container(name, run_id):
                removed.append(name)
        except StackError as error:
            errors.append(error.message)
    remove_control_socket(directory)
    return {"removed_containers": removed, "errors": errors}


def wait_supervisor_exit(pid: int | None, timeout: float) -> bool:
    if not isinstance(pid, int):
        return True
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _pid_alive(pid):
            return True
        time.sleep(0.1)
    return not _pid_alive(pid)


# ---- commands ----------------------------------------------------------


def lock_stack():
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    try:
        descriptor = open_private_append(DATA_DIR / "update.lock", code="lock_unsafe")
    except OSError as error:
        raise StackError("lock_failed", f"cannot open the stack lock: {error}") from error
    handle = os.fdopen(descriptor, "w", encoding="utf-8")
    try:
        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        handle.close()
        raise StackError("busy", "another ios-stack up/down command is running") from error
    return handle


def ensure_access_binary() -> None:
    BIN_DIR.mkdir(parents=True, exist_ok=True)
    go = shutil.which("go")
    if go is None:
        raise StackError("missing_command", "go is required to build WhaleRein Access")
    run(
        [go, "build", "-buildvcs=false", "-trimpath", "-o", str(ACCESS_BIN), "./" + ACCESS_SOURCE],
        timeout=900,
    )
    if not ACCESS_BIN.exists():
        raise StackError("build_failed", "Access binary was not produced")
    os.chmod(ACCESS_BIN, 0o755)


def ensure_dependencies() -> None:
    if shutil.which("node") is None or shutil.which("npm") is None:
        raise StackError("missing_command", "Node and npm are required for the pinned DSH fixture")
    run(["npm", "ci", "--prefix", str(NATIVE_TOOLS), "--ignore-scripts", "--no-audit", "--no-fund"], timeout=300)
    run(["cargo", "build", "-p", "whalerein-hub-dsh", "--example", "relay_host"], timeout=900)

def healthy_state(directory: Path) -> dict | None:
    state = read_json(directory / "state.json")
    if not state or state.get("schema") != SCHEMA:
        return None
    try:
        ping = socket_request(directory, {"command": "ping"}, timeout=5)
    except StackError:
        return None
    if not ping.get("ready"):
        return None
    return state


def cmd_up(args: argparse.Namespace) -> int:
    directory, _state_path = resolve_state(args.state)
    handle = None
    try:
        socket_path = resolve_control_socket(directory)
        handle = lock_stack()
        if not args.fresh:
            existing = healthy_state(directory)
            if existing is not None:
                sys.stderr.write("ios-stack already running; reusing the existing stack\n")
                if args.env:
                    sys.stdout.write((directory / "contract.env").read_text(encoding="utf-8"))
                else:
                    print_json(existing)
                return 0
        if directory.exists():
            sys.stderr.write("cleaning stale ios-stack state...\n")
            cleanup = cleanup_run(directory)
            if cleanup["errors"]:
                raise StackError("stale_cleanup_failed", "Cannot verify cleanup of the old stack")
            shutil.rmtree(directory)
        sys.stderr.write("building WhaleRein Access from the current worktree...\n")
        ensure_access_binary()
        ensure_dependencies()
        directory.mkdir(parents=True, exist_ok=True)
        os.chmod(directory, 0o711)
        log_path = directory / "supervisor.log"
        try:
            descriptor = open_private_append(log_path)
        except OSError as error:
            raise StackError(
                "log_failed", f"cannot open private log {log_path}: {error}"
            ) from error
        stream = os.fdopen(descriptor, "a", encoding="utf-8")
        process = subprocess.Popen(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "_supervise",
                "--dir",
                str(directory),
                "--control-socket",
                str(socket_path),
            ],
            cwd=str(ROOT),
            stdin=subprocess.DEVNULL,
            stdout=stream,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            text=True,
        )
        stream.close()
        if not (directory / "pids.json").exists():
            atomic_write_json(directory / "pids.json", {
                "supervisor": process.pid,
                "starts": {str(process.pid): _process_start(process.pid)},
                "control_socket": str(socket_path),
            })
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            error = read_json(directory / "error.json")
            if error is not None:
                cleanup_run(directory)
                raise StackError(error.get("code", "startup_failed"), error.get("message", ""))
            if process.poll() is not None:
                tail = ""
                try:
                    tail = log_path.read_text(encoding="utf-8", errors="replace").strip()[-1500:]
                except OSError:
                    pass
                raise StackError(
                    "startup_failed",
                    f"the ios-stack supervisor exited with status {process.returncode}. {tail}",
                )
            state = healthy_state(directory)
            if state is not None:
                if args.env:
                    sys.stdout.write((directory / "contract.env").read_text(encoding="utf-8"))
                else:
                    print_json(state)
                return 0
            time.sleep(0.1)
        cleanup_run(directory)
        raise StackError("timeout", f"ios-stack did not become ready within {int(args.timeout)}s")
    except StackError as error:
        sys.stderr.write(f"ios-stack up failed ({error.code}): {error.message}\n")
        return 1
    finally:
        if handle is not None:
            handle.close()


def cmd_status(args: argparse.Namespace) -> int:
    directory, state_path = resolve_state(args.state)
    state = read_json(state_path)
    if state is None:
        if args.json:
            print_json({"schema": SCHEMA, "ready": False, "state_path": str(state_path)})
        else:
            sys.stderr.write("ios-stack is not running (no state file)\n")
        return 1
    try:
        status = socket_request(directory, {"command": "status"})
    except StackError as error:
        if args.json:
            print_json(
                {
                    "schema": SCHEMA,
                    "ready": False,
                    "state_path": str(state_path),
                    "error": {"code": error.code, "message": error.message},
                }
            )
        else:
            sys.stderr.write(f"ios-stack is not running: {error.message}\n")
        return 1
    if args.json:
        print_json(status)
    else:
        print(f"ready: {status['ready']}")
        print(f"host relay online: {status.get('host_online')}")
        print(f"access: {status['access_url']}")
        print(f"ws: {status['ws_url']}")
        print(f"host: {status['host_id']}")
        print(f"session: {status['session_id']} running={status['fixture']['running']}")
        print(f"state: {status['state_path']}")
    return 0 if status.get("ready") else 1


def cmd_invitation(args: argparse.Namespace) -> int:
    directory, _ = resolve_state(args.state)
    request = {"command": "invitation"}
    if args.refresh:
        request["refresh"] = True
    try:
        data = socket_request(directory, request)
    except StackError as error:
        sys.stderr.write(f"ios-stack invitation failed ({error.code}): {error.message}\n")
        return 1
    if args.json:
        print_json(data)
    else:
        print(data["invitation_uri"])
    return 0


def cmd_seed(args: argparse.Namespace) -> int:
    directory, _ = resolve_state(args.state)
    try:
        data = socket_request(
            directory, {"command": "seed-event", "kind": args.kind}, timeout=30
        )
    except StackError as error:
        sys.stderr.write(f"ios-stack seed-event failed ({error.code}): {error.message}\n")
        return 1
    print_json(data)
    return 0


def cmd_restart(args: argparse.Namespace) -> int:
    directory, _ = resolve_state(args.state)
    try:
        data = socket_request(
            directory, {"command": "restart", "target": args.target}, timeout=180
        )
    except StackError as error:
        sys.stderr.write(f"ios-stack restart failed ({error.code}): {error.message}\n")
        return 1
    print_json(data)
    return 0


def cmd_down(args: argparse.Namespace) -> int:
    directory, state_path = resolve_state(args.state)
    try:
        handle = lock_stack()
    except StackError as error:
        sys.stderr.write(f"ios-stack down failed ({error.code}): {error.message}\n")
        return 1
    try:
        state = read_json(state_path)
        pids = read_json(directory / "pids.json") or {}
        socket_path = None
        try:
            socket_path = resolve_control_socket(directory)
        except StackError:
            pass
        if socket_path is not None and socket_path.exists():
            try:
                socket_request(directory, {"command": "shutdown"}, timeout=10)
            except StackError:
                pass
        wait_supervisor_exit(pids.get("supervisor"), 30)
        cleanup = cleanup_run(directory, state)
        result = {
            "schema": SCHEMA,
            "cleaned": not cleanup["errors"],
            "removed_containers": cleanup["removed_containers"],
            "errors": cleanup["errors"],
            "state_path": str(state_path),
        }
        remaining = []
        for name in LEGACY_CONTAINERS:
            try:
                info = container_info(name)
            except StackError as error:
                if error.message not in cleanup["errors"]:
                    cleanup["errors"].append(error.message)
                continue
            if info is not None:
                remaining.append(name)
        for pid in find_owned_pids(directory, resolve_run_id(directory, state)):
            remaining.append(f"pid:{pid}")
        result["remaining"] = remaining
        if remaining or cleanup["errors"]:
            result["cleaned"] = False
        else:
            shutil.rmtree(directory, ignore_errors=True)
            result["state_path_removed"] = not directory.exists()
        DATA_DIR.mkdir(parents=True, exist_ok=True)
        atomic_write_json(DATA_DIR / "last-down.json", result, 0o600)
        print_json(result)
        return 0 if result["cleaned"] else 1
    except StackError as error:
        sys.stderr.write(f"ios-stack down failed ({error.code}): {error.message}\n")
        return 1
    finally:
        handle.close()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="ios-stack",
        description="Disposable loopback WhaleRein stack for iOS Integration tests.",
    )
    parser.add_argument(
        "--state",
        default=None,
        help="path to state.json or its run directory (default: .data/ios-stack/current)",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    def add_state(parser: argparse.ArgumentParser) -> None:
        parser.add_argument(
            "--state",
            default=None,
            help="path to state.json or its run directory",
        )

    up = subparsers.add_parser("up", help="start the stack and print the JSON contract")
    add_state(up)
    up.add_argument("--fresh", action="store_true", help="replace any running stack")
    up.add_argument("--env", action="store_true", help="print the shell env contract")
    up.add_argument("--timeout", type=float, default=DEFAULT_UP_TIMEOUT)
    up.set_defaults(handler=cmd_up)

    status = subparsers.add_parser("status", help="report stack readiness")
    add_state(status)
    status.add_argument("--json", action="store_true")
    status.set_defaults(handler=cmd_status)

    invitation = subparsers.add_parser("invitation", help="print a pairing invitation")
    add_state(invitation)
    invitation.add_argument("--json", action="store_true")
    invitation.add_argument("--refresh", action="store_true", help="mint a fresh invitation")
    invitation.set_defaults(handler=cmd_invitation)

    seed = subparsers.add_parser("seed-event", help="drive the fixture source")
    add_state(seed)
    seed.add_argument(
        "kind",
        choices=["output", "stream", "preview", "final", "approval", "running", "idle"],
        help="fixture event to produce",
    )
    seed.set_defaults(handler=cmd_seed)

    restart = subparsers.add_parser("restart", help="restart Access (transport is in-process)")
    add_state(restart)
    restart.add_argument("target", choices=["access", "ws"])
    restart.set_defaults(handler=cmd_restart)

    down = subparsers.add_parser("down", help="stop the stack and verify cleanup")
    add_state(down)
    down.set_defaults(handler=cmd_down)

    supervise_parser = subparsers.add_parser("_supervise")
    add_state(supervise_parser)
    supervise_parser.add_argument("--dir", required=True)
    supervise_parser.add_argument("--control-socket", default=None)
    supervise_parser.set_defaults(
        handler=lambda args: supervise(
            Path(args.dir),
            Path(args.control_socket) if args.control_socket else None,
        )
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.handler(args))


if __name__ == "__main__":
    sys.exit(main())
