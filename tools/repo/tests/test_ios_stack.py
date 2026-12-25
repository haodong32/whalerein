"""Failure handling for the disposable iOS loopback stack control tool."""

import argparse
import hashlib
import importlib.util
import json
import os
import shutil
import socket
import tempfile
import threading
from contextlib import contextmanager
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "tools" / "ios-stack" / "ios_stack.py"

pytestmark = pytest.mark.skipif(
    os.name == "nt", reason="ios-stack control uses POSIX locking and process groups"
)


@pytest.fixture
def stack(monkeypatch, tmp_path):
    spec = importlib.util.spec_from_file_location("ios_stack_under_test", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "DATA_DIR", tmp_path / "data")
    return module


@contextmanager
def held_lock(module):
    import fcntl

    module.DATA_DIR.mkdir(parents=True, exist_ok=True)
    handle = os.open(module.DATA_DIR / "update.lock", os.O_CREAT | os.O_WRONLY, 0o600)
    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        yield
    finally:
        os.close(handle)


@contextmanager
def unix_control_server(path, seen):
    """Serve a few scripted control responses on one real AF_UNIX socket."""
    path.parent.mkdir(parents=True, exist_ok=True)
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(str(path))
    os.chmod(path, 0o600)
    server.listen(4)
    server.settimeout(0.1)
    stopping = threading.Event()

    def serve():
        while not stopping.is_set():
            try:
                connection, _ = server.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            with connection:
                data = b""
                while not data.endswith(b"\n"):
                    chunk = connection.recv(4096)
                    if not chunk:
                        break
                    data += chunk
                if not data:
                    continue
                try:
                    request = json.loads(data.decode("utf-8"))
                except ValueError:
                    continue
                seen.append(request)
                command = request.get("command")
                if command == "status":
                    response = {
                        "ok": True,
                        "data": {
                            "ready": True,
                            "access_url": "http://127.0.0.1:1",
                            "ws_url": "ws://127.0.0.1:2",
                            "host_id": "host-1",
                            "session_id": "session-1",
                            "fixture": {"running": False},
                            "state_path": str(path.parent / "state.json"),
                        },
                    }
                elif command == "restart":
                    response = {"ok": True, "data": {"restarted": "access"}}
                elif command == "shutdown":
                    response = {"ok": True, "data": {"stopping": True}}
                    stopping.set()
                else:
                    response = {"ok": True, "data": {}}
                connection.sendall((json.dumps(response) + "\n").encode("utf-8"))

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    try:
        yield
    finally:
        stopping.set()
        server.close()
        thread.join(timeout=2)
        try:
            path.unlink()
        except FileNotFoundError:
            pass


@contextmanager
def short_temp_dir(prefix="whalerein-ios-test-"):
    """A short /tmp directory for real AF_UNIX binds (pytest tmp_path is too long)."""
    path = Path(tempfile.mkdtemp(prefix=prefix, dir="/tmp"))
    try:
        yield path
    finally:
        shutil.rmtree(path, ignore_errors=True)


def test_up_reports_a_held_stack_lock_without_a_traceback(stack, tmp_path, capsys):
    with held_lock(stack):
        result = stack.cmd_up(
            argparse.Namespace(state=str(tmp_path / "run"), fresh=False, env=False, timeout=1)
        )

    captured = capsys.readouterr()
    assert result == 1
    assert "busy" in captured.err
    assert "Traceback" not in captured.err


def test_down_reports_a_held_stack_lock_without_a_traceback(stack, tmp_path, capsys):
    with held_lock(stack):
        result = stack.cmd_down(argparse.Namespace(state=str(tmp_path / "run")))

    captured = capsys.readouterr()
    assert result == 1
    assert "busy" in captured.err
    assert "Traceback" not in captured.err


