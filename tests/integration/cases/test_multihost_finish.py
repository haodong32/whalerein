"""Recover a second Host pairing after Access loses its FINISH reply."""
import json
import socket
import threading
import urllib.parse
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import pytest

from environment import Device
from journey_helpers import SecondHost, committed_pairing_reply

pytestmark = pytest.mark.chain


def test_secondary_pair_finish_loss_preserves_original_grant_and_resumes(scenario):
    """A secondary FINISH committed by Access survives lost replies and client restart without revoking the original Host."""
    allow_finish = threading.Event()
    allow_finish.set()
    lost = threading.Event()
    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_args): pass
        def forward(self):
            upstream = HTTPConnection('127.0.0.1', 18080, timeout=25)
            try:
                body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
                headers = {key:value for key,value in self.headers.items() if key.lower() not in {'host','connection'}}
                upstream.request(self.command, self.path, body, headers)
                response = upstream.getresponse()
                payload = response.read()
                claim = json.loads(body) if self.path == '/v1/pairing/claims' else {}
                if committed_pairing_reply(claim, response.status, payload) and not allow_finish.is_set():
                    lost.set()
                    self.connection.shutdown(socket.SHUT_RDWR)
                    self.connection.close()
                    return
                self.send_response(response.status)
                self.send_header('Content-Type','application/json')
                self.send_header('Content-Length',str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            except (ConnectionError, OSError, ValueError):
                self.close_connection = True
            finally: upstream.close()
        do_POST = forward
        do_GET = forward
    proxy = ThreadingHTTPServer(('127.0.0.1',0), Proxy)
    thread = threading.Thread(target=proxy.serve_forever,daemon=True)
    thread.start()
    other = None
    def invitation(host):
        raw = scenario.create_invitation(host)['pairingUri']
        uri = urllib.parse.urlsplit(raw)
        query = dict(urllib.parse.parse_qsl(uri.query))
        query['access'] = f'http://127.0.0.1:{proxy.server_port}'
        return urllib.parse.urlunsplit(uri._replace(query=urllib.parse.urlencode(query)))
    try:
        other = SecondHost(scenario)
        device = Device(scenario.directory)
        device.identity = device.call('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation(scenario.host))
        allow_finish.clear()
        code, _ = device.invoke('host', 'connect', '--invite-stdin', '--yes', stdin_text=invitation(other.host), success=False)
        assert lost.is_set() and code != 0
        assert scenario.host in {row['host_id'] for row in device.hosts()}
        assert device.call('operation', 'list')['pending_commands'] == []
        allow_finish.set()
        operation_id, _ = device.call('operation', 'list')['pending_pairing']
        outcome = device.call('operation', 'recover', operation_id)['connection']
        assert outcome['host_id'] == other.host
        assert {scenario.host, other.host} <= {row['host_id'] for row in device.hosts()}
        assert device.sessions(scenario.host) == []
        assert device.sessions(other.host) == []
    finally:
        if other is not None:
            other.close()
        proxy.shutdown()
        proxy.server_close()
        thread.join(timeout=5)
