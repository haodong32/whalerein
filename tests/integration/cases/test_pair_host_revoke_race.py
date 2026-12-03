"""Global device revoke interleaved with a secondary Host pairing."""
import json
import subprocess
import threading
import urllib.parse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import pytest
from environment import Device, ROOT
from native_environment import NativeScenario

pytestmark = pytest.mark.__getattr__('native-dsh')


@pytest.mark.parametrize("timing", [
    pytest.param("before-commit", marks=pytest.mark.description("An earlier signed revocation cannot fence re-pairing in progress.")),
    pytest.param("after-commit", marks=pytest.mark.description("An earlier signed revocation cannot revoke a replacement grant.")),
])
def test_delayed_grant_revocation_cannot_fence_repair(timing, scenario):
    """A signed revocation applies to exactly the original Host grant generation."""
    entered = threading.Event()
    release = threading.Event()
    armed = threading.Event()
    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_args): pass
        def forward(self):
            upstream = HTTPConnection('127.0.0.1', 18080, timeout=40)
            try:
                body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
                claim = json.loads(body) if self.path == '/v1/pairing/claims' else {}
                if armed.is_set() and claim.get('phase') == 'PAIRING_PHASE_FINISH':
                    entered.set()
                    if not release.wait(30): raise OSError('fixture gate timed out')
                headers = {key:value for key,value in self.headers.items() if key.lower() not in {'host','connection'}}
                upstream.request(self.command, self.path, body, headers)
                response = upstream.getresponse()
                payload = response.read()
                self.send_response(response.status)
                self.send_header('Content-Type','application/json')
                self.send_header('Content-Length',str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            except (ConnectionError, OSError, ValueError): self.close_connection = True
            finally: upstream.close()
        do_POST = forward
        do_GET = forward
    proxy = ThreadingHTTPServer(('127.0.0.1',0), Proxy)
    thread = threading.Thread(target=proxy.serve_forever,daemon=True)
    thread.start()
    directory = scenario.directory / 'second-native'
    directory.mkdir()
    other = NativeScenario(directory, scenario.schema)
    other.host = 'host-integration-2'
    other.http_port = 3110
    other.env = scenario.env.copy()
    process = None
    def invitation(host):
        raw = (scenario if host == scenario.host else other).create_invitation()['pairingUri']
        uri = urllib.parse.urlsplit(raw)
        query = dict(urllib.parse.parse_qsl(uri.query))
        query['access'] = f'http://127.0.0.1:{proxy.server_port}'
        return urllib.parse.urlunsplit(uri._replace(query=urllib.parse.urlencode(query)))
    def counts(device):
        return sum(
            row[0] == device.identity["device_id"]
            for row in scenario.query("SELECT device_id FROM grants WHERE revoked_at IS NULL")
        )
    try:
        other.start_native()
        device = Device(scenario.directory)
        device.identity = device.call('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation(scenario.host))
        device.call('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation(other.host))
        device_id = device.identity["device_id"]
        old_grant = other.request("owner-current-grant", deviceId=device_id)
        assert other.request("gx-revoke-host-grant", deviceId=device_id)["revoked"]
        assert counts(device) == 1
        secondary_uri = invitation(other.host)
        armed.set()
        process = subprocess.Popen(
            device.args("host", "connect", "--invite-stdin", "--yes"),
            cwd=ROOT, env=device.env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True,
        )
        process.stdin.write(secondary_uri)
        process.stdin.close()
        process.stdin = None
        assert entered.wait(20)
        if timing == "before-commit":
            other.request("owner-send-revocation", grant=old_grant)
            assert counts(device) == 1
        release.set()
        output, _ = process.communicate(timeout=30)
        assert process.returncode == 0
        assert json.loads(output.splitlines()[-1])["data"]["host_id"] == other.host
        current = other.request("owner-current-grant", deviceId=device_id)
        assert current["grantId"] != old_grant["grantId"]
        assert current["grantGeneration"] > old_grant["grantGeneration"]
        if timing == "after-commit":
            other.request("owner-send-revocation", grant=old_grant)
        assert counts(device) == 2
        assert {scenario.host, other.host} <= {row["host_id"] for row in device.hosts()}
        assert other.request("gx-revoke-host-grant", deviceId=device_id)["revoked"]
        assert counts(device) == 1
        assert scenario.host in {row["host_id"] for row in device.hosts()}
    finally:
        release.set()
        if process and process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
        other.close()
        proxy.shutdown()
        proxy.server_close()
        thread.join(timeout=5)
