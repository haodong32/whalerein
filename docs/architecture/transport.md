# WebSocket transport

Access terminates the client data plane itself. There is no MQTT broker, no
broker plugin and no control-topic channel between Access and its clients.

## Listener and handshake

One listener serves `wss://{node}/v1/ws` with the `whalerein.v1` subprotocol. The
handler is mounted on Access's public HTTPS handler, so a node needs exactly one
public port; a dedicated `ws.listen` is optional and exists for tests and local
development.
Access verifies the signed App-session permit or the per-enrollment Host
credential from the `Authorization` header before the upgrade; credentials
never travel in the URL or a log. A failed handshake is an HTTP 401 and the
socket is never upgraded. The verified principal is bound to the connection and
every subscribe and publish is authorized against live grants and enrollment
state, so a client can never name a foreign channel.

A connection may outlive one five-minute permit only by sending a `REAUTH`
frame with a fresh permit before expiry; otherwise Access closes it with 4401.
Revocation closes with 4403 only after the durable local fence commits.
Idle connections close with 4401, failed reauth with 4402 and slow consumers
with 4408. A request the principal is not allowed to make is refused with an ACK
`forbidden` without closing the socket (or closed with 4400 when the connection
cannot continue); a transient authority-store failure closes with 1011 and is
retryable. 4403 is reserved for a durable revocation.

## Frames and channels

Frames are length-framed binary protobuf envelopes carrying a type, channel,
optional correlation id, monotonic `message_id`, deadline and the existing
payload message. Channels mirror the former topics: `host/{h}/request`,
`/result`, `/event`, `/live`, `host/{h}/device/{d}/...`, `presence/{h}` and
`presence/device/{d}`.

Deliveries on channels ending in `/live` are best effort. Every other delivery
carries a `message_id`, must be acknowledged, is retried with backoff until
acknowledged, and is deduplicated by the receiver for ten minutes. A slow
consumer is disconnected rather than buffering without bound.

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
