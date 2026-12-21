"""Deterministic transport faults for Access forwarding recovery cases.

These helpers inject real socket-level faults. They never fake an Access
status, a Host journal entry or a source effect: the WebSocket PUBLISH really
reaches the Host, only its confirmation (the ACK/result frame) is lost on the
way back to Access.
"""

import base64
import hashlib
import os
import socket
import struct
import threading

PUBLISH = 3
ACK = 5
COMMAND_REQUEST_KIND = 3
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
WS_SUBPROTOCOL = "whalerein.v1"


def _varint(data, index):
    value = 0
    shift = 0
    while index < len(data) and shift < 28:
        byte = data[index]
        index += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, index
        shift += 7
    return None, index


def _field(payload, number):
    """Read one protobuf field by number, ignoring unknown wire types."""
    index = 0
    while index < len(payload):
        key, index = _varint(payload, index)
        if key is None:
            return None
        wire = key & 0x07
        field = key >> 3
        if wire == 0:
            value, index = _varint(payload, index)
            if value is None:
                return None
        elif wire == 2:
            length, index = _varint(payload, index)
            if length is None or index + length > len(payload):
                return None
            value = payload[index : index + length]
            index += length
        elif wire == 1:
            index += 8
        elif wire == 5:
            index += 4
        else:
            return None
        if field == number:
            return value
    return None


def _host_request_kind(payload):
    """Return the complete HostRequest.kind from one relay frame body."""
    kind = _field(payload, 4)
    return kind if isinstance(kind, int) else None


def _frame(buffer):
    """Split one complete unmasked server-to-client WebSocket frame."""
    if len(buffer) < 2:
        return None
    first, second = buffer[0], buffer[1]
    if second & 0x80:
        # A masked server frame is invalid for this proxy; treat it as opaque.
        return None
    length = second & 0x7F
    index = 2
    if length == 126:
        if len(buffer) < index + 2:
            return None
        length = int.from_bytes(buffer[index : index + 2], "big")
        index += 2
    elif length == 127:
        if len(buffer) < index + 8:
            return None
        length = int.from_bytes(buffer[index : index + 8], "big")
        index += 8
    end = index + length
    if end > len(buffer):
        return None
    return first & 0x0F, buffer[index:end], buffer[end:]


def _frame_request(frame_body):
    """Return (channel, protobuf body) for one whalerein.v1.WsFrame, or None."""
    channel = _field(frame_body, 6)
    body = _field(frame_body, 8)
    if not isinstance(channel, (bytes, bytearray)) or not isinstance(body, (bytes, bytearray)):
        return None
    return channel.decode("utf-8", "replace"), bytes(body)


def _read_http_head(sock):
    buffer = b""
    while b"\r\n\r\n" not in buffer:
        chunk = sock.recv(65536)
        if not chunk:
            return None, b""
        buffer += chunk
        if len(buffer) > 65536:
            return None, b""
    head, rest = buffer.split(b"\r\n\r\n", 1)
    return head.decode("latin-1"), rest


def _header_value(head, name):
    for line in head.split("\r\n")[1:]:
        key, _, value = line.partition(":")
        if key.strip().lower() == name.lower():
            return value.strip()
    return None


def _handshake_response(key):
    accept = base64.b64encode(
        hashlib.sha1((key + WS_GUID).encode("ascii")).digest()
    ).decode("ascii")
    return (
        "HTTP/1.1 101 Switching Protocols\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Accept: {accept}\r\n"
        f"Sec-WebSocket-Protocol: {WS_SUBPROTOCOL}\r\n\r\n"
    ).encode("ascii")