def test_down_reports_an_unreachable_docker_daemon_instead_of_crashing(
    stack, tmp_path, monkeypatch, capsys
):
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    docker = fake_bin / "docker"
    docker.write_text("#!/bin/sh\necho 'Cannot connect to the Docker daemon' >&2\nexit 1\n")
    docker.chmod(0o755)
    monkeypatch.setenv("PATH", f"{fake_bin}{os.pathsep}{os.environ['PATH']}")

    run = tmp_path / "run"
    run.mkdir()
    (run / "state.json").write_text(json.dumps({"schema": stack.SCHEMA, "run_id": "run-1"}))

    result = stack.cmd_down(argparse.Namespace(state=str(run)))

    captured = capsys.readouterr()
    assert result == 1
    assert "Traceback" not in captured.err
    payload = json.loads(captured.out)
    assert payload["cleaned"] is False
    assert payload["remaining"] == []
    assert any("Cannot verify container" in error for error in payload["errors"])
    assert run.exists(), "an unverified cleanup must preserve the run directory"
    assert (stack.DATA_DIR / "last-down.json").exists()


def test_cleanup_removes_both_legacy_labelled_containers(stack, tmp_path, monkeypatch):
    run = tmp_path / "run"
    run.mkdir()
    removed = []
    monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])

    def remove(name, run_id):
        removed.append(name)
        return True

    monkeypatch.setattr(stack, "remove_owned_container", remove)
    result = stack.cleanup_run(run, {"run_id": "run-1"})

    assert removed == [stack.LEGACY_POSTGRES_CONTAINER, stack.LEGACY_MOSQUITTO_CONTAINER]
    assert result["removed_containers"] == removed


def test_down_verifies_both_legacy_labelled_containers(stack, tmp_path, monkeypatch, capsys):
    run = tmp_path / "run"
    run.mkdir()
    (run / "state.json").write_text(json.dumps({"schema": stack.SCHEMA, "run_id": "run-1"}))
    checked = []
    monkeypatch.setattr(
        stack,
        "cleanup_run",
        lambda directory, state=None: {
            "removed_containers": [],
            "errors": [],
        },
    )
    monkeypatch.setattr(stack, "container_info", lambda name: checked.append(name) or None)
    monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])

    result = stack.cmd_down(argparse.Namespace(state=str(run)))

    assert result == 0
    assert checked == [stack.LEGACY_POSTGRES_CONTAINER, stack.LEGACY_MOSQUITTO_CONTAINER]


def test_down_refuses_legacy_containers_without_a_recorded_run_identity(
    stack, tmp_path, monkeypatch, capsys
):
    run = tmp_path / "missing-run"
    labels = {
        stack.LABEL_STACK: "1",
        stack.LABEL_WORKTREE: stack.WORKTREE_ID,
        stack.LABEL_RUN: "other-run",
    }
    monkeypatch.setattr(
        stack,
        "container_info",
        lambda name: {
            "id": "container-id",
            "image": "legacy-image",
            "state": {"Status": "running"},
            "labels": labels,
        },
    )
    monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])

    result = stack.cmd_down(argparse.Namespace(state=str(run)))

    captured = capsys.readouterr()
    assert result == 1
    payload = json.loads(captured.out)
    assert payload["cleaned"] is False
    assert payload["remaining"] == [
        stack.LEGACY_POSTGRES_CONTAINER,
        stack.LEGACY_MOSQUITTO_CONTAINER,
    ]
    assert any("does not belong to this run" in error for error in payload["errors"])
    assert not run.exists()
    assert (stack.DATA_DIR / "last-down.json").exists()


def test_down_uses_the_run_marker_after_an_interrupted_run(stack, tmp_path, monkeypatch, capsys):
    run = tmp_path / "run"
    run.mkdir()
    # An interrupted run never reached state.json; only the teardown marker
    # written before supervision started records its identity.
    (run / "run.marker").write_text("run-from-marker\n")
    monkeypatch.setattr(stack, "container_info", lambda name: None)
    monkeypatch.setattr(stack, "_pid_alive", lambda pid: False)
    seen = []

    def owned_pids(directory, run_id):
        seen.append(run_id)
        return [4242] if run_id == "run-from-marker" else []

    monkeypatch.setattr(stack, "find_owned_pids", owned_pids)

    result = stack.cmd_down(argparse.Namespace(state=str(run)))

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert result == 1
    assert seen and set(seen) == {"run-from-marker"}, (
        "down must scan with the run.marker fallback after an interrupted run"
    )
    assert payload["remaining"] == ["pid:4242"]
    assert run.exists(), "a run with surviving processes keeps its directory"


