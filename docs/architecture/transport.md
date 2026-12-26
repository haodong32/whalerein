# WebSocket transport

Access terminates the client data plane itself over WebSocket, with channel
routing and presence handled in-process.

## Listener and handshake

One listener serves `wss://{node}/v1/ws` with the `whalerein.v1` subprotocol. The
handler is mounted on Access's public HTTPS handler, so a node needs exactly one
public port; a dedicated `ws.listen` is optional and exists for tests and local
development.
Clients and Hosts accept a plaintext `ws://` endpoint only for the loopback
hosts of the shared endpoint policy (`127.0.0.0/8`, `localhost` and `[::1]`);
every other endpoint must use `wss://`, exactly as plain HTTP is limited to
loopback. The plaintext set stays literal: the absolute spelling `localhost.`
and IPv4-mapped IPv6 spellings are classified as local for diagnostics but are
still refused for plaintext. A plaintext WebSocket carries the transport credential and message
frames in the clear, so the grammar, pairing invitations, persisted profile
WebSocket endpoints and Cloud enrollment routes all apply this rule.
Access verifies the signed App-session permit or the per-enrollment Host
credential from the `Authorization` header before the upgrade; credentials
never travel in the URL or a log. A failed handshake is an HTTP 401 and the
socket is never upgraded. The verified principal is bound to the connection and
every subscribe and publish is authorized against live grants and enrollment
state, so a client can never name a foreign channel. A Device connecting to
`wss://{node}/v1/ws?host_id=<id>` is auto-subscribed to its authorized channels
for that Host at upgrade time (0-RTT), eliminating the initial `SUBSCRIBE` round
trip. Keepalive uses native RFC 6455 WebSocket Ping/Pong control frames rather
than application-layer ping frames.

A connection may outlive one five-minute permit only by sending a `REAUTH`
frame with a fresh permit for the same session. Access enforces the deadline on
a timer and refuses every non-`REAUTH` frame once the permit expires; a
`REAUTH` that arrives inside the short reauthentication grace can still extend
the deadline. A connection that registers with an already-expired permit stays
available for that in-band REAUTH grace but does not publish online presence
until a valid REAUTH extends the deadline; production handshakes also reject a
permit that was already expired when verified. Otherwise Access closes with
4401 and a failed or foreign reauth with 4402. Revocation closes with 4403
only after the durable local fence
commits. An unanswered keepalive closes with 4409 (retryable idle timeout) and
a slow consumer with 4408. A workspace quota block closes affected Device and
managed-session connections with 4410 and refuses a new handshake with HTTP
429; both are retryable and keep pairing and grants. The same 4410 close applies
to a valid REAUTH from a principal the quota block refuses; 4400 is reserved for
non-quota policy violations where the socket cannot continue. A request the
principal is not allowed to make is otherwise refused with an ACK `forbidden`
without closing the socket; a transient authority-store failure closes with 1011
and is retryable. A connection whose handshake was authenticated just before a
revocation or enforcement action advanced the revocation epoch is refused at
registration with 1013 (`Try Again Later`) before any subscription exists; that
close is retryable and does not mean the permit is invalid. 4403 is reserved for
a durable revocation.

Admission is bounded twice: `ws.max_connections_per_ip` counts the
trusted-proxy-resolved client address (never the raw peer behind an ingress)
and `ws.max_connections_per_principal` counts sockets per Host or device
session. Slots are reserved before the upgrade and released by the connection's
single cleanup path, including for a peer that stops reading.

## Frames and channels

Frames are length-framed binary protobuf envelopes carrying a type, channel,
optional correlation id, monotonic `message_id`, deadline and the existing
payload message. Canonical channels are `host/{h}/request`,
`/result`, `/event`, `host/{h}/device/{d}/...`, `presence/{h}` and
`presence/device/{d}`. The retired `host/{h}/live` spelling is still parsed for
rejection compatibility but is refused at channel authorization and never
delivered; live previews use `host/{h}/device/{d}/live`.

`presence/{h}` is server-published only: a client publish is refused and a
presence body is exactly one byte (0 offline, 1 online). The `whalerein.v1.WsFrame`
protobuf envelope defines a single `reliable` flag bit; any other flag bit is a
protocol error, not an ignorable extension. Deliveries on channels
ending in `/live` are best effort. Every other delivery
carries a `message_id` and must be acknowledged within the connection's
pending-ACK budget; over a single ordered TCP/WebSocket stream there is no
same-connection retry loop or 10-minute receiver dedupe cache. A slow or
unresponsive consumer is disconnected (`4408` / `4409`) rather than buffering
without bound.

For a reliable Host request waiting on an ACK, an ACK already observed before
the target socket closes wins even if the peer closes immediately after
writing it. When a Host request publish finds no live subscriber, the wait is
bounded instead of following the caller's context: `registryStartupGrace`
(5 seconds after an Access start) tolerates Hosts that are still reconnecting
after the restart, and `hostReconnectGraceWindow` (2 seconds) tolerates a Host
this node saw online that has just disconnected. A Host whose tracked
connection closed but whose registry entry is not removed yet is treated as a
reconnect blip and tolerated for the remaining window, while a live connection
that is no longer subscribed to the request lane fails immediately. A Host that
never connected after the startup grace, or whose recorded disconnect is at
least 2 seconds old, is offline: the publish fails immediately, so the Access
caller observes
the failure right away and the durable lane schedules its bounded retry instead
of holding the client until its own publish timeout. Inside either grace the
publish waits at most the remaining grace, wakes as soon as a replacement Host
subscribes, and delivers to the single newest live Host connection on its first
ACK. An expired ACK waiter, an ended context or an elapsed grace is final.

## Presence, metering and revocation

The connection registry is the single presence source: the first connection of
a principal marks it online and the last disconnect marks it offline. Presence
is server-published only: a client publish to a `presence/...` channel is
refused with a `forbidden` ACK and never fans out. Presence bodies are one
content-free byte (0 offline, 1 online); any other body is
outside the contract and is ignored without parsing, so a peer can never drive
Host state by publishing to a presence channel. Metering
reads per-direction byte counters from the same connections. Revocation pulls a
monotonic log, commits the local fence, kicks matching connections and only
then records the receipt; a node whose cursor is not provably fresh refuses new
managed sessions.
