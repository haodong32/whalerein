"""Snapshot gallery serving validates its bind options and reports bind failures."""

import json
import os
import select
import signal
import socket
import subprocess
import sys
import threading
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import urlsplit

import pytest

from repo import cli
from repo.reports import snapshot_html


def test_invalid_serve_port_is_a_usage_error(monkeypatch, capsys, tmp_path):
    monkeypatch.setattr(cli, "find_root", lambda: tmp_path)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)

    code = cli.main(["report", "snapshots", "--serve", "--port", "99999", "--no-open", "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 2
    assert payload["error"]["code"] == "usage_error"
    assert "port" in payload["error"]["message"].lower()


@pytest.mark.parametrize("arguments", [["--port", "8765"], ["--no-open"]])
def test_serve_only_flags_require_serve(monkeypatch, capsys, tmp_path, arguments):
    monkeypatch.setattr(cli, "find_root", lambda: tmp_path)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)

    code = cli.main(["report", "snapshots", *arguments, "--json"])

    captured = capsys.readouterr()
    payload = json.loads(captured.out)
    assert code == 2
    assert payload["error"]["code"] == "usage_error"
    assert "--serve" in payload["error"]["message"]


def test_port_in_use_is_reported_as_a_usage_error(tmp_path):
    root = tmp_path / "repo"
    gallery = root / ".local-docs" / "snapshots" / "index.html"
    gallery.parent.mkdir(parents=True)
    gallery.write_text("<!doctype html>")
    occupied = socket.socket()
    occupied.bind(("127.0.0.1", 0))
    occupied.listen(1)
    try:
        port = occupied.getsockname()[1]
        with pytest.raises(ValueError, match="serve gallery"):
            snapshot_html.create_server(root, gallery, port=port)
    finally:
        occupied.close()


def _serve(tmp_path, relative_gallery):
    root = tmp_path / "repo"
    gallery = root / relative_gallery
    gallery.parent.mkdir(parents=True, exist_ok=True)
    gallery.write_text("<!doctype html>")
    server, url = snapshot_html.create_server(root, gallery)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread, url


def _stop(server, thread):
    server.shutdown()
    server.server_close()
    thread.join(timeout=2)


def _raw_request(url, host_header, *, version="HTTP/1.1"):
    """Send a raw HTTP request so tests can omit or blank the Host header."""
    parsed = urlsplit(url)
    lines = [f"GET {parsed.path} {version}"]
    if host_header is not None:
        lines.append(f"Host: {host_header}")
    lines.extend(["Connection: close", "", ""])
    with socket.create_connection((parsed.hostname, parsed.port), timeout=5) as connection:
        connection.sendall("\r\n".join(lines).encode("ascii"))
        response = b""
        while chunk := connection.recv(65536):
            response += chunk
    return response


def _status(response):
    return int(response.split(b" ", 2)[1])


def test_serve_url_percent_encodes_the_gallery_path(tmp_path):
    server, thread, url = _serve(tmp_path, "my gallery#1/index.html")
    try:
        assert "my%20gallery%231" in url
        assert " " not in url
        with urllib.request.urlopen(url, timeout=5) as response:
            assert response.status == 200
    finally:
        _stop(server, thread)


@pytest.mark.parametrize(
    ("host_header", "version"),
    [
        (None, "HTTP/1.0"),
        (None, "HTTP/1.1"),
        ("", "HTTP/1.0"),
        ("", "HTTP/1.1"),
        ("   ", "HTTP/1.1"),
    ],
    ids=["missing-1.0", "missing-1.1", "empty-1.0", "empty-1.1", "blank-1.1"],
)
def test_serve_rejects_missing_or_empty_host_headers(tmp_path, host_header, version):
    """HTTP/1.0 and hand-crafted requests must not bypass the loopback Host guard."""
    server, thread, url = _serve(tmp_path, ".local-docs/snapshots/index.html")
    try:
        response = _raw_request(url, host_header, version=version)
        assert _status(response) == 403
        assert b"Forbidden host" in response
    finally:
        _stop(server, thread)


@pytest.mark.parametrize(
    "host_header",
    ["127.0.0.1:4321", "localhost:4321", "[::1]:4321"],
    ids=["ipv4", "hostname", "ipv6"],
)
def test_serve_accepts_loopback_host_headers(tmp_path, host_header):
    server, thread, url = _serve(tmp_path, ".local-docs/snapshots/index.html")
    try:
        response = _raw_request(url, host_header, version="HTTP/1.0")
        assert _status(response) == 200
        assert b"<!doctype html>" in response
    finally:
        _stop(server, thread)


@pytest.mark.parametrize(
    "host_header",
    ["attacker.example", "127.0.0.1.evil.example", "localhost.evil.example:4321"],
    ids=["plain", "ipv4-suffix", "hostname-suffix"],
)
def test_serve_rejects_rebinding_style_host_headers(tmp_path, host_header):
    server, thread, url = _serve(tmp_path, ".local-docs/snapshots/index.html")
    try:
        response = _raw_request(url, host_header)
        assert _status(response) == 403
        assert b"Forbidden host" in response
    finally:
        _stop(server, thread)


@pytest.mark.parametrize("host", ["", "0.0.0.0"])
def test_serve_non_loopback_bind_keeps_unrestricted_host_validation(tmp_path, host):
    """Non-loopback programmatic binds keep their previous Host behavior."""
    root = tmp_path / "repo"
    gallery = root / ".local-docs/snapshots/index.html"
    gallery.parent.mkdir(parents=True)
    gallery.write_text("<!doctype html>")
    server, url = snapshot_html.create_server(root, gallery, host=host)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        parsed = urlsplit(url)
        local_url = f"http://127.0.0.1:{parsed.port}{parsed.path}"
        for host_header in (None, "attacker.example"):
            assert _status(_raw_request(local_url, host_header)) == 200
    finally:
        _stop(server, thread)


def test_serve_rejects_non_loopback_host_headers(tmp_path):
    server, thread, url = _serve(tmp_path, ".local-docs/snapshots/index.html")
    try:
        with urllib.request.urlopen(url, timeout=5) as response:
            assert response.status == 200
        request = urllib.request.Request(url, headers={"Host": "attacker.example"})
        with pytest.raises(urllib.error.HTTPError) as failure:
            urllib.request.urlopen(request, timeout=5)
        assert failure.value.code == 403
        for host in ("localhost", "127.0.0.1"):
            request = urllib.request.Request(url, headers={"Host": f"{host}:4321"})
            with urllib.request.urlopen(request, timeout=5) as response:
                assert response.status == 200
    finally:
        _stop(server, thread)


def _write_png(path, payload=b"\x89PNG\r\n\x1a\n"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(payload)


def _snapshot_repo(tmp_path):
    """Create a repository with snapshot artifacts and files the gallery never references."""
    root = tmp_path / "repo"
    (root / ".local-docs/snapshots").mkdir(parents=True, exist_ok=True)
    (root / ".local-docs/snapshots/index.html").write_text("<!doctype html>")
    (root / ".git").mkdir()
    (root / ".git/config").write_text(
        '[remote "origin"]\n\turl = https://example.invalid/whalerein-private.git\n'
    )
    (root / "AGENTS.md").write_text("private repository instructions")
    (root / ".local-docs/notes.txt").write_text("outside the snapshot artifact root")
    (root / "apps/ios/WhaleReinSnapshotTests").mkdir(parents=True, exist_ok=True)
    (root / "apps/ios/WhaleReinSnapshotTests/App.swift").write_text("private app source")
    (root / "apps/ios/WhaleReinSnapshotTests/__Snapshots__").mkdir(parents=True)
    _write_png(
        root / "apps/ios/WhaleReinSnapshotTests/__Snapshots__/01-root/screen/root-view/"
        "ready__iphone_light.png"
    )
    _write_png(
        root / "host/desktop/ui/test/__Snapshots__/hub-01-settings/screen/settings/"
        "cloud-ready__desktop_light.png"
    )
    _write_png(root / ".local-docs/snapshots/latest/actual.png")
    return root


@pytest.mark.parametrize(
    "path",
    [
        "/.git/config",
        "/AGENTS.md",
        "/.local-docs/notes.txt",
        "/apps/ios/WhaleReinSnapshotTests/App.swift",
    ],
    ids=["git-config", "repo-root-file", "artifact-sibling", "app-source"],
)
def test_serve_refuses_repository_files_outside_the_snapshot_artifacts(tmp_path, path):
    """`--serve` must expose the gallery and its images, not the whole repository."""
    root = _snapshot_repo(tmp_path)
    server, url = snapshot_html.create_server(root, root / ".local-docs/snapshots/index.html")
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = url.rsplit("/.local-docs/", 1)[0]
        response = _raw_request(base + path, "127.0.0.1")
        assert _status(response) == 403, response[:200]
        assert b"private" not in response
    finally:
        _stop(server, thread)


def test_serve_refuses_symlink_escape_from_an_allowed_snapshot_root(tmp_path):
    root = _snapshot_repo(tmp_path)
    leak = root / ".local-docs/snapshots/leak.png"
    leak.symlink_to(root / ".git/config")
    loop = root / ".local-docs/snapshots/loop.png"
    loop.symlink_to(loop)
    server, url = snapshot_html.create_server(root, root / ".local-docs/snapshots/index.html")
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = url.rsplit("/.local-docs/", 1)[0]
        response = _raw_request(base + "/.local-docs/snapshots/leak.png", "127.0.0.1")
        assert _status(response) == 403, response[:200]
        assert b"private.git" not in response
        response = _raw_request(base + "/.local-docs/snapshots/loop.png", "127.0.0.1")
        assert _status(response) in (403, 404), response[:200]
    finally:
        _stop(server, thread)


def test_serve_refuses_directory_index_symlink_escape(tmp_path):
    root = _snapshot_repo(tmp_path)
    sub = root / ".local-docs/snapshots/sub"
    sub.mkdir()
    (sub / "index.html").symlink_to(root / ".git/config")
    server, url = snapshot_html.create_server(root, root / ".local-docs/snapshots/index.html")
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = url.rsplit("/.local-docs/", 1)[0]
        for path in ("/.local-docs/snapshots/sub/", "/.local-docs/snapshots/sub"):
            response = _raw_request(base + path, "127.0.0.1")
            assert _status(response) == 403, (path, response[:200])
            assert b"private.git" not in response
    finally:
        _stop(server, thread)


def test_serve_still_serves_gallery_artifacts_references_and_bundled_images(tmp_path):
    root = _snapshot_repo(tmp_path)
    server, url = snapshot_html.create_server(root, root / ".local-docs/snapshots/index.html")
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = url.rsplit("/.local-docs/", 1)[0]
        for allowed in (
            "/.local-docs/snapshots/index.html",
            "/.local-docs/snapshots/latest/actual.png",
            "/apps/ios/WhaleReinSnapshotTests/__Snapshots__/01-root/screen/root-view/"
            "ready__iphone_light.png",
            "/host/desktop/ui/test/__Snapshots__/hub-01-settings/screen/settings/"
            "cloud-ready__desktop_light.png",
        ):
            response = _raw_request(base + allowed, "127.0.0.1")
            assert _status(response) == 200, (allowed, response[:200])
    finally:
        _stop(server, thread)

    bundled = root / "docs/gallery"
    (bundled / "images").mkdir(parents=True)
    (bundled / "index.html").write_text("<!doctype html>")
    _write_png(bundled / "images/abc.png")
    (root / "docs/other.txt").write_text("outside the gallery directory")
    server, url = snapshot_html.create_server(root, bundled / "index.html")
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        base = url.rsplit("/docs/", 1)[0]
        assert _status(_raw_request(base + "/docs/gallery/images/abc.png", "127.0.0.1")) == 200
        assert _status(_raw_request(base + "/docs/other.txt", "127.0.0.1")) == 403
    finally:
        _stop(server, thread)


def test_serve_json_announces_url_before_exit_and_writes_one_envelope_after_stop(tmp_path):
    """`--serve` is long-running: URL is a stderr diagnostic and JSON waits for exit."""
    if os.name == "nt":
        pytest.skip("SIGINT server shutdown test is POSIX-specific")
    root = tmp_path / "repo"
    root.mkdir()
    (root / "AGENTS.md").write_text("# test\n")
    (root / "tools" / "repo").mkdir(parents=True)
    source = Path(__file__).resolve().parents[1] / "src"
    environment = {
        **os.environ,
        "PYTHONPATH": str(source),
        "WHALEREIN_ROOT": str(root),
    }
    environment.pop("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", None)
    process = subprocess.Popen(
        [sys.executable, "-m", "repo", "report", "snapshots", "--serve", "--no-open", "--json"],
        cwd=root,
        env=environment,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    stderr_lines = []
    ready = threading.Event()

    def read_stderr():
        for line in process.stderr:
            stderr_lines.append(line)
            if "Serving snapshot gallery at http://" in line:
                ready.set()

    reader = threading.Thread(target=read_stderr, daemon=True)
    reader.start()
    try:
        assert ready.wait(timeout=15), "".join(stderr_lines)
        url = next(
            line.split("Serving snapshot gallery at ", 1)[1].split(" ", 1)[0]
            for line in stderr_lines
            if "Serving snapshot gallery at " in line
        )
        with urllib.request.urlopen(url, timeout=5) as response:
            assert response.status == 200
            assert b"<!doctype html>" in response.read()
        assert process.poll() is None
        assert select.select([process.stdout], [], [], 0)[0] == [], (
            "JSON output must wait until the blocking server stops"
        )
        process.send_signal(signal.SIGINT)
        process.wait(timeout=10)
        stdout = process.stdout.read()
        assert process.returncode == 0, "".join(stderr_lines)
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        reader.join(timeout=2)
    payload = json.loads(stdout)
    assert payload["ok"] is True
    assert payload["data"]["url"] == url
    assert payload["data"]["image_mode"] == "relative"
    assert payload["data"]["html"].endswith(".local-docs/snapshots/index.html")