def test_control_socket_path_is_deterministic_short_and_outside_state(stack, tmp_path, monkeypatch):
    temp = Path("/tmp")
    monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(temp))
    first = tmp_path / "run one"
    second = tmp_path / "run two"

    path = stack.control_socket_path(first)
    digest = hashlib.sha256(os.fsencode(str(first.resolve()))).hexdigest()[:12]

    assert path == stack.control_socket_path(first), "the path must be deterministic"
    assert path != stack.control_socket_path(second), "state directories must not share a socket"
    assert path.parent == temp
    assert path.name == f"whalerein-ios-{os.getuid()}-{digest}.sock"
    assert len(os.fsencode(str(path))) <= stack.UNIX_SOCKET_PATH_MAX_BYTES <= 103
    assert not str(path).startswith(str(first.resolve())), (
        "the control socket must stay out of the state directory"
    )
    stack.ensure_control_socket_path(path)


def test_control_socket_path_too_long_fails_fast_before_startup(
    stack, tmp_path, monkeypatch, capsys
):
    long_temp = tmp_path / ("temp-" + "x" * 120)
    monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(long_temp))
    monkeypatch.setattr(
        stack,
        "ensure_access_binary",
        lambda: pytest.fail("up must reject the socket path before building"),
    )
    monkeypatch.setattr(
        stack,
        "ensure_dependencies",
        lambda: pytest.fail("up must reject the socket path before building"),
    )
    run = tmp_path / "run"

    result = stack.cmd_up(argparse.Namespace(state=str(run), fresh=False, env=False, timeout=1))

    captured = capsys.readouterr()
    assert result == 1
    assert "control_socket_path_too_long" in captured.err
    assert "103" in captured.err
    assert "Traceback" not in captured.err
    assert not run.exists(), "nothing should be started for an unbindable socket path"


def test_cleanup_removes_stale_control_socket(stack, tmp_path, monkeypatch):
    temp = Path("/tmp")
    monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(temp))
    run = tmp_path / "run"
    run.mkdir()
    socket_path = stack.control_socket_path(run)
    socket_path.write_text("stale", encoding="utf-8")
    socket_path.chmod(0o600)
    monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])
    monkeypatch.setattr(stack, "remove_owned_container", lambda name, run_id: False)

    stack.cleanup_run(run, {"run_id": "run-1"})

    assert not socket_path.exists(), "cleanup must remove a stale control socket"


def test_recorded_control_socket_path_survives_different_gettempdir(stack, tmp_path, monkeypatch):
    with short_temp_dir("wrt-a-") as first_temp, short_temp_dir("wrt-b-") as second_temp:
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(first_temp))
        recorded = stack.control_socket_path(run)
        (run / "pids.json").write_text(
            json.dumps({"control_socket": str(recorded)}), encoding="utf-8"
        )
        assert recorded.parent == first_temp

        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(second_temp))
        assert stack.control_socket_path(run).parent == second_temp
        assert stack.resolve_control_socket(run) == recorded

        # A malformed record is not trusted; resolution falls back to the
        # pre-run derivation under the caller's current temp directory.
        (run / "pids.json").write_text(
            json.dumps({"control_socket": str(second_temp / "foreign.sock")}),
            encoding="utf-8",
        )
        assert stack.resolve_control_socket(run) == stack.control_socket_path(run)


def test_control_socket_file_ownership_and_mode_are_validated(stack, tmp_path, monkeypatch):
    with short_temp_dir() as temp:
        run = tmp_path / "run"
        run.mkdir()
        path = stack.control_socket_path(run, temp)
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        server.bind(str(path))
        try:
            os.chmod(path, 0o600)
            stack.validate_control_socket_file(path)

            os.chmod(path, 0o644)
            with pytest.raises(stack.StackError) as error:
                stack.validate_control_socket_file(path)
            assert error.value.code == "control_socket_unsafe"

            os.chmod(path, 0o600)
            original_getuid = os.getuid
            with monkeypatch.context() as patch:
                patch.setattr(stack.os, "getuid", lambda: original_getuid() + 1)
                with pytest.raises(stack.StackError) as error:
                    stack.validate_control_socket_file(path)
                assert error.value.code == "control_socket_unsafe"
        finally:
            server.close()
            path.unlink(missing_ok=True)

        path.write_text("not a socket", encoding="utf-8")
        with pytest.raises(stack.StackError) as error:
            stack.validate_control_socket_file(path)
        assert error.value.code == "control_socket_unsafe"


