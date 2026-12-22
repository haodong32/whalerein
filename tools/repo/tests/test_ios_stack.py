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