class AmbiguousHostRequestProxy:
    """WebSocket proxy that loses the confirmation of one command delivery.

    Access hands Hosts this proxy as their WebSocket endpoint. When Access
    sends a COMMAND HostRequest toward the Host, the fault flag is set *before*
    the frame is forwarded. From then on every Host→Access frame on that
    connection is dropped, so the Host's ACK, its terminal result and any error
    reply cannot race the socket teardown into Access. The connection is closed
    after forwarding the command. The command may therefore already have
    executed while Access sees an ambiguous send, which is exactly the
    documented window. There is no application receipt in epoch 6, so this
    proxy withholds the only remaining confirmation. Replacement connections
    opened by retries are faulted the same way while the proxy is armed.
    """

    def __init__(self, host_id, upstream=("127.0.0.1", 18082)):
        self.channel = f"host/{host_id}/request"
        self.upstream = upstream
        self._lock = threading.Lock()
        self._armed = True
        self._faults = 0

        self._server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._server.bind(("127.0.0.1", 0))
        self._server.listen(64)
        self._server.settimeout(0.2)
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    @property
    def url(self):
        return f"ws://127.0.0.1:{self._server.getsockname()[1]}/v1/ws"

    @property
    def faults(self):
        with self._lock:
            return self._faults

    def disarm(self):
        with self._lock:
            self._armed = False

    def close(self):
        self.disarm()
        try:
            self._server.close()
        except OSError:
            pass
        self._thread.join(timeout=5)

    def _serve(self):
        while True:
            try:
                client, _ = self._server.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            threading.Thread(target=self._handle, args=(client,), daemon=True).start()

    def _handle(self, client):
        head, client_rest = _read_http_head(client)
        if head is None:
            client.close()
            return
        key = _header_value(head, "Sec-WebSocket-Key")
        authorization = _header_value(head, "Authorization")
        if not key or not authorization:
            client.sendall(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            client.close()
            return
        try:
            upstream = socket.create_connection(self.upstream, timeout=10)
        except OSError:
            client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
            client.close()
            return
        upstream_key = base64.b64encode(os.urandom(16)).decode("ascii")
        request = (
            "GET /v1/ws HTTP/1.1\r\n"
            f"Host: {self.upstream[0]}:{self.upstream[1]}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {upstream_key}\r\n"
            "Sec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Protocol: {WS_SUBPROTOCOL}\r\n"
            f"Authorization: {authorization}\r\n\r\n"
        ).encode("latin-1")
        try:
            upstream.sendall(request)
        except OSError:
            client.close()
            upstream.close()
            return
        response, upstream_rest = _read_http_head(upstream)
        if response is None or "101" not in response.split("\r\n", 1)[0]:
            client.sendall(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
            client.close()
            upstream.close()
            return
        try:
            client.sendall(_handshake_response(key))
            if client_rest:
                upstream.sendall(client_rest)
            if upstream_rest:
                client.sendall(upstream_rest)
        except OSError:
            client.close()
            upstream.close()
            return

        state = {"faulted": False}
        relay = threading.Lock()
        reader = threading.Thread(
            target=self._pump_client, args=(client, upstream, state), daemon=True
        )
        reader.start()
        try:
            self._pump_upstream(client, upstream, state, relay)
        finally:
            for sock in (client, upstream):
                try:
                    sock.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                try:
                    sock.close()
                except OSError:
                    pass
            reader.join(timeout=5)

    def _pump_client(self, client, upstream, state):
        try:
            while True:
                chunk = client.recv(65536)
                if not chunk:
                    return
                # After the command publish is faulted, no Host frame (ACK,
                # result or rejection) may reach Access. Keep draining the
                # socket so the Host cannot block on a full buffer, but drop
                # the bytes deterministically instead of racing the teardown.
                if state["faulted"]:
                    continue
                upstream.sendall(chunk)
        except OSError:
            return

    def _pump_upstream(self, client, upstream, state, relay):
        buffer = b""
        while not state["faulted"]:
            try:
                chunk = upstream.recv(65536)
            except OSError:
                return
            if not chunk:
                return
            buffer += chunk
            while True:
                parsed = _frame(buffer)
                if parsed is None:
                    break
                opcode, payload, buffer = parsed
                if opcode == 0x2 and self._is_command_publish(payload):
                    # Forward the command, then drop the connection before the
                    # ACK can confirm delivery to Access.
                    with relay:
                        state["faulted"] = True
                    try:
                        client.sendall(_encode_frame(opcode, payload))
                    except OSError:
                        return
                    with self._lock:
                        self._faults += 1
                    try:
                        upstream.shutdown(socket.SHUT_WR)
                    except OSError:
                        pass
                    return
                try:
                    client.sendall(_encode_frame(opcode, payload))
                except OSError:
                    return

    def _is_command_publish(self, payload):
        request = _frame_request(payload)
        if request is None:
            return False
        channel, body = request
        if channel != self.channel:
            return False
        if _host_request_kind(body) != COMMAND_REQUEST_KIND:
            return False
        with self._lock:
            return self._armed


def _encode_frame(opcode, payload):
    header = bytes([0x80 | opcode])
    length = len(payload)
    if length < 126:
        header += bytes([length])
    elif length < 65536:
        header += bytes([126]) + struct.pack(">H", length)
    else:
        header += bytes([127]) + struct.pack(">Q", length)
    return header + payload


def configure_requests(scenario, *, ws_url=None, **tunables):
    """Append a requests block and optionally point Access at a proxy.

    Rewriting the configuration before Access starts is the same supported
    configuration seam the TLS cases use. Tunables are Access YAML durations
    and integers; they shorten the retry loop without changing product code.
    """
    text = scenario.config.read_text()
    if ws_url is not None:
        original = '  public_url: "ws://127.0.0.1:18082/v1/ws"'
        assert text.count(original) == 1, "the scenario must use the default WebSocket endpoint"
        text = text.replace(original, f'  public_url: "{ws_url}"', 1)
    assert "\nrequests:\n" not in text, "requests must be configured at most once"
    lines = ["requests:"]
    for key, value in tunables.items():
        lines.append(f"  {key}: {value}")
    scenario.config.write_text(text.rstrip("\n") + "\n" + "\n".join(lines) + "\n")