def test_status_and_restart_use_recorded_socket_across_tmpdir(stack, tmp_path, monkeypatch, capsys):
    with short_temp_dir("wrt-a-") as first_temp, short_temp_dir("wrt-b-") as second_temp:
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(first_temp))
        recorded = stack.control_socket_path(run)
        (run / "state.json").write_text(
            json.dumps({"schema": stack.SCHEMA, "run_id": "run-1"}), encoding="utf-8"
        )
        (run / "pids.json").write_text(
            json.dumps({"supervisor": None, "control_socket": str(recorded)}),
            encoding="utf-8",
        )
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(second_temp))
        seen = []
        with unix_control_server(recorded, seen):
            assert stack.cmd_status(argparse.Namespace(state=str(run), json=True)) == 0
            status = json.loads(capsys.readouterr().out)
            assert status["ready"] is True
            assert stack.cmd_restart(argparse.Namespace(state=str(run), target="access")) == 0
            assert json.loads(capsys.readouterr().out)["restarted"] == "access"
        assert [request["command"] for request in seen] == ["status", "restart"]


def test_up_reuses_recorded_socket_when_current_tmpdir_would_be_too_long(
    stack, tmp_path, monkeypatch, capsys
):
    with short_temp_dir("wrt-short-") as short_temp:
        long_temp = tmp_path / ("long-" + "x" * 120)
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(short_temp))
        recorded = stack.control_socket_path(run)
        (run / "pids.json").write_text(
            json.dumps({"control_socket": str(recorded)}), encoding="utf-8"
        )
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(long_temp))
        monkeypatch.setattr(
            stack,
            "healthy_state",
            lambda directory: {"schema": stack.SCHEMA, "reused": True},
        )
        result = stack.cmd_up(argparse.Namespace(state=str(run), fresh=False, env=False, timeout=1))
        assert result == 0, capsys.readouterr().err
        assert json.loads(capsys.readouterr().out)["reused"] is True


def test_up_passes_the_recorded_socket_to_the_supervisor(stack, tmp_path, monkeypatch, capsys):
    with short_temp_dir("wrt-short-") as short_temp:
        long_temp = tmp_path / ("long-" + "x" * 120)
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(short_temp))
        recorded = stack.control_socket_path(run)
        (run / "pids.json").write_text(
            json.dumps({"control_socket": str(recorded)}), encoding="utf-8"
        )
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(long_temp))
        calls = []

        class FakeProcess:
            pid = 424242

            def poll(self):
                return None

        def fake_popen(argv, **kwargs):
            calls.append(argv)
            return FakeProcess()

        monkeypatch.setattr(stack.subprocess, "Popen", fake_popen)
        monkeypatch.setattr(stack, "_process_start", lambda pid: "fake-start")
        monkeypatch.setattr(stack, "ensure_access_binary", lambda: None)
        monkeypatch.setattr(stack, "ensure_dependencies", lambda: None)
        monkeypatch.setattr(
            stack,
            "cleanup_run",
            lambda directory, state=None: {"removed_containers": [], "errors": []},
        )
        monkeypatch.setattr(
            stack,
            "healthy_state",
            lambda directory: {"schema": stack.SCHEMA, "ready": True},
        )
        result = stack.cmd_up(argparse.Namespace(state=str(run), fresh=True, env=False, timeout=2))
        assert result == 0, capsys.readouterr().err
        assert json.loads(capsys.readouterr().out)["ready"] is True
        assert len(calls) == 1
        argv = calls[0]
        assert argv[argv.index("--control-socket") + 1] == str(recorded)
        pids = json.loads((run / "pids.json").read_text(encoding="utf-8"))
        assert pids["control_socket"] == str(recorded)


def test_supervisor_records_and_accepts_the_selected_control_socket(stack, tmp_path):
    with short_temp_dir() as temp:
        run = tmp_path / "run"
        run.mkdir()
        recorded = stack.control_socket_path(run, temp)
        supervisor = stack.Supervisor(run, recorded)
        supervisor._write_pids()
        pids = json.loads((run / "pids.json").read_text(encoding="utf-8"))
        assert pids["control_socket"] == str(recorded)
        assert str(recorded) not in pids["starts"], "the socket path must not be treated as a PID"

        parsed = stack.build_parser().parse_args(
            ["_supervise", "--dir", str(run), "--control-socket", str(recorded)]
        )
        assert parsed.control_socket == str(recorded)


