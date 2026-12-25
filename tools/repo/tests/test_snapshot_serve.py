"""Snapshot gallery serving validates its bind options and reports bind failures."""

import json
import socket
import threading
import urllib.error
import urllib.request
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