def test_down_uses_recorded_socket_across_tmpdir(stack, tmp_path, monkeypatch, capsys):
    with short_temp_dir("wrt-a-") as first_temp, short_temp_dir("wrt-b-") as second_temp:
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(first_temp))
        recorded = stack.control_socket_path(run)
        (run / "state.json").write_text(
            json.dumps({"schema": stack.SCHEMA, "run_id": "run-1"}), encoding="utf-8"
        )
        (run / "pids.json").write_text(
            json.dumps({"supervisor": None, "control_socket": str(recorded)}),
            encoding="utf-8",
        )
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(second_temp))
        monkeypatch.setattr(stack, "wait_supervisor_exit", lambda pid, timeout: True)
        monkeypatch.setattr(
            stack,
            "cleanup_run",
            lambda directory, state=None: {"removed_containers": [], "errors": []},
        )
        monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])
        monkeypatch.setattr(stack, "container_info", lambda name: None)
        seen = []
        with unix_control_server(recorded, seen):
            result = stack.cmd_down(argparse.Namespace(state=str(run)))
        assert result == 0, capsys.readouterr().err
        assert json.loads(capsys.readouterr().out)["cleaned"] is True
        assert [request["command"] for request in seen] == ["shutdown"]


def test_cleanup_removes_recorded_socket_across_tmpdir(stack, tmp_path, monkeypatch):
    with short_temp_dir("wrt-a-") as first_temp, short_temp_dir("wrt-b-") as second_temp:
        run = tmp_path / "run"
        run.mkdir()
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(first_temp))
        recorded = stack.control_socket_path(run)
        (run / "pids.json").write_text(
            json.dumps({"control_socket": str(recorded)}), encoding="utf-8"
        )
        recorded.write_text("stale", encoding="utf-8")
        recorded.chmod(0o600)
        monkeypatch.setattr(stack.tempfile, "gettempdir", lambda: str(second_temp))
        monkeypatch.setattr(stack, "find_owned_pids", lambda directory, run_id: [])
        monkeypatch.setattr(stack, "remove_owned_container", lambda name, run_id: False)

        stack.cleanup_run(run, {"run_id": "run-1"})

        assert not recorded.exists(), "cleanup must remove the recorded socket"


class _AliveChild:
    """A process double that reports alive and tolerates close()."""

    def __init__(self, alive=True):
        self._alive = alive

    def alive(self):
        return self._alive

    def close(self):
        self._alive = False


def _ready_supervisor(stack, tmp_path, monkeypatch):
    """A Supervisor whose processes and ports look alive, relay unproven."""
    run = tmp_path / "run"
    run.mkdir()
    supervisor = stack.Supervisor(run, run / "control.sock")
    supervisor.ready = True
    supervisor.ports = {"access": 1, "internal": 2, "ws": 3, "admin": 4}
    supervisor.control_port = 5
    supervisor.secrets = {"admin-token": "admin-token", "control-token": "control-token"}
    supervisor.host_id = "host-readiness-test"
    supervisor.session_id = "session-readiness"
    supervisor.expected = ["fixture output", "fixture output"]
    supervisor.invitation = {
        "invitation_uri": "whalerein://pair?v=1&access=x&host=h&token=t&exp=1",
        "invitation_expires_at_unix_ms": 1,
    }
    supervisor.runtime = str(tmp_path / "runtime")
    supervisor.access = _AliveChild()
    supervisor.dsh = _AliveChild()
    supervisor.plugin = _AliveChild()
    monkeypatch.setattr(stack, "port_open", lambda port, timeout=0.5: True)
    monkeypatch.setattr(stack, "ACCESS_BIN", tmp_path / "missing-access")
    return supervisor


@contextmanager
def admin_presence_server(stack, state):
    """Serve the loopback admin presence route with mutable relay state."""

    class Handler(stack.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/v1/standalone/hosts":
                self.send_error(404)
                return
            if self.headers.get("Authorization") != "Bearer admin-token":
                self.send_error(401)
                return
            body = json.dumps(
                {"hosts": [{"hostId": state["host_id"], "online": state["online"]}]}
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    server = stack.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        state["port"] = server.server_address[1]
        yield state
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)


def test_health_requires_the_host_relay_registration(stack, tmp_path, monkeypatch):
    """Live processes without a registered Host relay are not a ready stack."""
    supervisor = _ready_supervisor(stack, tmp_path, monkeypatch)
    monkeypatch.setattr(supervisor, "host_online", lambda **kwargs: False)
    assert supervisor.health() is False, "process liveness alone must not be ready"
    monkeypatch.setattr(supervisor, "host_online", lambda **kwargs: True)
    assert supervisor.health() is True


def test_host_online_requires_the_runs_registered_host_and_admin_bearer(
    stack, tmp_path, monkeypatch
):
    """Presence is the run's own Host marked online by the loopback admin route."""
    supervisor = _ready_supervisor(stack, tmp_path, monkeypatch)
    with admin_presence_server(stack, {"host_id": supervisor.host_id, "online": False}) as state:
        supervisor.ports["admin"] = state["port"]
        assert supervisor.host_online() is False, "a disconnected relay is not online"
        state["online"] = True
        assert supervisor.host_online() is True
        state["host_id"] = "host-someone-else"
        assert supervisor.host_online() is False, "another Host's presence must not count"
        state["host_id"] = supervisor.host_id
        supervisor.secrets["admin-token"] = "wrong-token"
        assert supervisor.host_online() is False, "the probe must present the admin bearer"


def test_restart_access_reports_only_proven_readiness(stack, tmp_path, monkeypatch):
    """A restarted Access cannot report ready before the Host relay answers."""
    supervisor = _ready_supervisor(stack, tmp_path, monkeypatch)

    def fake_start_access(**_kwargs):
        supervisor.access = _AliveChild()

    monkeypatch.setattr(supervisor, "start_access", fake_start_access)
    with admin_presence_server(stack, {"host_id": supervisor.host_id, "online": False}) as state:
        supervisor.ports["admin"] = state["port"]
        result = supervisor.restart("access")
        assert result == {"restarted": "access", "ready": False, "host_online": False}
        contract = json.loads((tmp_path / "run" / "state.json").read_text(encoding="utf-8"))
        assert contract["ready"] is False, "a stale ready must not survive an Access restart"
        assert contract["host_online"] is False
        status = supervisor.status()
        assert status["ready"] is False
        assert status["host_online"] is False

        state["online"] = True
        result = supervisor.restart("access")
        assert result == {"restarted": "access", "ready": True, "host_online": True}
        contract = json.loads((tmp_path / "run" / "state.json").read_text(encoding="utf-8"))
        assert contract["ready"] is True
        assert contract["host_online"] is True


# ---- private file boundaries (atomic_write, logs, locks, secrets) ----


def test_atomic_write_never_follows_a_planted_predictable_temp_symlink(stack, tmp_path):
    target = tmp_path / "contract.env"
    target.write_text("previous\n", encoding="utf-8")
    victim = tmp_path / "victim"
    victim.write_text("keep-me\n", encoding="utf-8")
    victim.chmod(0o644)
    target.with_name(target.name + ".tmp").symlink_to(victim)

    secret = "WHALEREIN_IOS_STACK_CONTROL_TOKEN=fixture-secret\n"
    stack.atomic_write(target, secret)

    assert victim.read_text(encoding="utf-8") == "keep-me\n", "a planted temp symlink was followed"
    assert victim.stat().st_mode & 0o777 == 0o644
    assert not target.is_symlink()
    assert target.read_text(encoding="utf-8") == secret
    assert target.stat().st_mode & 0o777 == 0o600


def test_failed_atomic_replace_leaves_no_secret_temporary(stack, tmp_path, monkeypatch):
    target = tmp_path / "contract.env"
    stack.atomic_write(target, "previous\n")
    secret = "WHALEREIN_IOS_STACK_CONTROL_TOKEN=fixture-secret\n"

    def fail(source, destination):
        raise OSError("disk full")

    monkeypatch.setattr(stack.os, "replace", fail)
    with pytest.raises(OSError, match="disk full"):
        stack.atomic_write(target, secret)

    assert target.read_text(encoding="utf-8") == "previous\n"
    assert sorted(path.name for path in tmp_path.iterdir()) == [target.name], (
        "a failed replace must remove the secret temporary"
    )
    assert all(
        "fixture-secret" not in path.read_text(encoding="utf-8", errors="replace")
        for path in tmp_path.iterdir()
    )


@pytest.mark.parametrize("mode", [0o600, 0o644])
def test_atomic_write_uses_a_unique_private_temporary_and_preserves_mode(
    stack, tmp_path, monkeypatch, mode
):
    target = tmp_path / "pids.json"
    observed = []
    real_replace = stack.os.replace

    def record(source, destination):
        source = Path(source)
        observed.append(
            (
                source,
                source.stat().st_mode & 0o777,
                source.read_text(encoding="utf-8"),
                Path(destination),
            )
        )
        return real_replace(source, destination)

    monkeypatch.setattr(stack.os, "replace", record)
    stack.atomic_write(target, "first\n", mode)
    stack.atomic_write(target, "second\n", mode)

    assert len(observed) == 2
    assert observed[0][0] != observed[1][0], "each write must own a unique temporary"
    assert all(source.parent == target.parent for source, *_ in observed)
    assert all(source.name != target.name + ".tmp" for source, *_ in observed)
    assert {entry[1] for entry in observed} == {mode}, "the mode applies before replacement"
    assert observed[-1][2] == "second\n"
    assert target.read_text(encoding="utf-8") == "second\n"
    assert target.stat().st_mode & 0o777 == mode
    assert sorted(path.name for path in tmp_path.iterdir()) == [target.name]


def test_concurrent_atomic_writes_do_not_share_a_temporary(stack, tmp_path, monkeypatch):
    target = tmp_path / "contract.env"
    barrier = threading.Barrier(2, timeout=5)
    real_replace = stack.os.replace

    def synchronized(source, destination):
        barrier.wait()
        return real_replace(source, destination)

    monkeypatch.setattr(stack.os, "replace", synchronized)
    errors = []

    def writer(content):
        try:
            stack.atomic_write(target, content)
        except BaseException as error:  # pragma: no cover - asserted empty below
            errors.append(error)

    threads = [
        threading.Thread(target=writer, args=(f"TOKEN={name}\n",)) for name in ("one", "two")
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=10)

    assert all(not thread.is_alive() for thread in threads)
    assert not errors, errors
    assert target.read_text(encoding="utf-8") in {"TOKEN=one\n", "TOKEN=two\n"}
    assert sorted(path.name for path in tmp_path.iterdir()) == [target.name]


def test_atomic_write_json_keeps_the_private_default_mode(stack, tmp_path):
    target = tmp_path / "state.json"
    stack.atomic_write_json(target, {"ready": True})
    assert json.loads(target.read_text(encoding="utf-8")) == {"ready": True}
    assert target.stat().st_mode & 0o777 == 0o600


def test_log_line_refuses_a_planted_supervisor_log_symlink(stack, tmp_path):
    run = tmp_path / "run"
    run.mkdir()
    victim = tmp_path / "victim"
    victim.write_text("keep-me\n", encoding="utf-8")
    (run / "supervisor.log").symlink_to(victim)

    stack.log_line(run, "stack ready run=fixture")

    assert victim.read_text(encoding="utf-8") == "keep-me\n", "the log symlink was followed"


def test_log_line_creates_and_tightens_a_private_supervisor_log(stack, tmp_path):
    run = tmp_path / "run"
    run.mkdir()
    log = run / "supervisor.log"

    stack.log_line(run, "created")
    assert log.stat().st_mode & 0o777 == 0o600
    assert log.read_text(encoding="utf-8").endswith(" created\n")

    log.chmod(0o644)
    stack.log_line(run, "tightened")
    assert log.stat().st_mode & 0o777 == 0o600
    lines = log.read_text(encoding="utf-8").splitlines()
    assert any(line.endswith(" created") for line in lines)
    assert any(line.endswith(" tightened") for line in lines)


def test_component_log_refuses_a_planted_symlink_before_spawning(stack, tmp_path, monkeypatch):
    run = tmp_path / "run"
    run.mkdir()
    victim = tmp_path / "victim"
    victim.write_text("keep-me\n", encoding="utf-8")
    log_path = run / "access.log"
    log_path.symlink_to(victim)
    spawned = []

    class FakeProcess:
        pid = 424242

        def poll(self):
            return 0

    def fake_popen(argv, **kwargs):
        spawned.append(argv)
        kwargs["stdout"].write("component output\n")
        kwargs["stdout"].flush()
        return FakeProcess()

    monkeypatch.setattr(stack.subprocess, "Popen", fake_popen)

    with pytest.raises(stack.StackError) as error:
        stack.Child("access", ["/bin/echo", "component output"], env={}, log_path=log_path)

    assert error.value.code == "log_unsafe"
    assert spawned == [], "no component may start when its private log is unsafe"
    assert victim.read_text(encoding="utf-8") == "keep-me\n"


def test_stack_lock_refuses_a_planted_symlink(stack, tmp_path):
    stack.DATA_DIR.mkdir(parents=True, exist_ok=True)
    victim = tmp_path / "victim"
    victim.write_text("keep-me\n", encoding="utf-8")
    (stack.DATA_DIR / "update.lock").symlink_to(victim)

    with pytest.raises(stack.StackError) as error:
        stack.lock_stack()

    assert error.value.code == "lock_unsafe"
    assert victim.read_text(encoding="utf-8") == "keep-me\n"


def test_stack_lock_excludes_a_second_holder_and_releases(stack):
    first = stack.lock_stack()
    try:
        with pytest.raises(stack.StackError) as error:
            stack.lock_stack()
        assert error.value.code == "busy"
    finally:
        first.close()

    second = stack.lock_stack()
    second.close()
    assert (stack.DATA_DIR / "update.lock").stat().st_mode & 0o777 == 0o600


def test_secret_files_refuse_a_planted_symlink(stack, tmp_path):
    run = tmp_path / "run"
    secrets = run / "secrets"
    secrets.mkdir(parents=True)
    victim = tmp_path / "victim"
    victim.write_text("attacker-controlled\n", encoding="utf-8")
    victim.chmod(0o644)
    (secrets / "admin-token.txt").symlink_to(victim)
    supervisor = stack.Supervisor(run, run / "control.sock")

    with pytest.raises(stack.StackError) as error:
        supervisor._load_or_create_secrets()

    assert error.value.code == "secret_unsafe"
    assert victim.read_text(encoding="utf-8") == "attacker-controlled\n"
    assert victim.stat().st_mode & 0o777 == 0o644, "the symlink target must not be chmodded"


def test_secrets_directory_refuses_a_planted_symlink(stack, tmp_path):
    run = tmp_path / "run"
    run.mkdir()
    victim_dir = tmp_path / "victim-dir"
    victim_dir.mkdir()
    victim_dir.chmod(0o755)
    (run / "secrets").symlink_to(victim_dir)
    supervisor = stack.Supervisor(run, run / "control.sock")

    with pytest.raises(stack.StackError) as error:
        supervisor._load_or_create_secrets()

    assert error.value.code == "secret_unsafe"
    assert victim_dir.stat().st_mode & 0o777 == 0o755
    assert list(victim_dir.iterdir()) == [], (
        "secrets must not be written through a directory symlink"
    )


def test_existing_secrets_are_tightened_and_missing_ones_created_private(stack, tmp_path):
    run = tmp_path / "run"
    secrets = run / "secrets"
    secrets.mkdir(parents=True)
    existing = secrets / "admin-token.txt"
    existing.write_text("  pre-existing-token  \n", encoding="utf-8")
    existing.chmod(0o644)
    supervisor = stack.Supervisor(run, run / "control.sock")

    supervisor._load_or_create_secrets()

    assert supervisor.secrets["admin-token"] == "pre-existing-token"
    assert existing.stat().st_mode & 0o777 == 0o600
    assert secrets.stat().st_mode & 0o777 == 0o700
    for name in ("host-token", "host-key", "control-token"):
        path = secrets / f"{name}.txt"
        assert path.stat().st_mode & 0o777 == 0o600
        assert supervisor.secrets[name] == path.read_text(encoding="utf-8").strip()
    assert len(supervisor.secrets) == 4
