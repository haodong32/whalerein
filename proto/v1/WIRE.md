# WhaleRein v1 wire contract

`proto/v1/whalerein.proto` is the entry point for the v1 wire schemas. HTTPS uses the proto3 JSON
encoding of these messages (lowerCamel fields, enum value names as written,
bytes base64). WebSocket frames use the binary protobuf encoding. There is no peer
OpenAPI or JSON Schema.

## Compatibility and version window

The application protocol version is carried as `protocol_version` on
`HostRequest`, `HostResult`, `CapabilitySet`, `ChannelHello`, `ChannelReady`,
`PairingHello`, `PairingHelloReply`, `PairingClaimRequest` and
`PairingClaimResponse`. This build supports the closed window
**1..=1** (`MIN_SUPPORTED_PROTOCOL_VERSION`..`MAX_SUPPORTED_PROTOCOL_VERSION`).
A zero or absent version is not a wildcard; it is an old peer that must
upgrade. `proto/v1/error_codes.json` and `proto/v1/compat/` are checked-in
golden artifacts and `tests/integration/drivers/protobuf/proto_compat.py`
fails a build that removes a field, reuses a tag number, changes a type or
JSON name, changes oneof membership, or reuses an enum number.

The relay carries a separate, required `relay_version` whose only
supported value is **6** (`RELAY_EPOCH_V6`). It is independent of the
application protocol version. This release requires application protocol 1. `relay_version` appears on
`HostRequest`, `HostResult`, `EventEnvelope`, `HostReady`,
`ReceiveAdvertisement`, `RelayObjectReserveRequest`,
`RelayObjectFinishRequest`, `RequestStateNotice` and the relay
`application/json` error surface. A peer that does not advertise epoch 6 is
rejected explicitly with `protocol_version_incompatible`; there is no
unframed v2 acceptance, no fragment fallback and no mixed-epoch route.
Epochs 3, 4 and 5 are retired: their values stay named for historical rows,
they are never accepted and no compatibility value or fallback exists for any
of them.

Protocol v1 is a coordinated update of Access, Hub, Core, CLI and mobile.
It retires the classical Noise contract and requires fresh hybrid v1
pairing. The `proto/v1` path, public API paths, WebSocket channel grammar and relay
epoch are independent of the application protocol version.

Use `./repo proto --update-baseline --rationale "…"` for the explicit schema
baseline update. The durable command lane keeps HTTPS admission, request
leases and authoritative result reads.

Readers follow one policy:

1. **Unknown field names and unknown binary tags are ignored.** Adding a field
   is additive. A new writer and an old reader stay compatible in both
   directions, and both proto3 JSON and protobuf implementations already skip
   unknown fields.
2. **Unknown enum values are rejected explicitly** with
   `protocol_version_incompatible`. A reader never falls back to the zero value
   and never renders a number as a name.
3. **A oneof must carry a known variant.** An absent payload variant is
   `invalid_argument`, not an empty success. A variant this build does not know
   rejects the frame, because its meaning cannot be recovered.
4. **A version mismatch names the side that must upgrade.** If the peer is
   older than the window, upgrade the peer; if it is newer, upgrade this
   component. `protocol_version_incompatible` is never retryable.
5. **proto3 JSON omits zero values.** Readers therefore must not distinguish an
   absent field from its default; absent means default. Explicit empty strings
   are emitted as `""` only where the schema marks a field `optional`.
6. **64-bit integers are decimal strings in JSON.** A JavaScript reader keeps an
   unsafe value (|value| > 2^53-1) as a string/BigInt instead of a `Number`, so
   `grant_generation`, `version` and time values never lose precision.
7. **Time values are Unix milliseconds** (`*_unix_ms` is milliseconds since the
   Unix epoch, UTC; `*_ms` without `unix` is a duration in milliseconds).
   Expiry comparisons are exact and never gain grace from clock skew. The only
   accepted clock window is the pairing signature window, two minutes in the
   past through one minute in the future; a peer outside it is rejected with
   actionable text and the `clock_skew` diagnostic label.

## Identifiers

All identifiers are opaque, random, and logged only through a local salted
diagnostic id.

| Field | Producer | Meaning |
|---|---|---|
| `request_id` | client | Correlates one `HostRequest` with its results. |
| `command_id` | client | Idempotency key for control commands. Empty for handshakes, queries and pairing. |
| `payload_digest` | client | `SHA-256` of the complete command body. For a referenced body it equals `body_reference.sha256`. Empty otherwise. |
| `channel_id` | client | Random secure-channel id, new for every handshake. |
| `trace_id` | client / Host | Diagnostic correlation only. Never business, never idempotency, never routing. Hosts use the stable value `catalog` on Host-authored `catalog_changed` Control events only as a pre-marker diagnostic value; current clients classify by `EventEnvelope.catalog_changed` (see Typed conversations). |
| `object_id` | Access | Opaque temporary ciphertext identity, exactly 32 lowercase hexadecimal characters. Never authority. |
| `owner_node_id` | Access | Opaque identity of the Access node that owns one ciphertext object. |
| `part_id` | Host/client | Attachment occurrence or part identity bound at reservation. Empty for non-part purposes. |
| History cursor | Source | Opaque, session/view-bound committed position. |
| Attempt reference | Source adapter | Live epoch plus Attempt ID, independent of Message identity. |
| `delivery_id` | Source adapter | Opaque acceptance identity; it does not establish execution or a committed Message. |

Identifiers are bounded so a peer cannot amplify logs or database rows, and no
identifier may contain the `|` AAD separator, which would make two different
AAD inputs ambiguous. The shared validator is `whalerein_proto::validate_id`.
Routing identifiers (`host_id`, `device_id`) are embedded in WebSocket channel
names as `/`-delimited segments, so they additionally exclude the channel
delimiters `/`, `#`, `+` and `*`; a `host_id` also excludes `:` because it is
embedded in the Host bearer credential `host:{host_id}:{transport_credential}`.
They are also placed in HTTP URL path segments (for example
`/v1/hosts/{host_id}/devices/{device_id}/revocation`), so exact `.` and `..`
segments and any backslash are rejected as path-unsafe; internal dots such as
`studio.mac` remain valid. Printable path punctuation such as `?`, `%`, `&`,
`;`, `@`, `=`, `~`, `!` and `,` remains valid and is percent-encoded at HTTP
request sites, so an accepted routing identifier is always representable in
every channel and URL path. Opaque identifiers that travel only in bodies,
headers, path segments or frame correlation fields (for example `request_id`,
`command_id` and `channel_id`) keep `/`, `#`, `+` and `*` valid.
This is one contract for both repositories: Cloud enforces the same table in
`backend/internal/identifier` (`MaxHostIDBytes` and `MaxDeviceIDBytes` are both
200), Access mirrors it in `services/access/internal/identifier`, and the Rust
clients use `whalerein_proto::validate_id`. There is no Cloud-specific or
client-specific shorter routing-identifier cap, so an identifier accepted by
one side is never refused by another solely for length or alphabet reasons.
The v1 prologue and AAD byte encoding stays stable for accepted identifiers.
A future protocol version can use length-prefixed fields when changing this
encoding. Hybrid verification requires both Ed25519 and ML-DSA-65 signatures
over the same bytes. Rust uses strict Ed25519 verification, and Go uses the
standard library verifier alongside ML-DSA-65 verification.

| Field | Maximum encoded bytes | Allowed content |
|---|---|---|
| `request_id`, `command_id`, `channel_id`, `claim_id`, `approval_id`, `delivery_id`, `message_id`, `block_id`, `batch_id`, `item_id`, `call_id`, `transfer_id`, `projection_id` | 128 | printable ASCII, no `|`; `command_id` may be empty |
| `host_id` | 200 | printable ASCII, no `|`, `/`, `#`, `+`, `*`, `:` or `\`, and not `.` or `..` (channel, Host-bearer and path safe) |
| `device_id` | 200 | printable ASCII, no `|`, `/`, `#`, `+`, `*` or `\`, and not `.` or `..` (channel and path safe) |
| `trace_id`, `watch_id`, `wait_id` | 64 | printable ASCII, no `|` |
| `session_id`, `part_id` | 512 | UTF-8 without control characters or `|` |
| `attachment_ref` | 2048 | UTF-8 without control characters or `|` |
| `object_id` | 32 | exactly 32 lowercase hexadecimal characters |
| `owner_node_id` | 128 | printable ASCII, no `|` |
| History cursor, `source_locator`, `continuation` | 4096 | UTF-8 without control characters or `|`; a cursor may be empty at the origin |

An attachment block additionally carries `cache_key` (a Host-derived stable
content key), `width` and `height` (optional intrinsic image pixels, `0` when
unknown). `cache_key` is a domain-separated digest of the session and native
occurrence identity that stays constant across history reads and Host restarts,
so a client can reuse one verified local copy; it is opaque, carries no path or
secret, and never authorizes a read. An old Host omits it (`0`/empty), and a
client then falls back to the occurrence reference and a fixed placeholder
aspect ratio.

`attachment_ref` is an opaque Source occurrence identity, not a path or digest.
A Host may use a Host-scoped handle that carries the Host, authority, instance,
session and Device scope plus the native occurrence reference; that is why its
bound is wider than a bare session id. It remains opaque evidence and never
authority. `source_locator` and `continuation` are opaque Core/Source evidence
and are never parsed by a client. An attachment object is additionally bound to
the authenticated device, Host, session, channel and occurrence by the Host;
the reference alone is never authority.

`object_id`, `owner_node_id`, a digest and a length locate an object only. They
never authorize a read, replace a grant, or extend an expiry. Access resolves
the owning node from `owner_node_id` and rechecks the authenticated principal
and stored scope before releasing any ciphertext.

A request whose identifier violates these bounds is `invalid_argument` and is
not forwarded. An identifier near the limit is never truncated on the wire.

Access preserves `command_id` and `payload_digest` after a request expires and
drops only the bodies. The same `command_id` with a different digest is
rejected and is never forwarded.

Once expiry cleanup has cleared a request's bodies, later Host results do not
restore them, even if a clock moves backwards. Status and independently verified
pairing confirmation may still advance. For a pre-upgrade row with unknown
retention history and an empty request body, Access conservatively withholds
the result body; callers must not infer business failure from that absence.

## Channels

```text
host/{host_id}/request
host/{host_id}/result
host/{host_id}/event
host/{host_id}/live
presence/{host_id}
presence/device/{device_id}
host/{host_id}/svc/self-status/request
host/{host_id}/svc/self-status/reply
host/{host_id}/svc/alerts
host/{host_id}/device/{device_id}/event
host/{host_id}/device/{device_id}/notice
host/{host_id}/device/{device_id}/command
host/{host_id}/device/{device_id}/read
host/{host_id}/device/{device_id}/heartbeat
host/{host_id}/device/{device_id}/receipt
host/{host_id}/device/{device_id}/state
host/{host_id}/device/{device_id}/heartbeat-ack
host/{host_id}/device/{device_id}/query
host/{host_id}/device/{device_id}/reply
host/{host_id}/device/{device_id}/live
```

`host/{host_id}/live` is a retired spelling retained only for rejection
compatibility: Access still parses it, but no principal may publish to it and
nothing is delivered on it (a Host subscription to its own spelling receives
nothing); live previews use `host/{host_id}/device/{device_id}/live`.

Every channel carries exactly one complete message per WebSocket binary frame.
There is no device ACK channel and no fragment channel: the durable command lane
answers on the server-only `receipt`, `state` and `heartbeat-ack` channels, and
a `WsFrame` ACK acknowledges one transport frame only. Wildcards are not
accepted and the server authorizes every subscription and publish against the
verified principal and its live grants. A Host and a Device bound to a Host
(`?host_id=<id>`) are auto-subscribed to their fixed inbound channels
(including `presence/{host_id}` for a bound Device) so those lanes need no
SUBSCRIBE frame; a bound Device may also receive `X-WhaleRein-Host-Online: 1|0`
on the 101 upgrade response plus a reliable one-byte snapshot on
`presence/{host_id}` after registration. Other subscriptions are explicit.
Channel segments use the routing identifier alphabet: no
whitespace, control characters, `|`, `#`, `+`, `*`, `/` or `\`; a `host_id`
segment also has no `:`. Routing ids are additionally not `.` or `..` so the
same accepted value is a safe HTTP path segment.

The relay has three logical uses of the same authenticated WebSocket connection.
The class is selected by channel and the operation that admitted the message,
never by a second connection or a second publish path:

| Class | Channels | Delivery | Semantics |
|---|---|---|---|
| envelope | Every `WsFrame` protobuf defines one `reliable` flag bit; other flag bits are protocol errors. | - | - |
| control | `.../request`, `.../result`, `.../event`, `.../svc/alerts`, `.../device/{device_id}/event`, `.../device/{device_id}/notice`, `.../device/{device_id}/command`, `.../device/{device_id}/read`, `.../device/{device_id}/heartbeat`, `.../device/{device_id}/receipt`, `.../device/{device_id}/state`, `.../device/{device_id}/heartbeat-ack` | reliable | Ordered and acknowledged at most once. Every delivery frame carries `FLAG_RELIABLE` and a per-connection `message_id`; the receiver ACKs it and Access drops its pending accounting entry. Access keeps no payload copy, so a lost frame is not retransmitted: recovery uses the durable application identity. A `command` submission is durably admitted before its `receipt` reply; `read` and `heartbeat` are answered on `state` and `heartbeat-ack`. |
| query | `.../device/{device_id}/query`, `.../device/{device_id}/reply`, and the existing `.../request` / `.../result` channels while a query is admitted | reliable | Deadline-bound request/reply (`correlation` + `deadline_unix_ms` frame fields) for post-pairing SIGMA-I and session queries. Access holds one transient waiter; there is no durable request row, outbox or application acknowledgement. |
| live | `.../live` | best effort | Fire-and-forget derived state published by the Host directly to the granted Device. A live preview may drop, coalesce or be repaired; it never enters a durable outbox or receipt, never uses the HTTPS reference carrier, and the final committed message supersedes it. |

Live is never used for control or query intent. Control and query are never
carried on a `/live` channel. All classes use the same authenticated WebSocket
connection and the same sealed body encoding.

| Channel | Publisher | Subscriber | Payload |
|---|---|---|---|
| `.../request` | Access | that Host | `HostRequest`, including `REQUEST_KIND_ACCESS_READY` and admitted queries |
| `.../result` | Host | Access | `HostResult`, including `HostReady` and query results |
| `.../event` | Host | Access | `EventEnvelope` (control class) |
| `.../presence` | Access | that Host; each Device bound to that Host via `?host_id=` (auto-subscribed) | one byte, `0x01` online and `0x00` offline, reliable |
| `.../svc/self-status/request` | Access | that Host | `HostRequest` (`SELF_STATUS` bootstrap), reliable |
| `.../svc/self-status/reply` | Host | Access | `HostResult` for the bootstrap request, reliable |
| `.../svc/alerts` | that Host | Access | `SessionAlertSignal` (control class, reliable); Access consumes it and never republishes it |
| `.../d/{device_id}/event` | Access | that Device | `EventEnvelope` (control class) |
| `.../d/{device_id}/notice` | Access | that Device | `RequestStateNotice` |
| `.../d/{device_id}/command` | that Device | Access | `HostRequest` with `kind=REQUEST_KIND_COMMAND` for the durable command lane, reliable |
| `.../d/{device_id}/read` | that Device | Access | no body; `correlation` is the request id, reliable |
| `.../d/{device_id}/heartbeat` | that Device | Access | no body; `correlation` is the request id, reliable |
| `.../d/{device_id}/receipt` | Access | that Device | `RequestReceipt`, reliable |
| `.../d/{device_id}/state` | Access | that Device | `RequestState`, or an empty body carrying an `error_code`, reliable |
| `.../d/{device_id}/heartbeat-ack` | Access | that Device | empty body carrying the status `error_code`, reliable |
| `.../d/{device_id}/query` | that Device | Access | `HostRequest` (`HANDSHAKE` or `QUERY`) on the query lane, reliable |
| `.../d/{device_id}/reply` | Access | that Device | `HostResult` for the admitted query, reliable |
| `.../d/{device_id}/live` | Host | that Device | `EventEnvelope` (live class, best effort) |

Access publishes only `request`, the Device control channels (including
`receipt`, `state` and `heartbeat-ack`), and the Device reply channel; a Host
publishes only its own `result`, `event`, `svc/alerts`, and direct Device `live`
channels; a Device publishes only its own `query`, `command`, `read`, and
`heartbeat` channels. The Host subscribes only to its own `request`. The alert
lane is Host-published and Access-consumed, so no client (Host or Device) may
publish it for another Host or subscribe to it at all. A Device subscribes
only to its own event, notice, reply, receipt, state, heartbeat-ack and live
channels plus its bound/granted Host's `presence/{host_id}` lane; it publishes
only to its own query, command, read and heartbeat channels. A Device may
subscribe to its own server-only reply lanes but never
publish on them. Access publishes a control event to `.../device/{device_id}/event`
using only the authenticated outer `device_id`. It does not subscribe to or
republish previews. Cross-host subscriptions are denied by the server's
authorization check. The Host publishes a preview directly to the granted
Device's `.../device/{device_id}/live`; the server re-checks the publisher's
Host identity, the exact Host/Device channel and the current grant before
delivery.

By contract, live publication never waits for an acknowledgement and never uses
the ordered control queue; the Host uses a dedicated bounded live lane, so its
previews are never queued ahead of control frames. A live preview that is lost,
duplicated or coalesced leaves derived display state incomplete; it
does not affect control delivery, authority or committed content. The final
committed message travels on the control path (or is read over authoritative
HTTPS) and repairs or replaces the preview.

### Session alert signals

`host/{host_id}/svc/alerts` is the Host-to-Access desensitized session
transition lane. The Host derives one activity phase per managed session
independent of any Device watch and publishes a `SessionAlertSignal` on every
key transition (phase change): `awaiting_approval`, `awaiting_question`,
`completed` and `failed` are sent immediately, including the transition that
withdraws a pending alert after a desktop user resolves the approval or
question while the session derives a non-idle phase. `running` is emitted on a
phase change and then kept fresh by a low-frequency keepalive: while the derived
phase stays `running` with no pending attention, the Host re-emits the same
phase every 25 minutes, below the device Live Activity stale window, carrying a
fresh `event_id`, the next per-session sequence and `pending_count = 0`.
Entering `running` again within 15 seconds of the last `running` emission is
coalesced, except a withdrawal after an attention phase, which is always sent.
A keepalive is best effort and never retained: one refused by a full or closing
control outbox, or one with a real transition retained ahead of it, is dropped
rather than queued, and it is not counted as a dropped transition. An idle
session with no observed turn has no derived phase. The phase enum has no idle
or withdrawn value, so resolving or expiring an attention alert in that state,
or removing/unsharing the session, emits no withdrawal signal; a remote card
then remains until another transition or the Cloud binding expiry. When a prior
terminal phase was observed for that session, resolving or expiring an
attention alert instead re-derives the stored terminal and emits it again with
a fresh `event_id`, which Cloud can treat as another completion or failure
event; suppressing that re-emission is part of the idle / withdrawn phase
decision. The signal carries only `host_id` (equal to the
publishing Host's verified identity), the phase enum, pending count, a
timestamp, `relay_version = 6`, and two opaque 32-lowercase-hex ids: `route_key`
(deterministic, shared with the client Core) and `event_id` (idempotent per
transition). It never carries message content, titles, prompts, tool names,
paths or tokens.

`pending_count` is the Host's count of pending, unexpired approval items or
question items for an attention phase (zero for other phases; a multi-question
native request contributes one item per question). The client Core projection
counts answerable question batches instead, so a multi-question batch can yield
different remote and local counts. Aligning the derivation is an open owner
decision; this section records the Host's current wire value.

`route_key` hashes the Host fingerprint (see `alert.proto`). Hub requires a
non-empty fingerprint and has no host-id fallback; the client Core falls back to
the Host id when a cached Host row has no fingerprint, so a fingerprint-less
row can derive a different key on each side. Paired Hosts carry a fingerprint.

Access validates that `host_id` equals the verified Host principal, that
`relay_version` is 6 and that both ids and the phase are well formed before it
acknowledges the reliable publish. It then forwards the signal to Central over
`POST /api/v1/nodes/session-alerts` through a bounded in-memory queue and never
blocks the WebSocket data plane. The queue bounds distinct
`(host_id, route_key)` pairs at 256 and pending signals per pair at 8; overflow
drops the incoming pair or evicts that pair's oldest pending signal. `running`
and attention phases are latest-state signals and coalesce per pair (a
`running` after an attention phase is the withdrawal and replaces the pending
attention), while a pending terminal transition is retained ahead of any newer
state and a newer terminal appends behind it. Attention and terminal signals are
retried at most once on a 5xx or timeout; a 4xx is definitive; `running`,
including a keepalive, is attempted once. The queue is volatile: on shutdown,
the in-flight request
ends (completed or cancelled) and still-pending signals are counted as dropped,
never attempted.

On the Host side, a transition observed while the transport is connected is not
lost merely because the 512-frame control outbound queue is full or closing.
When that queue refuses a control publish, the transport records the overflow
as a bounded `transport_outbox_overflow` diagnostic and recycles the connection;
the alert monitor retains the refused transition (bounded FIFO of 64, oldest
dropped with a bounded warning), and alerts already queued in the recycled
connection's outbox are carried to the replacement connection (bounded FIFO of
512, oldest dropped). Carried transitions are re-published right after
`HostReady` and before new outbound traffic; retained transitions are flushed on
the next monitor tick before any fresh watch opens. Retained transitions queue
behind carried ones and later transitions queue behind retained ones; the flush
of retained transitions and a newer transition's enqueue are serialized on the
retained queue, so per-session order is preserved even while the last retained
signal is being flushed. Retention ends at the connection writer's write
attempt: an alert still queued behind a failed write is returned to the carry
buffer and re-published on the replacement connection, while the alert whose
own write failed is at-most-once (it may have reached the socket) and is not
retransmitted if the connection drops before its ACK (Access keeps no payload
copy for this lane and the signal has no durable application identity). A
signal generated while no outbox is installed (the transport is already
disconnected) is not retained.
The Host exposes the retention/carry handoffs and target-refresh failures in
bounded, identifier-free counters
(`whalerein_hub_session_alerts_total{disposition}` for `retained`, `carried`,
`replayed` and `dropped`, plus
`whalerein_hub_session_alert_target_refresh_failures_total`), so Access's
`session_alert_dropped_total` is no longer the only lens; a failed eligible
session read is logged and diagnosed as `session_alert_targets_unavailable`
and still releases then reopens watches. On Host graceful shutdown, carried
alerts, alerts still queued in the control outbox, alerts the connection writer
never attempted, and the monitor-owned retained alerts (bounded at 64) are
counted as `dropped` and reported once with a bounded
`transport_shutdown_alerts_dropped` warning; process shutdown has no
replacement connection, so those unsent alerts are lost. The retained buffer is
closed under its own lock, so a transition observed after the drain is counted
as dropped instead of being retained. An alert whose own write failed (and any
alert already written to the socket) remains at-most-once and is not counted as
dropped.

On a reconnect, retained and carried transitions are delivered first as
described above; the replacement connection then installs a fresh baseline
silently, so transitions that occur while disconnected are not replayed. A
source gap always re-baselines silently, so transitions missed during the gap
are not replayed. A `Gap` re-baseline read that fails is retried on the monitor
tick like the opening baseline; while a previously announced attention alert is
pending, the recovered inputs still withdraw it instead of being installed
silently.

The Host learns the Device receive budget through the authenticated SIGMA-I
`ChannelHello.receive`, and learns Access's own Host-to-Access budget through
the Access `REQUEST_KIND_ACCESS_READY` reply described below. There is no
Device-side receive advertisement.

Client IDs and usernames:

```text
host          Authorization: Bearer host:{host_id}:{transport_credential}
device        Authorization: Bearer {signed App-session permit}
```

The credential is split on the first two `:` characters, so a `host_id` cannot
contain `:`; Access rejects such a Host identity at creation, enrollment and
handshake instead of misparsing it.
Hosts authenticate with the per-enrollment transport credential issued by the
enrollment call; the deployment token is used only where no enrollment exists.
A host is inserted into `hosts` on its first successful WebSocket handshake.
Devices authenticate with their signed App-session permit, verified locally by
Access. Channel authorization is computed from the live grants row; a revoked
grant denies HTTP and every WebSocket publish and subscribe. A permit is
presented in the `Authorization` header at the handshake and never in a URL or
a log. A connection may outlive one permit only by sending a fresh, unexpired
permit for the same device and session in a `REAUTH` frame body; Access verifies
and extends the deadline, and closes `4401` when the permit expires without a
valid `REAUTH`.

## Pairing

The local owner asks the Host to send `POST /v1/pairing/invitations`. The Host sends no bearer token;
an `Authorization` header is never accepted, and a well-formed request that carries one is rejected
with `401 unauthorized`.
It signs `whalerein/v1/host-auth|invitation|{host_id}||{signed_at_unix_ms}`
with Ed25519 and ML-DSA-65, and puts `signedAtUnixMs`, `signature` and
`pqSignature` on `PairingInvitationRequest`. Access verifies the exact
registered identity from authenticated `HostReady`. Proofs expire outside
the two-minute past and one-minute future window. Access durably rejects
a repeated proof. The invitation token is random (32 bytes, base64url), stored only
as `SHA-256(token)`, bound to one `host_id`, expires after a few minutes, and
is rejected after a bounded number of failed claims.

`HostReady.display_name` (at most 64 UTF-8 bytes, controls stripped) and
`os_family` (at most 16, `[A-Za-z0-9 ._-]`) are advisory directory metadata.
They never derive the Host id, route, fingerprint or any grant. Access persists
them for the ready Host and exposes them before pairing through
`GET /v1/hosts/{host_id}/directory` with `Authorization: Bearer <invitation
token>`. The route accepts only the exact unused, unexpired invitation for that
Host, returns `HostDirectory{host_id, display_name, os_family}` as protojson with
`Cache-Control: no-store`, creates no account or grant, does not consume the
invitation, and answers every invalid/unknown/expired/used/wrong-host token as
the same 404. The returned values are display decoration; a client must not use
them for pinning, authority or a pairing decision.

A host revokes one of its own grants with
`POST /v1/hosts/{host_id}/devices/{device_id}/revocation` and
`HostGrantRevocation`. The signed message is
`whalerein/v1/host-auth|revoke|{host_id}|{device_id}|{grant_id}|{grant_generation}|{signed_at_unix_ms}`.
The Host closes the exact grant locally first and retries signed delivery.
Access revokes and disconnects the exact matching current grant. A retry for a
grant replaced by a newer generation is acknowledged without changing it. Global
`DELETE /v1/devices/{device_id}` stays the administrator and device
self-revoke path.

`whalerein://pair?v=1&access=<url-encoded public URL>&host=<host_id>&token=<token>&ws=<url-encoded WebSocket URL>`

The optional `ws` parameter is the `ws(s)://` WebSocket endpoint advertised by
Access (normally the public origin plus `/v1/ws`). If it is absent the client
derives `wss` on the Access URL host with the `/v1/ws` path; self-hosted
deployments should always advertise it explicitly. Clients accept a plaintext
`ws://` parameter only for loopback hosts (`127.0.0.0/8`, `localhost` or
`[::1]`); any other WebSocket endpoint must be `wss://`.

The client generates its device id and X25519 identity key once, then runs
hybrid SIGMA-I with prologue:

```text
whalerein/v1/pairing|{host_id}|{token_hash_hex}|{claim_id}
```

### Step 1: HELLO

`POST /v1/pairing/claims` with `PairingClaimRequest{phase=HELLO, claim_id,
device_id, handshake_message=msg1, protocol_version}`. Access verifies the token,
host binding, expiry and failure budget, requires the host to be online, and
forwards a `HostRequest{kind=PAIRING_CLAIM, body=PairingClaim{HELLO,
token_hash, handshake_message}}` to the host. The host consumes msg1, returns
`PairingClaimResult{handshake_message=msg2, host_public_key,
host_fingerprint}`. HELLO is relayed with legacy framing so an unknown peer can
bootstrap; Access then requires the host to advertise pairing support before
it will create a grant. Access persists the public reply and request digest in
`pairing_operations`; no device or grant is activated yet.

The client completes the XX read of msg2, obtains the host static public key
from the authenticated hybrid transcript, computes the fingerprint, and asks the user to
confirm. A mismatch or cancellation ends the flow. No `grants` row exists and
the host has not saved the peer key.

### Step 2: FINISH

Core creates a random 32-byte base64url `device_token` and includes
`SHA-256(UTF-8(device_token))` in encrypted `PairingFinish.device_auth_hash`.
Before sending message 3 it persists the exact confirmed request, device key
binding, endpoint and confirmed Host fingerprint in SecretStore.

`POST /v1/pairing/claims` sends `phase=FINISH`, `confirmed=true`, message 3 and
`device_token`. Access forwards only the hash in `PairingClaim.device_auth_hash`.
The Host completes XX, checks the credential hash against the encrypted FINISH,
and returns the authenticated key and hash. It durably stages the peer and
FINISH replay binding without activating the peer. Changed FINISH ciphertext,
invitation hash or credential hash cannot reuse that staged receipt.

In Standalone, HELLO creates no owner prompt. Verified FINISH records
`pending_approval` and returns that status immediately. The client polls with
`phase=STATUS` and the original claim, credential and FINISH bytes until the
claim deadline. The owner may reject the claim, which terminates polling with
`approval_rejected`. Approval durably binds a new grant ID to the claim and
key as `approved_pending_commit`. No usable grant exists at this point.

After AUTHORIZE confirms the staged peer, Access atomically consumes the
invitation, writes identity/credential/grant state, saves the request digest and
credential-free completion response, and queues generation-bound COMMIT. Only
confirmed COMMIT completes pairing. FINISH responses echo the credential already
held by the client; Access never persists its plaintext. A failed pre-commit
attempt rolls back rather than revoking an older valid grant.

Access commits the grant before it forwards COMMIT, and it persists the exact
FINISH digest with the grant in that same transaction. The sequence is
therefore: Access transaction commits, then COMMIT reaches the Host, then the
Host ACK is stored. A lost FINISH response, a lost COMMIT ACK, or an Access
restart between those steps leaves an outcome that `operation recover <id>` can still
classify as committed, unconfirmed, or unavailable.

An exact FINISH retry after restart recovers the same receipt and COMMIT, subject
to operation expiry, current credential validity and the exact active grant
generation. The request digest covers every FINISH field, including the supplied
credential. A consumed invitation alone is insufficient to recover or create a
new grant. Revocation and grant replacement invalidate old completion receipts.
A FINISH that fails before the commit consumes the invitation, so the same
Device can only retry with a new invitation; nothing about the earlier Device's
grants has changed.
Use `operation list` to find the retained pairing ID. The client command
`operation recover <id>` reloads the request from SecretStore; it never
reconstructs a credential from the operation ID. A lost SecretStore requires
explicit operator revocation and a fresh enrollment.

Concurrent pairing for the same invitation is serialized in Access. There is no
Host-side retry ticket for an authenticated FINISH: the Host refuses to decrypt
ciphertext again once its pending handshake is consumed, so a client that reuses
the original Noise message without Access replaying the recorded result receives
a Host rejection rather than a deduplicated success.

This credential-binding requirement is a coordinated protocol cutover: upgrade
Access, Core/CLI and Host together. Missing or mismatched hashes fail pairing.


## Secure channel

After pairing, both sides run hybrid SIGMA-I with prologue
`whalerein/v1/channel|{host_id}|{device_id}|{channel_id}`.
Pairing uses `whalerein/v1/pairing|{host_id}|{token_hash_hex}|{claim_id}`.
Self-status uses `whalerein/v1/self-status|{host_id}|{device_id}|{grant_id}`.

The channel uses two WebSocket query-lane calls of kind `HANDSHAKE`. The first
carries Msg 1 and returns Msg 2. The second carries Msg 3 and returns an empty
successful result after admission. The Host rejects empty or mismatching
`ChannelHello.grant_id` at Msg 1 and snapshots the authorized Device identity.
Msg 3 proves possession of both keys and the Host rechecks the same grant
before installing the channel. A brand-new managed Cloud channel also stages
its `ScopedAuthority` in `ChannelHello.scoped_authority` at Msg 1 and binds its
`SessionProof` in the `ChannelFinish` payload of Msg 3, so channel
authentication, authorization and session binding complete in those two calls.
A fresh channel therefore needs no Authority relay request and no
post-handshake proof request. An already-established managed channel keeps its
short-lived permit current through the in-channel Access relay described under
Authority below; it does not re-handshake for a renewal.

The protocol label is
`WhaleRein_SIGMA_I_X25519_MLKEM768_Ed25519_MLDSA65_ChaChaPoly_SHA256`.
Initialize the transcript hash to SHA-256 of the label. Mix the prologue
as `SHA-256(h || uint32_be(len(data)) || data)` and mix each following
component in its listed order. X25519 shared secrets must be nonzero.

1. **Msg 1** carries the 32-byte Device ephemeral X25519 public key,
   1,184-byte ML-KEM-768 encapsulation key and `ChannelHello` in that order.
   Mix all three fields. HKDF-SHA256 expands the 32-byte ephemeral seed
   under salt `whalerein/v1/ephemeral` with info
   `whalerein/v1/ephemeral/x25519` (32 bytes) and
   `whalerein/v1/ephemeral/mlkem768` (64 bytes). A brand-new managed Cloud
   channel additionally carries the serialized Cloud-signed `ScopedAuthority`
   in `ChannelHello.scoped_authority`, fetched from Central for this handshake
   and not relayed by Access. The Host verifies its issuer signature, exact
   Host/Device/session scope and absolute expiry against the pinned authority
   key before staging it atomically with the hello; an invalid, superseded or
   expired authority fails the handshake at Msg 1 and never becomes usable.
   Standalone sessions, legacy sessions and in-channel renewals leave the
   field absent.
2. **Msg 2** begins with the 32-byte Host ephemeral X25519 public key and
   1,088-byte ML-KEM-768 ciphertext. Mix both fields to obtain `h_ke`.
   HKDF-Extract uses `h_ke` as salt and `ss_x25519 || ss_mlkem768` as input.
   Expand the resulting PRK under `whalerein/v1/hs/r2i` and
   `whalerein/v1/hs/i2r` for the two 32-byte handshake keys. The remainder
   of Msg 2 is one ChaCha20-Poly1305 ciphertext using the responder key,
   zero nonce and `h_ke` as AAD. Mix this ciphertext to obtain `h_msg2`.
3. **Msg 3** is one ChaCha20-Poly1305 ciphertext using the initiator key,
   zero nonce and `h_msg2` as AAD. Mix this ciphertext to obtain `h_final`.
   Expand the PRK with `whalerein/v1/split || h_final` to 64 bytes
   (`c2h || h2c`). The public handshake binding is `h_final`.

The encrypted Msg 2 and Msg 3 plaintexts concatenate the Ed25519 public key
(32 bytes), ML-DSA-65 public key (1,952 bytes), Ed25519 signature (64 bytes),
ML-DSA-65 signature (3,309 bytes) and payload. Both signatures cover the role
label (`whalerein/v1/sig/responder` or `whalerein/v1/sig/initiator`), the
corresponding pre-ciphertext transcript hash, the signer's two public keys
(Ed25519 and ML-DSA-65), and
`uint32_be(payload_length) || payload`. Core verifies the Host fingerprint
before sending Msg 3. `ChannelReady` is the Msg 2 payload and `ChannelFinish`
is the Msg 3 payload for channel establishment; its `session_proof` field is
absent when the session has no App-session proof.

`ChannelFinish.session_proof` carries a serialized `SessionProof` whose
signature covers the pre-finish transcript hash `h_msg2` (`msg1 || msg2`)
together with the session, Host, Device, channel ID and validity window. The
responder verifies it against the `session_proof_public_key` bound by the
`ScopedAuthority` staged with Msg 1 before it installs the channel. The proof
travels inside the encrypted and Device-signed Msg 3, so it adds no extra
flight and cannot be stripped, altered or replayed: `h_msg2` is unique per
handshake and differs from `h_final`, which additionally mixes Msg 3 and
remains the only transcript input to the traffic-key split.

The former out-of-band proof registration `POST /v1/sessions/{session_id}/proof`
is deprecated for this release. Core embeds the proof in Msg 3 instead, so the
route is dead: no supported client calls it, and Access validates the submitted
proof's permit, session/Host scope and signature, then relays it without
granting a channel from it. It stays registered for
rolling-upgrade safety and is removed in the next coordinated protocol
cutover, once every supported Core build carries the proof inside
`ChannelFinish`.

The Device picks a fresh random channel ID and binds it through the
prologue. A channel must rotate at 24 hours or at 1,048,576 records in either
direction, whichever comes first. After rotation the Device uses a new channel
and retains command recovery through the original `command_id`.

### Self-status after grant closure

The service-only route `POST /v1/hosts/{host_id}/self-status` accepts an
inline v1 `HostRequest` of kind `SELF_STATUS`. Its `SelfStatusRequest`
contains the grant, Device ID, one random challenge, an opaque handshake frame
and the `finish` bit. The first call carries Msg 1 and returns Msg 2. The
second call carries Msg 3 and returns a ChaCha20-Poly1305 record with AAD
`whalerein/v1/self-status/result` under the Host-to-Device key. The challenge
hex is the channel ID for this record. Its plaintext is a `SelfStatus`
message with the verified grant, challenge and revocation state. The outer
reply carries correlation metadata and opaque bytes. Access does not inspect or
assert the grant state.

Application messages use `EncryptedFrame{channel_id, nonce, ciphertext}` where
`ciphertext` is ChaCha20-Poly1305 and `nonce` is a per-channel, per-direction
monotonic 64-bit record counter:

```text
nonce = 00 00 00 00 || uint64_be(counter)
```

Each direction starts at counter 0 and increments once per record. The four
leading zero bytes are the suite epoch check: a retired random nonce is
rejected as `invalid nonce` instead of being read as a counter. A sender that
reaches `2^64 - 1` fails closed with `nonce counter exhausted`; reuse requires
a fresh handshake with fresh ephemeral keys. AAD is:

```text
request: whalerein/v1/request|{request_id}|{host_id}|{device_id}|{kind}|{command_id}|{expires_at_unix_ms}
event:   whalerein/v1/event|{host_id}|{device_id}|{channel_id}|{created_at_unix_ms}
```

The receiver keeps an authenticated 128-record window per direction. A record
whose counter is above the highest accepted one is accepted and slides the
window; a counter already inside the window is a duplicate and is rejected as a
replay; a counter older than the window is rejected as stale. Authentication
runs before the window advances, so a wrong AAD or MAC never moves it: the
intact record with the same counter may still be accepted. Out-of-order
completion within the window is supported, so concurrent in-flight requests and
responses may finish in any order. The window is not a second message
identity: `request_id`/`command_id` dedupe, typed history intervals and live
Attempt sequences still suppress business-level repeats, but an exact
retransmitted frame is rejected at the channel layer and recovery uses a fresh
authenticated lookup.

A Host can keep multiple channels for the same Device. Each channel has its
own keys, counters, replay windows and observation state. A new handshake leaves
other channels active. The Host bounds live channels per Device and globally
and reclaims channels after an idle interval. An authenticated in-flight
request retains its channel through the response. Revoking a grant closes all
channels for that grant. A wrong or closed channel, a bad nonce encoding, a
failed MAC or a failed AAD rejects the message without side effects. The
retired classical transcript-derived suite and its random nonces are not
accepted on this epoch.

## Requests and results

The durable command lane runs on the device request channels of the WebSocket
transport. A Device publishes a `HostRequest` with `kind=COMMAND` to
`host/{host}/device/{device}/command`; Access authenticates the connection
principal, checks the active grant, `expires_at`, `protocol_version` (1) and
`relay_version` (6), validates exactly one body representation, applies the
same `(host_id, device_id, command_id)` digest idempotency as before, and
forwards to the Host. A non-matching relay epoch is rejected with
`protocol_version_incompatible` before admission.

Successful admission returns a `RequestReceipt` on
`host/{host}/device/{device}/receipt` with `correlation` equal to the request
id. A denial returns `status=rejected`; there is no HTTP submission route.
`RequestReceipt` carries no reason field, so an application-level refusal that
reaches the lane (an oversize body or a protocol-version mismatch detected at
admission) is a terminal rejection without a specific error code; the precise
`payload_too_large` / `protocol_version_incompatible` guidance applies only to
the transport-level rejection path that carries an explicit error (for example
the relay-epoch ACK). A frame the transport validator cannot decode is refused
there with its own explicit error before the lane is reached. A receipt is bound to its request identity. Submitting an already-admitted
`command_id` under a different `request_id` is a new submission: Access
answers it with a `status=rejected` receipt for that new `request_id` (the
receipt's `command_id` still names the durable command) and never reuses the
earlier request's receipt. Retrying with the same `request_id` returns the
durable receipt. The caller recovers the durable outcome by `command_id`
through `GetCommandResult`; a rejected duplicate must not be treated as proof
that the original execution did not happen.
`HANDSHAKE`, `QUERY`, `PAIRING_CLAIM` and internal Access notices are not
accepted on the command channel and fail before forwarding. When the Host has
no WebSocket connection Access records `host_offline` with
`forward_state=none` and returns that receipt; otherwise it inserts `received`,
`forward_state=pending`, publishes after the transaction commits, and records
`published_once`.

The representation is per hop, not per message. Access may receive an inline
`body` and publish the same complete ciphertext as a `body_reference` on the
Host hop, or receive a `body_reference` and reuse it. It may also stage an
inline body under the original `request_id`, `command_id`, digest and expiry
before publishing the reference. The same rule applies in reverse. The Host
always validates and dispatches the same complete message; it never sees a
fragment and cannot tell which hop changed representation except from the
carrier fields.

A Device publishes an empty frame to `host/{host}/device/{device}/read` with
`correlation` equal to the request id and receives a `RequestState` on
`host/{host}/device/{device}/state` with the same correlation. This is the only
authoritative status read for a durable command; there is no HTTP route for
sessions, messages, interrupts or approvals, and an admitted query has no
durable row to read. When the complete result body was stored rather than
inlined, `RequestState.result_reference` locates it.

`HostResult` from the host conditionally updates the same command row. It
carries the same required `relay_version=6`. Allowed transitions:

```text
received      -> host_offline, rejected, host_accepted, succeeded, failed, unknown
host_accepted -> succeeded, failed, unknown
unknown       -> succeeded, failed
```

`host_offline`, `rejected`, `succeeded` and `failed` are final. The current
Host publishes the confirmed result directly. Readers continue to recognize
`host_accepted` as an explicit nonterminal result: the Host uses it for an
in-progress duplicate, and persisted rows may carry it from earlier results.
`received` records Access admission, `host_accepted` records Host acceptance
(in progress), and `unknown` records an unconfirmed outcome.

For a duplicate command, the Host reports `host_accepted` with a content-free
error code `conflict` and detail "operation is still in progress" while the
original execution is `Admitted`. Access treats a nonterminal `host_accepted`
command result as an in-progress duplicate: it keeps the command in its
bounded retry lifecycle instead of persisting a terminal outcome, so a later
duplicate can recover the confirmed journal result. When the journal is
already `Unknown`, the Host reports outer `unknown` with error `unavailable`
and detail "operation outcome is uncertain"; Access persists that as terminal
`unknown`, which a later authenticated `succeeded`/`failed` result may still
upgrade. Rolling compatibility: older Hosts report `unavailable` for both
duplicate cases, so Access treats their in-progress duplicate as terminal
`unknown` (pre-fix behavior); a newer Host paired with an older Access node
records `host_accepted` as an intermediate state. Upgrade Access and Host
together for the in-progress duplicate behavior.
`GetCommandResult` returns the journal state inside a successful outer
`HostResult`: an `Admitted` row's inner `CommandResult` carries
`status=host_accepted` and error code `unspecified`, while an `Unknown` row
carries `status=unknown` and `unspecified`. The `conflict`/`unavailable` codes
and the "still in progress"/"outcome is uncertain" details belong to the
duplicate-submission reply path, not to this lookup. A post-invocation failure
to persist the terminal outcome is reported as `unknown`/`unavailable` (never
`failed`), because the source may have applied the operation; a Fork in that
state uses the `UNKNOWN` lifecycle receipt with its parent reconcile key, and
the admitted journal row remains the duplicate fence. That row stays `admitted`
after the failed write, so a later duplicate submission or `GetCommandResult`
reports `host_accepted` until a restart or explicit recovery promotes it, while
only the immediate reply carries the uncertain outcome.

A retry that finds the Host offline does not finalize a row that was already
published, or whose earlier attempt may have written the frame, as
`host_offline`: an already-published row stays `received`, and an ambiguous
attempt records `unknown` once the retry budget is exhausted. A later
authenticated Host result can settle either outcome.

`HostResult` carries exactly one of `result_body` and `result_reference` when a
body exists. `HostReady`, pairing results and internal control results are
small bootstrap bodies and stay inline. The Host and Access publish a complete
result inline when it fits the receiver's advertised inline bound and the hop
packet, and otherwise stage the exact ciphertext under `PAYLOAD_PURPOSE_RESULT`
and publish a `result_reference` with the same request and command identity. A
query result is therefore admitted whole and never fails or shrinks for a
transport-size reason; `payload_too_large` means the complete message cannot be
represented even by reference (it exceeds the logical envelope budget). A
packet-sized terminal status may carry neither representation when the complete
body could not be admitted; the recorded outcome, error code and command
identity are unchanged, and the client reports confirmed completion with scoped
recovery.

The device transport is Host-scoped, not session-scoped. The device
subscribes to its channels per Host (`host/<host>/device/<device>/event`);
every watch reads that one subscription and filters by session. A Host
connection is therefore opened by the client, may outlive any watch, and
reports `connecting`, `connected`, `reconnecting` or a terminal `offline` with
a code. A session ending never implies the Host is offline.

Durable command results are read only by `request_id`. A query result instead
returns on the correlated `host/{host_id}/device/{device_id}/reply` channel. The result body stays
encrypted for the channel that produced it; after a reconnect the client reuses
the same `command_id` (host dedupe; a new `request_id` is rejected and the
client then queries `GetCommandResult`) to obtain the terminal payload over the
new channel.

Only control commands persist a terminal result for recovery or lifecycle
receipts (`CreateSession`, `Fork`, `Send`, `Interrupt`, `SetModel`, `Approve`,
`AnswerQuestion`, queue edits, and attachment open/close handles); those
receipts are content-free control metadata. Query/read operations — history
pages, message-reply evidence, runtime/model state, catalogs, pending queue
snapshots and attachment pulls — never write a result to the Host journal. A
safe read retried after channel loss (including with the same
`request_id`/operation id) is re-executed and returns fresh content rather than
replaying stored conversation, queue or attachment data. Rejections return
their canonical receipt without creating a durable row. Recovery and
command-result reads ignore legacy non-control journal rows; upgrading a Host
scrubs legacy content-bearing journal results while preserving control recovery
rows.

### Access receive advertisement

`HostReady` (Host to Access) carries the Host receive budget for the
Access-to-Host `request` hop. After Access registers a valid epoch-6
`HostReady`, it publishes one `HostRequest{kind=REQUEST_KIND_ACCESS_READY}` on
`.../request` whose inline `body` is Access's own `ReceiveAdvertisement`. The
Host records it as the Access receive budget for the Host-to-Access
`result`/`event` hop. Access republishes this control notice when its effective
budget or connection generation changes. The Host does not answer it and does
not treat it as a business request. This is how the Host obtains the middle-hop
budget; `ChannelHello.receive` supplies the Device budget used for preview
splitting. A Device cannot submit `REQUEST_KIND_ACCESS_READY`.

Current implementation: Access validates `HostReady.receive` against the shared
transport relations and emits its own advertisement with a named profile and
transfer timeout, but it does not yet retain the Host's advertised budget or
rewrite an oversized inline body into a reference; the stock Host does not
record `REQUEST_KIND_ACCESS_READY` and derives its result inline threshold from
the packaged default profile. The default profiles agree, so no live failure is
known; the hop-fit rule remains the contract. See [Access known
gaps](../../docs/architecture/access.md#known-gaps-and-open-decisions).

### Host route attachment

A managed Host announces its serving node in the `HostCredential` it receives
at enrollment (`node_id`, `incarnation`). It keeps a durable monotonic
`route_generation`, increments it before each runtime start, and adds a proof to
`HostReady`: `route_generation`, `route_challenge`, `route_signed_at_unix_ms`,
`route_signature`, `route_service`, `route_environment`,
`identity_ed25519_public_key`, `identity_pq_public_key` and `route_pq_signature`.

Both signatures cover the UTF-8 canonical string
`whalerein/v1/host-route|attach|service|environment|host_id|node_id|incarnation|challenge|generation|base64url(identity_pq_public_key)|signed_at_unix_ms|base64url(authority_id)|base64url(display_name)|agent_count|connected_clients|summary_at_unix_ms`.

Base64url values omit padding. A closing proof appends `|closing` to the canonical input. The wire authority ID is an opaque scope
digest. Standalone proofs use an empty managed route tuple and generation
zero. Agents are counted per enabled logical Agent and clients per distinct
connected device. The Host coalesces changed counts and refreshes them on the
readiness heartbeat. Access verifies the keys and the signature, rejects
timestamps that move backward or repeat in the same generation, records its
receipt time, and forwards the exact managed proof and receipt time in
`HostRouteAttach`. Central verifies the current enrollment binding and records
its own observation time. Directory `HostInfo` exposes `display_name`,
`agent_count`, `connected_clients`, `summary_observed_at_unix_ms`, and
`summary_stale`. Freshness uses the reporting server's observation clock and
the lesser of twice the heartbeat interval and 120 seconds.

### Result notices

Access commits durable notice intent in the same transaction as the
authoritative outcome, before any WebSocket send. A send failure is
retried from that intent; a lost notice never loses the recorded fact. A
reference is eligible for delivery only after its complete matching ciphertext
is readable, and a notice never advertises an unfinished upload.

After an outcome and its durable notice intent commit, Access publishes a
`RequestStateNotice` on `.../d/{device_id}/notice`. The notice is always a
single packet-sized metadata message. It carries `request_id`, `command_id`,
status, update time and, only after the complete matching ciphertext is
readable, `result_reference`. It carries no plaintext content, preview text or
business payload. Duplicate notices are harmless. A receiver that missed one
reconciles through the WebSocket `read` channel and the original command
identity, and performs one final authoritative lookup before an authorized,
unconfirmed wait expires.

The same rules apply to control observation: Access forwards a validated
`EventEnvelope` or its reference only after the durable event copy exists, and
a reconnecting receiver reconciles from its original watch and history cursor.
A live preview on the live channel has no durable event copy, no reference and no
replay; losing it leaves derived display state incomplete until the committed
control message or an authoritative read repairs it. A stale notice never
reopens expired content, a revoked scope or a closed execution. No new plaintext
content is added to the relay; previews remain sealed, notices carry metadata only,
and complete bodies travel inline when they fit or through the HTTPS directory.

## Routed source contract

A Hub serves one external Host identity per service authority and may expose
several checked source instances through it. The routed contract is negotiated
independently of the application protocol: `ChannelHello.routing_version` and
`ChannelReady.routing_version` carry it, and the Hub rejects an unknown value
before disclosure or dispatch.

- `ListSources` returns `SourceCatalog` for a device with read rights, scoped
  to the current authority's checked Agents. Each row identifies a stable,
  Host-owned `agent_id` and gives `product`, `name`, `profile`, `status`,
  `conflict`, `sessions`, group-level `clients`, and `last_seen_unix_ms`.
  `conflict` is true exactly when `status` is `conflict`. An attached Agent may
  also report its ephemeral `current_instance_id`. Visibility generation
  advances when the checked set, incarnation, or conflict fence changes.
- `SessionSummary.instance_id` is the owning logical Agent ID. Public session
  identifiers are Hub-issued and unique within the authority, allowing
  `(host_id, session_id)` to address sessions even when native IDs collide.
- `CreateSession.agent_id`, `ListModels.agent_id`, and
  `GetHostCapabilities.agent_id` are required. A missing ID yields
  `invalid_argument`, an unknown ID yields `not_found`, an offline Agent
  yields `unavailable`, and a conflicted Agent yields `conflict`. The Host
  resolves the exact logical Agent before native dispatch.
- `ListSessions.instance_id`, `SelectSessionModel.instance_id`, and
  `Approval.instance_id` refer to the logical Agent where those fields are
  present. `ListSessions` without a selector aggregates every checked Agent
  the caller may read; naming an unknown, unchecked or unshared Agent returns
  `instance_unavailable`. `limit == 0` means 50 and non-zero values clamp to
  `1..=200`.
- `SelectSessionModel.instance_id`, when present, fences the resolved session
  owner: naming a different checked Agent is refused as a cross-Agent scope
  denial (`forbidden`, wire `scope_denied`), while an unknown or unchecked
  Agent returns `instance_unavailable`. Omitting the selector keeps the
  existing session-target behavior. The selector is part of the operation
  digest; a replay of a pre-selector operation matches the legacy digest with
  the selector omitted.
- `ListSessions.query` is a case-insensitive title/cwd filter, `cwd` is an
  exact workspace filter, and `include_archived` controls archived visibility.
  `SessionList.archived_count` and `SessionList.workspaces` always describe the
  query/cwd-filtered inventory before archive filtering, so a client can show
  an accurate project list and archive affordance from page 1.
- A session page cursor is opaque and bound to the full filter scope and the
  ordered inventory it came from. A changed filter scope or inventory returns
  `snapshot_required`; the client reloads page 1 rather than resuming at a
  shifted position. Page order is active first (`needs_confirmation` or
  `running`), then `updated_at_unix_ms` descending, then stable session id.
- `ListSessions` never blocks on a full adapter crawl. Existing inventory is
  served immediately with a debounced background refresh; a cold inventory
  fetches one page synchronously and backfills older pages asynchronously.
- `SourceCapabilities` describes what the selected instance can prove. It
  declares the model and lifecycle flags `model_selection`, `model_catalog`
  (tag 201), `model_read` (tag 202), `session_fork` and `session_create`
  (tag 301). The Host Hub enforces the selected instance's capability set at
  admission: except for `ListSources` and `ReadMessageReply`, an operation the
  instance does not advertise is rejected as
  `unsupported_capability` (canonical detail `capability_missing`) and never
  reaches the adapter. Capability discovery grants no read, mutation or
  approval right; the Host grant and the owner's checked set are intersected
  separately.
- A Host from before these additive flags omits `model_catalog`, `model_read`
  and `session_create` while still reporting those operations through
  `GetHostCapabilities`. The Host admits or rejects model queries, create and
  fork from its capability set, so omitting the flags alone does not make them
  unusable. Creation discovery is the compatibility exception: Core treats a
  false or absent `SourceCapabilities.session_create` as unconfirmed and checks
  each eligible Agent's `GetHostCapabilities` before concluding that creation
  is unsupported.
- Inventory is per instance. Only the final complete page for the current
  scope and visibility generation replaces membership. A partial page keeps
  previously authorized rows marked stale. Unsharing removes the instance's
  rows immediately, including during an outage.

### Approval identities

The Hub mints a public approval id bound to one enrolled instance, its runtime
incarnation, the routed session and the exact native request. The Host Hub
verifies approval existence, Agent eligibility and expiry, then compares the
expected version and the public `whalerein/v2/approval` digest over the
**public** approval and session ids, the displayed review fields, version and
expiry with the recorded approval before admitting a `ResolveApproval`
decision. A version or digest guard mismatch returns
`approval_version_mismatch` and is never forwarded to the adapter or DSH. The
routed contract uses the `whalerein/v2/approval` domain and the vectors in
`proto/v1/approval_digest_v2_vectors.json`. The adapter retains the native
guard separately and checks it at native resolution; a public digest is never
forwarded as the native guard.

## Query lane

Post-pairing SIGMA-I establishment and session queries use one WebSocket
request/reply lane. It reuses the existing Host `request`/`result` channels and
adds one Device ingress and one Device reply channel. The command lane is
separate: durable command admission, exact heartbeat and authoritative result
read use the WebSocket `command`, `heartbeat` and `read` channels.

1. **Device to Access.** The Device sends one binary `HostRequest` with
   `kind=QUERY` or `kind=HANDSHAKE` and a non-zero `expires_at_unix_ms` on the
   `host/{host}/device/{device}/query` channel. The frame carries
   `correlation = request_id` and `deadline_unix_ms` equal to
   `expires_at_unix_ms`; a query without a live deadline is refused before
   dispatch. A QUERY carries exactly one of `body` and `body_reference`; a
   HANDSHAKE carries inline `body` only. Access binds the frame to the
   authenticated connection and the verified App-session permit that admitted
   it; a client cannot claim another connection identity.
2. **Access admission.** Access rejects a wrong relay epoch, a channel/body
   scope mismatch, a missing correlation, an elapsed deadline, or a stale
   connection/grant/enrollment scope. It keeps one transient waiter keyed by
   `(host, device, connection, request_id)` with the immutable admitted scope
   and the original deadline. It creates no durable request row and no body
   object for an ordinary query.
3. **Access to Host.** Access sends the same `HostRequest` on the existing
   `host/{host}/request` channel with `connection_ref`, `grant_generation` and
   `enrollment_generation` filled from the admitted scope. The frame carries the
   same correlation and the remaining deadline.
4. **Host to Access.** The Host sends `HostResult` with the same
   host/device/request identity on the existing `host/{host}/result` channel,
   correlated by the request id and bounded by the remaining deadline. A result
   whose deadline elapsed before sending is dropped. Access validates the
   correlation and keeps the original waiter deadline.
5. **Access reply.** If the result carries `result_reference`, Access verifies
   that the object is ready, still bound to the original waiter scope and the
   current grant, and marks the reference issued before sending it. Access
   sends the `HostResult` on `host/{host}/device/{device}/reply` with the same
   correlation and the remaining deadline, on the exact admitted Device
   connection, then removes the waiter.
6. **Core waiter registry.** Core keeps a per-connection waiter registry keyed
   by request id and connection generation. It subscribes to the reply channel
   before sending a query. A reply for another request, device, Host or
   connection generation never completes a waiter. Reconnect fails admittees
   with a retryable transport error; a safe read is reissued within the
   remaining caller deadline.
7. **Command boundary.** `kind=COMMAND` is not admitted by the query ingress.
   Command submission, lease renewal and the authoritative result read use the
   dedicated WebSocket request channels (`command`, `heartbeat`, `read`); there
   is no HTTPS command lane.

Access restart drops transient waiters. A Device then sees no reply and may
retry the safe read. An object that was already issued remains fetchable within
its original deadline and current grant.

### Query-lane frame fields

| Field | Set by | Rule |
|---|---|---|
| connection binding | Access | The WebSocket server binds every frame to the authenticated principal and connection instance. Access reads that binding at admission and fills `HostRequest.connection_ref`; a client-supplied value is rejected. |
| `correlation` | Device / Host / Access | UTF-8 `request_id` on both request and reply. It must match the admitted waiter. |
| `channel` | Device / Access | Must equal the fixed channel of the lane: `host/{host}/device/{device}/reply` on the Device request and `host/{host}/result` on the Access-to-Host hop. A different channel is rejected by the subscription authorization. |
| `deadline_unix_ms` | Device / Access / Host | Required on every deadline-bound query-lane frame in both directions. It is the absolute application deadline, already capped by any shorter upstream value; a frame whose deadline has elapsed is not sent. |

The reply is delivered on the same authenticated connection instance that
submitted the query; Access keeps the waiter keyed by that connection, so a
reply can never reach a different connection or device. Access, Host and Core
enforce the original application deadline from `HostRequest.expires_at_unix_ms`
independently, including frames already in flight.

`HostRequest.transport.enrollment_generation` records the managed enrollment
generation captured at submission. The epoch-6 top-level `HostRequest` fields
`connection_ref = 17`, `grant_generation = 18` and `enrollment_generation = 19`
carry the admitted query scope to the Host. They are Access-filled; a Device
cannot set them because a Device never publishes on the Access-to-Host lane.
The Host binds observation ownership, channel admission and reply affinity to
that exact scope. A re-added Host or re-paired client with a newer generation
cannot attach to an older query.

## Pairing and revocation replay

A device revocation is one access transaction writing `grants.revoked_at`,
after which ACLs computed from the grants table deny HTTP and every WebSocket
publish and subscribe. Access then closes the device's WebSocket connections and
publishes a `RevocationNotice` to the host. `replayed_at` is written only
after the host acknowledges. If the host is offline or Access restarts first,
the pending notice stays `replayed_at IS NULL` and is replayed on the next host
readiness signal. The host sets `revocations_pending=true` when it connects and
rejects every new channel handshake until it has received a
`RevocationNotice{final=true}` (an empty final batch when nothing is pending).

The Host also owns an opaque `grant_id` for each grant. A COMMIT
acknowledgement carries it in `PairingClaimResult.grant_id`; Access persists it
in `pairing_outcomes.grant_id` and returns it to the Device as
`PairingClaimResponse.grant_id` on success and on an exact FINISH retry after a
lost response or restart, without a second Host round trip. It is not derived
from a name, account or route. An empty value means an old Host that predates
Host-owned grants; Access preserves a previously stored value when a later
confirmation arrives empty. A Device that reads the authenticated pairing
outcome (`GET /v1/external/hosts/{host_id}/pairings/{operation_id}`) receives
`state` and, for a `ready` outcome, the same `grantId`; a ready outcome that
omits the grant identity cannot establish a channel and is rejected instead of
producing an unusable profile.

Each `(host_id, device_id)` grant has an Access-owned monotonic generation.
Pairing COMMIT carries `PairingClaim.grant_generation`; the direct notice and
its durable outbox record use the same committed value. Revocation notices carry
`grant_generations[device_id]` independently for each listed device. An omitted
entry means legacy generation zero, never a wildcard. `revoked_at_unix_ms` is
diagnostic timing, not authorization ordering.

Hosts retain the greatest revoked generation per device across repairs. A notice
for an older generation acknowledges processing but preserves newer peer/channel
state. A COMMIT at or below that watermark, or older than an installed peer, is
rejected. Access marks replay only when the grant generation still matches the
ACKed notice. Access and Host must be upgraded together for these guarantees.

The host never calls Access to delete an ACL and never persists an independent
authorization list. Access is always authoritative on conflict.

## External account mode

Standalone mode never sends these messages. When an operator configures the
service identity, issuer and pinned verification keys for external account
mode, Access admits an enrollment only after two independent checks:

1. **The authorization.** The issuer signs the canonical text form, and no
   JSON is part of the signed bytes:

   ```text
   whalerein/v1/ext-auth-v1
   |{authorization_id}
   |{issuer}
   |{audience}
   |{purpose}
   |{workspace_id}
   |{region_id}
   |{operation_id}
   |{enrollment_revision}
   |{precondition}
   |{expected_revision}
   |{host_id}
   |{sha256(host_pubkeys, sorted, length-prefixed)}
   |{device_id}
   |{sha256(device_pubkeys, sorted, length-prefixed)}
   |{issued_at_unix_ms}
   |{expires_at_unix_ms}
   |{base64url(nonce)}
   |{base64url(session_proof_public_key)}
   |{key_id}
   ```

   Field order is fixed. Empty values stay empty. Key sets hash as sorted,
   length-prefixed values, so ordering never changes the signature. Access
   checks the issuer, the audience against its own service identity, the
   purpose, the region, the expiry, and that the signing key was valid at
   `issued_at_unix_ms`. An untrusted issuer, an unknown key id, a failed
   signature or a key outside its window refuses the request.

   The final `key_id` line is inside the signed bytes, not a transport
   envelope: it selects the pinned verification key and its validity window,
   so pinning one key under two ids cannot reuse a signature and audit
   attribution cannot be rewritten. `session_proof_public_key` is the reserved
   App-session proof key bound at session creation (32 raw bytes, raw-URL
   base64); it is empty for a host enrollment authorization. For a device
   session permit, `nonce` is a stable binding to the Device credential the
   authorization was minted for, not a per-request replay nonce; a host
   enrollment also carries the nonce into its proof-of-possession input.

2. **The Host's proof of possession.** The Host signs the enrollment proof
   input with the approved Host **signing** key:

   ```text
   whalerein/v1/enrollment|{authorization_id}|{base64url(nonce)}|{host_id}|{base64url(host_signing_public_key)}|{operation_id}
   ```

   Access requires the asserted signing and Noise keys to be exactly the
   approved pair, and it verifies the proof against that signing key. A
   changed key, a stale nonce or a proof lifted from another operation is
   refused.

`POST /v1/enrollments/hosts` commits the operation row, the enrollment row and
a hashed transport credential in one transaction, so a lost reply is recoverable:
the same authorization with the same payload returns the recorded status and
**no** second credential, while a changed payload reports
`operation_conflict`. The transport credential is delivered only by the call that
commits the enrollment, and the enrollment stays `enrollment_pending` until an
authenticated connection is observed.

`POST /v1/enrollments/hosts/{host_id}/credential` delivers a replacement
credential after the Host proves possession with a `credential_replacement`
proof whose subject is the authorization id. A target node that has never held
the Host (idle-Hub cross-node migration) bootstraps the enrollment from a
target-scoped `host_credential_recovery` authorization: `precondition` carries
the original approved enrollment operation id and `operation_id` is the fresh
recovery operation. Access refuses an empty or invalid `precondition`, verifies
issuer, audience, region, purpose, workspace, host id, revision, both approved
Host identity keys and the proof, and creates the enrollment with `operation_id`
from `precondition` and `current_credential_operation_id` from the recovery
`operation_id`, starting at credential generation 1. The recovery operation row
and replay fencing use the fresh operation id; the same authorization returns a
credential-free receipt and never a second credential. That `200` receipt carries
the additive `credentialIssued` boolean (true only when this response delivered
the credential) and `operationId`; a replay has `credentialIssued: false` with an
empty credential placeholder. Clients should report a replay as already
delivered and request a new credential recovery authorization rather than as a
malformed success response. The fields are additive and older clients may ignore
them. A disabled or differently
bound local enrollment is refused instead of overwritten. Same-node recovery
keeps its existing enrollment; an empty `precondition` is ignored, while a
non-empty one that names another original operation or Host key pair is refused
as a differently bound target recovery.

`GET /v1/operations/{operation_id}` reports state, bindings and revisions. It
never returns a credential.

Cloud tracks enrollment presence and route summaries from Access's stateless
control-plane heartbeat (`POST /api/v1/nodes/heartbeat`), which reports
connection-derived `online`/`offline` state from the in-process WebSocket
registry. It is not derived from a Device Will, and a device-only network loss
does not change the Host directory presence.

A pending enrollment whose current credential belongs to a later recovery
operation (a target migration bootstrap, or recovery before `HostReady`) and
its device-grant/revocation-fence rows are omitted from the heartbeat snapshot
until `HostReady` advances the enrollment. This prevents Central's stale-route
eviction from deleting a target bootstrap before the Host's route attach.

Host directory summaries (`HostReady`) carry `agent_count` and
`connected_clients` counts signed by the Host; full per-client identities stay
local to the Hub. Device request submission cannot invoke internal control
request kinds.

### App-session permit

A Device session permit is the same
`ExternalAuthorization` message with `purpose=device_session`, carried as one
unpadded base64url token (`base64.RawURLEncoding`) in
`Authorization: Bearer <permit>`. The token is a short-lived bearer credential
whose issue-to-expiry lifetime is at most five minutes; Access verifies the
signature, issuer, audience, region, environment, authority revision, device
key, proof key and time window locally against the pinned keys and never calls
Cloud for admission. Presenting the token within its window is the admission
proof, so `nonce` is not a per-request challenge.

Access strict-decodes the token before touching the credential digest. A padded
spelling, a non-zero trailing bit or any other non-canonical base64 form is
refused, and `credential_hash` is `SHA-256` of the decoded protobuf bytes, never
of the base64 text. One permit therefore has exactly one accepted spelling and
one digest; two encodings cannot fence each other out as separate credentials.

### Typed send follow-up

The encrypted `ReadMessageReply` query uses the session ID and the submitted
message identity from the authenticated submission receipt.
`MessageReply.submittedMessageId` echoes that scope. The result is a typed state,
never flattened content:

| State | Payload | Meaning |
|---|---|---|
| `MESSAGE_REPLY_PENDING` | none | No association or settlement evidence yet. |
| `MESSAGE_REPLY_COMMITTED` | `committed` | The Source associated the exact submission with a canonical committed message. |
| `MESSAGE_REPLY_INPUT_REQUIRED` | `pending_input` | The owning active work waits for one or more evidenced `InputKind` values. |
| `MESSAGE_REPLY_UNCERTAIN` | none | Evidence cannot bind the submission to one reply. |

`CommittedMessageRef` carries the Host-qualified `SessionKey`, canonical
`message_id`, opaque `source_locator` and `projection_id`. Resolve it through the
exact `HistoryRead` selection; the reply body stays in history. `committed` is
present exactly for `COMMITTED`, and `pending_input` is present exactly for
`INPUT_REQUIRED`. Pending and uncertain results carry neither. The kinds use the
same `InputKind` vocabulary as `WaitSession`; they are informational and never
answer an approval or question. An input claim belongs to the same active
submitted operation, and a late reply from another send cannot satisfy it. A
query never admits a new message and never resubmits one.

## HTTP surface

This table lists the client- and Host-facing routes that are part of the
stable contract; it is not exhaustive. The authoritative route table is
`services/access/internal/httpapi/server.go`.

```http
POST   /v1/pairing/invitations        host signature (no bearer)
POST   /v1/pairing/claims              token in body
GET    /v1/hosts                       device bearer token
GET    /v1/hosts/{host_id}/authority    device bearer token
POST   /v1/hosts/{host_id}/authority    device bearer token (in-channel ScopedAuthority renewal relay)
GET    /v1/hosts/{host_id}/directory    invitation token (pre-pair display metadata)
DELETE /v1/devices/{device_id}          device bearer token (self) or admin
POST   /v1/hosts/{host_id}/devices/{device_id}/revocation  host signature
POST   /v1/enrollments/hosts           portable authorization + Host proof
POST   /v1/enrollments/devices/pairing  Cloud authorization and SIGMA-I proof
POST   /v1/sessions/{session_id}/proof  device bearer token (deprecated; Core carries the proof in SIGMA-I Msg 3)
GET    /v1/operations/{operation_id}   admin bearer (original-endpoint proof pending)
POST   /v1/relay/objects               Host authority or Device bearer token
PUT    /v1/relay/objects/{object_id}   Host authority or Device bearer token
POST   /v1/relay/objects/{object_id}/finish  Host authority or Device bearer token
GET    /v1/relay/objects/{object_id}   Host authority or Device bearer token
POST   /v1/relay/objects/{object_id}/verify  Host authority
DELETE /v1/relay/objects/{object_id}   Host authority or Device bearer token
GET    /healthz
GET    /readyz
GET    /metrics
```

`GET /v1/hosts` is paginated for the calling Device bearer so a large
directory is never returned as one unbounded body. The response body remains a
`HostList` with no page fields; page metadata travels in headers. Optional
query parameters are `limit` (1–500, default 500) and `offset` (0–1,000,000,
default 0). Entries are ordered by `host_id` ascending, and these four headers
are set on every successful listing:

| Header | Value |
|---|---|
| `X-Whalerein-Hosts-Limit` | effective `limit` |
| `X-Whalerein-Hosts-Offset` | requested `offset` |
| `X-Whalerein-Hosts-Returned` | number of entries in `HostList.hosts` |
| `X-Whalerein-Hosts-Truncated` | `true` when at least one authorized Host follows this page |

A client that sees `X-Whalerein-Hosts-Truncated: true` continues with
`offset` advanced by `X-Whalerein-Hosts-Returned` until it receives `false`;
it must not treat a single page as the complete directory. A truncated page
with `X-Whalerein-Hosts-Returned: 0` cannot advance and leaves the listing
incomplete. Because `offset` is capped at 1,000,000, a client that cannot
reach `Truncated: false` within the cap reports the listing as incomplete
rather than assuming every Host was seen. A malformed or out-of-range `limit`
or `offset` is `400 invalid_argument`.

### Temporary ciphertext directory

`/v1/relay/objects` is the Access-owned temporary ciphertext directory. The
routes use a node-scoped owner path under the configured Access origin: the
caller resolves `owner_node_id` to that node's configured base path (for
example an ingress prefix or node host). A single node serves its own path
directly. No route accepts a filename, MIME type or content metadata outside
the sealed ciphertext.

| Route | Request | Success | Purpose |
|---|---|---|---|
| `POST /v1/relay/objects` | `RelayObjectReserveRequest` | `RelayObjectReservation` | Reserve exact bytes, scope and expiry; return the mode-specific upload instruction |
| `PUT /v1/relay/objects/{object_id}` | raw ciphertext, exact `Content-Length` | `204` | `access-http` only: upload exactly the reserved length |
| `POST /v1/relay/objects/{object_id}/finish` | `RelayObjectFinishRequest` | `RelayObject` | Publish the object only after complete validated upload; in `s3` mode Access completes the provider manifest |
| `GET /v1/relay/objects/{object_id}` | no body | ciphertext stream (`access-http`) or `RelayObjectDownloadPlan` (`s3`) | Fetch the complete object |
| `POST /v1/relay/objects/{object_id}/verify` | no body | `204` | Host-only provider-backed existence and exact-length check; never returns a download plan |
| `DELETE /v1/relay/objects/{object_id}` | no body | `RelayObjectDeleteResult` | Bounded cancel and release |

Every request carries the relay epoch. `POST`/`finish` carry it in the JSON
body; `PUT`/`GET`/`DELETE`/`verify` require `WhaleRein-Relay-Epoch: 6`. A missing or
different value is `protocol_version_incompatible`; epoch-5 and older requests
are rejected before any dispatch.

Authentication is one of:

- **Host authority.** The Host uses the Ed25519 signing key registered on its
  authenticated `HostReady`. `POST`/`finish` carry `signed_at_unix_ms` and
  `signature` in the body. `PUT`, `GET` and `DELETE` carry
  `WhaleRein-Host-Signed-At-Unix-Ms` and `WhaleRein-Host-Signature`
  (base64url). The signed text forms are fixed:

  ```text
  whalerein/v1/host-auth|relay|reserve|{relay_version}|{host_id}|{device_id}|{session_id}|{channel_id}|{purpose}|{part_id}|{ciphertext_bytes}|{hex(sha256)}|{expires_at_unix_ms}|{signed_at_unix_ms}
  whalerein/v1/host-auth|relay|upload|{relay_version}|{object_id}|{ciphertext_bytes}|{hex(sha256)}|{signed_at_unix_ms}
  whalerein/v1/host-auth|relay|finish|{relay_version}|{object_id}|{ciphertext_bytes}|{hex(sha256)}|{signed_at_unix_ms}
  whalerein/v1/host-auth|relay|object|{relay_version}|{object_id}|{signed_at_unix_ms}
  ```

  `hex(sha256)` is 64 lowercase hexadecimal characters. Every component is
  `|`-free by the identifier rules. The signature time window matches pairing:
  two minutes in the past through one minute in the future.

- **Device token.** A Device sends its transport bearer. Access derives the
  Device principal and requires an active grant plus the bound session,
  channel, purpose and part scope. A Device cannot use the directory to read
  another Device's object.

The checked purposes are `REQUEST` (complete query/command body), `RESULT`
(complete result body), `EVENT` (complete control event payload),
`ATTACHMENT_PART` (one complete attachment object ciphertext) and `HISTORY_PAGE` (one
complete history page). A fetch for a different purpose is denied.

### Deployment backend

The Access deployment selects exactly one backend at startup:
`access-http` or `s3`. The choice is not carried on the wire and cannot be
selected per request. A reservation is bound to the selected backend and keeps
that binding across retry and restart. A transfer failure never retries through
the other backend.

- **`access-http`.** `RelayObjectReservation.upload_path` is set and
  `upload_parts` is empty. The caller PUTs the whole ciphertext to the owning
  Access node and finishes with `completed_parts` empty. `GET` returns the
  ciphertext stream in that one authorized request; there is no separate grant
  or redirect hop.
- **`s3`.** `upload_path` is empty. `RelayObjectReservation.upload_parts`
  carries one signed URL per declared part with the headers that must be sent
  verbatim, including `Content-MD5`, and `upload_id` names the provider attempt.
  `part_intents` in the reserve request must be ordered `1..N`, sum exactly to
  `ciphertext_bytes`, and each declared `md5` is the 16-byte part digest. The
  caller uploads parts directly to the provider with no WhaleRein credential,
  collects each `ETag`, and calls `finish` with ascending `completed_parts`.
  Access alone validates the frozen manifest and calls Complete; the caller
  cannot complete, abort or sign another object. `GET` returns a proto3 JSON
  `RelayObjectDownloadPlan` with `Content-Type: application/json`; the caller
  reads the signed URL directly and verifies the whole ciphertext. Access body
  streams and Nginx are bypassed for ordinary S3 transfers.

A non-empty `part_intents` in an `access-http` deployment, `completed_parts` in
`access-http`, or a `PUT`/plan shape that does not match the configured
deployment fails with `409 conflict` and `reason=backend_mismatch`. A part
manifest that does not match the frozen declaration fails with
`reason=contract_mismatch`. Both are transport errors; business callers see a
typed failure and never a backend selector.

The reservation binds the object to `host_id`, `device_id`, `session_id`,
`channel_id`, `purpose`, `part_id`, `ciphertext_bytes`, `sha256`, the fixed
`expires_at_unix_ms`, `owner_node_id`, the original `grant_generation` and
`revocation_generation`, and a single reserved upload. Every reservation records
`enrollment_generation = 14` from the admission grant, including attachment and
event objects. A durable command result carries `request_id = 13` to bind its
command but leaves `connection_ref = 15` empty; a Host is allowed to echo
`connection_ref` when staging a durable command result, but Access ignores the
echo because the command row is authoritative. A query-scoped result carries
both `request_id` and `connection_ref`, binding it to the original admitted
waiter and connection instance. Attachment and event objects leave both empty.
`sha256` and `ciphertext_bytes` describe the ciphertext, never plaintext.
`finish` requires the uploaded bytes (or the provider manifest) to equal the
reserved length and digest; in `s3` mode Access re-HEADs the completed object
and requires its exact length. On every ciphertext release Access rechecks the
active grant, both stored revisions and the exact
scope. A re-grant or revocation leaves an old reference fenced; an independently
authorized new read can create a new object. No release decision is cached.

The wrong-owner path answers `409 conflict` with `ErrorCode.conflict`,
`ErrorResponse.reason = "wrong_owner_path"`, and a `WhaleRein-Owner-Node`
header naming the authoritative owner. It is distinct from `404 not_found`
(no such object on the owner) and `410 expired` (object lifetime ended).
Terminal relay errors use existing codes only:

| Condition | Status | `ErrorCode` |
|---|---|---|
| Malformed scope, length or epoch | `400` | `invalid_argument` / `protocol_version_incompatible` |
| Missing or bad Host signature or Device token | `401` | `unauthorized` |
| Foreign scope, revoked grant or revision mismatch | `403` | `forbidden` |
| Object absent for this authorized scope | `404` | `not_found` |
| Wrong owner path, incomplete upload or digest mismatch | `409` | `conflict` / `payload_digest_mismatch` |
| Backend-specific instruction used in the other deployment | `409` | `conflict` (`reason=backend_mismatch`) |
| Part manifest does not match the frozen declaration | `409` | `conflict` (`reason=contract_mismatch`) |
| Fixed expiry reached | `410` | `expired` |
| Object above the per-body or part bound | `413` | `payload_too_large` |
| Node, Host or active-upload quota refused this attempt | `429` | `rate_limited` (`reason=quota_exceeded`) |
| Filesystem headroom reserve refused | `503` | `unavailable` (`reason=storage_pressure`) |
| Selected storage backend unavailable | `503` | `unavailable` (`reason=provider_unavailable`) |
| Provider completion outcome is pending verification | `503` | `unavailable` (`reason=verification_pending`) |

`PUT` requires `Content-Length`; a missing, shorter or longer body is rejected
without reading past the reserved bound. In `access-http`, `GET` returns the
exact ciphertext with `Content-Length`, `Digest: sha-256=...` and
`WhaleRein-Object-Expires-At-Unix-Ms`; a partial or truncated stream is never a
complete object. In `s3`, `GET` returns the download plan with the same expiry
header; the plan's URL lifetime is capped by the object deadline, and an issued
URL may remain usable for encrypted bytes until it expires. Receivers still
reject revoked or late results after verifying the seal. `DELETE` is bounded and idempotent for the same authorized
scope. Body budgets stay aligned with `TransportBudget`:

```text
reserve/finish JSON body  <= envelope_bytes
upload/resolved ciphertext <= envelope_bytes and <= reserved bytes
active uploads             <= bulk_concurrency
one upload/fetch           <= transfer_timeout_ms
```

A Device renews the non-terminal request claim by publishing an empty frame to
`host/{host}/device/{device}/heartbeat` with `correlation` equal to the request
id; Access replies with an empty `heartbeat-ack` on
`host/{host}/device/{device}/heartbeat-ack`. It carries no command body and
cannot change a terminal result. A silent claim lease is bounded at 10 seconds;
expiry stops local forwarding and polling, while the Host's hard request
deadline (`request.expires_at_unix_ms`) is the only cancel path. Access neither
publishes a cancel notice nor tracks delivery state.

HTTP errors use `ErrorResponse` JSON with a stable `ErrorCode` value. Success
bodies are the messages above. The durable command lane is WebSocket-only:
`command`/`read`/`heartbeat` are device-origin channels, and
`receipt`/`state`/`heartbeat-ack` are server-origin channels that no client may
publish to.

`ErrorResponse.reason` carries a stable authority reason for a denied
long-lived observation. A non-empty reason is terminal: a client must not
reconnect, and must surface it instead of retrying. The one exception is
`quota_exhausted`, which is terminal only until the response's `resetAt`
instant. The values are protocol constants, never free text:

| Reason | Meaning |
| --- | --- |
| `session_revoked` | The Cloud App session was revoked or expired. |
| `grant_revoked` | This Device's grant for the Host was revoked. |
| `host_removed` | The Host enrollment no longer exists. |
| `host_disabled` | The Host enrollment was disabled. |
| `authority_unavailable` | Authority could not be proven; the observation is closed rather than extended on stale state. |
| `quota_exhausted` | The workspace's monthly `relay` traffic is used up. `meter` and `resetAt` (RFC 3339) accompany the reason; the client keeps its pairing and retries after the reset, not immediately. |

A Host-authored terminal close uses `EventPayload.watch_closed` with
`{watch_id, session, reason}`. The reason is stable (`session_deleted`,
`session_expired`, `unauthorized`). The client treats it exactly like an Access
authority reason: terminal, no reconnect. The Host also writes the close to the
device outbox so a disconnected client receives it on reconnect; a stale
`watch_id` is ignored by a later observation.

`GET /v1/hosts/{host_id}/authority` is the authoritative authority check for a
live observation. A live grant, session and enrollment answer `204`; an ended
authority answers the documented `403`/`503` with `reason`. It remains part of
the public surface and is still called by Core. It does not renew a watch lease
and does not extend observation ownership; `CheckVersions` is likewise
read-only. The encrypted observation stream is end-to-end between Host and
Device, so Access cannot author a close frame in it; this check is the
authoritative lifetime signal.

## CLI exit codes

```text
0  success
1  internal / unexpected
2  invalid usage or invalid input
3  not found
4  unauthorized or revoked
5  host offline or unavailable
6  host rejected the request/command
7  timeout or unknown result
8  conflict: busy, digest mismatch, approval version/digest/state conflict
9  unsupported capability or incompatible protocol version
```

Every `ErrorCode` and every client action is listed in
`proto/v1/error_codes.json`; this table is the golden source for the CLI, Core
and Host mappings and must stay identical to it.

| `ErrorCode` | Exit | Client action | Meaning |
|---|---|---|---|
| `error_code_unspecified` | 1 | `none` | No error code was supplied. |
| `invalid_argument` | 2 | `fix_input` | The request is malformed or violates a wire constraint. |
| `unauthorized` | 4 | `reauth` | The caller is not authenticated; refresh pairing or credentials. |
| `forbidden` | 4 | `reauth` | The caller is authenticated but not authorized. |
| `not_found` | 3 | `refresh` | The named request, session, or object does not exist. |
| `conflict` | 8 | `refresh` | The request conflicts with current state; re-read state before retrying. |
| `expired` | 7 | `retry` | The request expired before it completed; submit a new request. |
| `unsupported_capability` | 9 | `upgrade` | The peer does not support the required capability. |
| `protocol_version_incompatible` | 9 | `upgrade` | The peers cannot agree on one protocol version; upgrade the named side. |
| `payload_digest_mismatch` | 8 | `refresh` | The same command id carried a different payload; use a new command. |
| `approval_expired` | 8 | `refresh` | The approval expired; request a fresh approval list. |
| `approval_version_mismatch` | 8 | `refresh` | The approval version or reviewed-facts digest does not match the visible request; request a fresh approval list. |
| `approval_already_resolved` | 8 | `refresh` | The approval was resolved elsewhere; refresh the list. |
| `approval_unavailable` | 8 | `retry` | The approval cannot be resolved right now; retry later. |
| `snapshot_required` | 8 | `resync` | The cursor can no longer continue; resynchronize from a snapshot. |
| `revocations_pending` | 8 | `retry` | The Host has not replayed pending revocations yet. |
| `rate_limited` | 8 | `retry` | A rate or concurrency limit was reached. |
| `internal` | 1 | `retry` | An unexpected local failure occurred; retry once, then collect diagnostics. |
| `unavailable` | 5 | `retry` | The service is temporarily unreachable; retry with backoff. |
| `payload_too_large` | 5 | `fix_input` | The logical message exceeds the transfer budget. |
| `pairing_fenced` | 8 | `restart_pairing` | The unfinished pairing intent can no longer commit. |
| `pairing_committed_unavailable` | 8 | `restart_pairing` | The FINISH committed but its grant is gone; pair again. |
| `pairing_committed_unconfirmed` | 8 | `review_pairing` | The FINISH committed but Host confirmation is unavailable. |
| `route_stale` | 8 | `refresh` | The serving route is closed or superseded; refresh the directory and retry on the current node. |
| `policy_denied` | 4 | `reauth` | Current managed policy denies this exact scope; do not retry on another node. |
| `node_unavailable` | 5 | `retry` | The authenticated node is not accepting placements or has no current Host authority. |
| `selection_required` | 2 | `fix_input` | Several eligible source instances exist and the request did not name one. |
| `instance_unavailable` | 8 | `resync` | The named source instance is unknown, unchecked, offline or stale. |
| `approval_rejected` | 4 | `restart_pairing` | The local Host owner rejected this standalone pairing request. |
| `quota_exhausted` | 8 | `retry` | The workspace relay quota is used up. The pairing and grants are intact; retry after the meter resets. |
| `channel_replaced` | 8 | `retry` | The Host replaced the channel that owned the observation. |

`upgrade` is terminal for the current attempt: a client must surface an upgrade
prompt (or upgrade the peer) and must never map it to `unavailable`, which is
retryable. Pairing actions listed above are distinct: `restart_pairing` starts a
new confirmed invitation, `review_pairing` retains the pending FINISH until the
user reviews the evidence.

`channel_replaced` (exit 8 if recovery fails) identifies an observation whose
Host channel was replaced. Read-only waits may establish a fresh channel and
retry within their original deadline; source unavailability, device revocation,
explicit cancellation and request expiry retain their own error semantics.

Legacy Hosts that predate `channel_replaced` report the same pre-dispatch
condition as `rejected`/`unauthorized` with the detail text
`channel is not installed`. Access matches that exact detail for compatibility
and treats it as the same deferred channel failure (retry, never terminal),
while newer Hosts use the structured `channel_replaced` code.

Source failures from an authenticated wait or passive state read are carried
inside the encrypted response. They retain their source error code and do not
by themselves revoke the device or authorize a channel-replacement retry. If
the response cannot be authenticated, the Host reports unavailability instead.

`--json` emits a stable object with at least `schema: "whalerein/v1"`, the
command name, and either `data` or `error: {code, message}`. Explicit conversation
output shows normalized visible content to its requesting user. Diagnostics and
error output never include message bodies, tool arguments, private keys or pairing
tokens. There is no normal raw-native JSON output mode.

## Typed conversations, watches and synchronization

SessionKey is the Host/session pair. EventPayload contains a watch-scoped
SessionUpdate: a HistoryBatch, LiveFrame, SessionState, HistoryReset or an
independent QuestionDescriptor; it may instead carry `watch_closed` or an
optional best-effort `HostCatalogChanged` (`version`) that asks the client to
reconcile its session list when the version advances. A Host sends
`catalog_changed` only on encrypted channels whose
`ChannelHello.catalog_changed_events` is true; an absent or false value means
the client does not accept that event and preserves older clients that require
a watch-scoped payload. There are no native type strings, data_json payloads or
public integer event sequences.

Transport compatibility: the current Host encoding carries a `catalog_changed`
Control `EventEnvelope` with the explicit additive marker
`EventEnvelope.catalog_changed=true` and no watch-scoped payload. Clients route
`DeliveryClass::Control` plus that marker to the catalog broadcast rather than
the ordinary fan-out path; they must not inspect `trace_id` for routing. The
`HostCatalogChanged` payload inside the ciphertext still carries the `version`.
`trace_id` is diagnostic correlation only (see Identifiers). Hosts retain the
stable diagnostic value `trace_id="catalog"` on Host-authored `catalog_changed`
events so pre-marker clients that still special-case it continue to receive
catalog invalidations; an old client ignores the unknown additive field. A
pre-marker Host omits the marker: a current client tolerates the absence and
treats the event as ordinary Control, not catalog changed, and never falls back
to `trace_id`. `ChannelHello.catalog_changed_events` still gates whether a Host
sends catalog events at all; a client that advertises it must understand the
marker and tolerate its absence. No `trace_id` value is reserved for routing;
`catalog` on Host catalog events is a stable diagnostic value only. Like
`trace_id`, the marker sits outside the ciphertext seal and grants no authority:
Access relays it opaquely, Core uses it only for classification, and the
catalog broadcast carries the `version` from the authenticated, decrypted
`HostCatalogChanged` payload. A marked event whose sealed payload is not
`catalog_changed` is dropped.

`WatchSession.interests` is required and selects conversation, questions or
both. An absent or empty selection is `invalid_argument`; there is no implicit
conversation default. A questions-only observation may omit `SessionState` and
must not read history. A conversation observation keeps its existing history,
live Attempt, runtime and Approval behavior. Questions readiness is independent:
a failed or unsupported Questions facet never ends a supported conversation.

`QuestionDescriptor` is `unsupported`, `unavailable` with a stable code, or
`available` with a `QuestionStamp`. An available descriptor with an empty epoch
or revision zero is invalid. A descriptor is not an answer guard and never
authorizes a native submission. Unchanged normalized inventory keeps the same
stamp; token output, runtime updates and repeated reads do not advance it.

Question pages carry the stamp of the complete inventory they were derived from
and certify completion only on the final page of that same inventory. A client
stage must reject a page with another stamp, a different epoch, a duplicate, or
a non-progressing continuation and restart from the first page against the
current descriptor. Only a complete same-stamp collection establishes Current,
including the genuinely empty collection. Mixed or partial pages are never
presented as complete. The authenticated mutable list cursor remains a
continuation cursor for explicit listing, not a future-event cursor.

### Committed content, reasoning and notices

`ConversationMessage` is committed content with stable identity, authorship and
ordered `ContentBlock` values. A block carries exactly one typed variant:
`text`, `reasoning`, `tool_activity`, `notice` or `attachment`. `ContentBlock`
reserves retired tags 3 and 4 together with the names `tool_call` and
`tool_result`; `tool_activity` uses tag 8. An old peer therefore skips an
unknown field instead of silently decoding the retired message type.
Reasoning is displayable content ordered beside answers; a reasoning-disabled
model emits no
synthetic reasoning block. `MessageRole` distinguishes genuine `USER` input,
`ASSISTANT`, `TOOL`, `NOTICE`, recognized `MESSAGE_ROLE_CONTEXT` and
`MESSAGE_ROLE_UNKNOWN`/missing authorship. A context or unknown message projects
only a `NOTICE_CATEGORY_CONTEXT` or `NOTICE_CATEGORY_OMISSION` notice and never a
user body. Private prompts, provider replay state, raw tool arguments and
unmapped payload bodies never appear in a normalized block.

`SourceCapabilities` independently declares `live_reasoning`, `tool_activity`,
`conversation_notices`, `attachments`, `history_page`, `history_exact` and
`send_followup`; an absent field means that feature is unsupported and must be
reported explicitly rather than simulated. Reasoning still follows the existing
conversation read authorization; a display preference never changes authority.

`NoticeContent` carries a typed `NoticeCategory` and known `NoticeState`, with an
optional Source-approved `summary`. Categories cover retry
(`SCHEDULED`/`STARTED`/`CANCELLED`), max output (`REACHED`), compaction
(`STARTED`/`COMPLETED`/`FAILED`), slash commands (`STARTED`/`COMPLETED`/`FAILED`),
recognized context and omission. Its Source position is its ordered block
position in the Message (or live block sequence); state is present only when the
Source established it. A missing predecessor or summary leaves a truthful
partial view. Raw command arguments and compaction input are never carried.

`ToolActivity` is one session-scoped `call_id` activity. It carries only
evidenced `ToolStage` values in ascending order (`PREPARATION`, `EXECUTION`,
`PROGRESS`, `SETTLEMENT`), an optional display-safe `summary`/`progress`, an
ordered `ToolResultPart` list, a `ToolOutcome`, and an optional stable failure
code. Result parts may carry text or an attachment occurrence reference, never
bytes. A prep/dispatch/result sequence for the same `call_id` describes one
activity: Core merges repeated occurrences by `(SessionKey, call_id)` across
live output, history and combined pages with no native correlation. A committed
result takes precedence over delayed progress or dispatch; abandoning an
Attempt clears only its unexecuted preparation.

### Live frames

LiveFrame carries an epoch, Attempt ID, block ID and inclusive normalized sequence
interval. Start/end are separate typed payloads. `delta` is a `LiveBlockDelta`
that appends one block; `reset` is a `LiveBlockReset` that replaces that same
provisional block. Both carry a checked `BlockKind`, and only `BLOCK_KIND_TEXT` or
`BLOCK_KIND_REASONING` is valid for live output. A reader never merges reasoning
into an answer block or the reverse. Adjacent deltas can coalesce for 20 ms /
8 KiB without crossing Attempt, block, kind or order boundaries. Preview loss
marks an incomplete overlay; it never advances the committed cursor. The final
Message links to its origin Attempt and supersedes provisional content.

### Independent history reads

`HistoryRead` selects exactly one mode:

- `page` is a latest-first bounded selection. An empty `page.before_cursor`
  starts at the most recent authorized committed message at the fixed cut and
  later pages step toward older history.
- `exact` is one `CommittedMessageRef` resolved with the same scope, content and
  resource policy as paged history.
- `after_cursor` is forward traversal for synchronization. It is mutually
  exclusive with `page`, `exact` and `continuation`.
- `continuation` resumes a Core-owned traversal. It binds the validated scope,
  projection, fixed cut, next position and read source; a caller never parses it.

An empty selection is a forward read from the origin. `source` selects online or
local cache history; cache reads use the same selection semantics and never
reach a Host. `HistoryPage` returns `continuation` (empty when no next page
exists at the cut), `projection_id` and the concrete `source`. Messages within a
page are in Source order even when pages step backward. A wrong-scope, expired,
projection-mismatched or non-progressing continuation fails with
`snapshot_required`; an individually oversized canonical message fails with
`payload_too_large` before the cursor or receipt advances. A paged
`HistoryPage` MUST contain at most the requested `HistoryRead.max_messages`; an
over-bound page is failed explicitly with `payload_too_large` and is never
silently truncated, so a client treats the failure as terminal. Cursor tokens
belong to their Source, session, projection and view; clients compare
continuity, not numeric/lexical order. Batches may advance across filtered
records without a visible Message. Snapshot pages stage until the final complete
page and never
silently replace a complete cache with a truncated view. Repeated batch IDs with
conflicting canonical content are rejected. Message origin is transient
correlation metadata, not a second authority.

A public page read owns its HTTPS request budget, has no watch lease or WebSocket
subscription and does not write the synchronized cache. A cached read uses the
eligible local cache and takes a fixed local cut; replacement or eviction
invalidates its continuation explicitly. `HistoryBatch.projection_id` and
`SessionState.projection_id` bind cursor, receipt and live namespaces to the same
content projection.

Core subscribes over WebSocket before WatchSession and baseline synchronization. Watch IDs
are channel-scoped and bound to the authenticated WebSocket connection instance
and observation generation that admitted the channel. There is no lease
renewal and no `RefreshWatches`, `WatchLease` or `WatchStates` operation.

Core issues `CheckVersions{session_id}` on the query lane every five seconds as
one bounded read-only check per actively observed Host, with at most one check
in flight. `CheckVersions` never renews or extends ownership. Host coalesces
overlapping checks for the same session and facet and returns `VersionChecks`
with one `VersionCheck` per active watch: `watch_id`, `revision`, `run_phase`,
`live_epoch`, `history_head`, `projection_id` and the question descriptor,
never `SessionState` or content. Each requester still checks its own
authorization and observation generation before using a shared read. A
conversation-only check does not read the questions facet, and a Questions-only
check does not read the conversation facet.

The marker read is authoritative, so a lost last notification is still
repaired, but the periodic message cannot grow with the transcript. Content
travels only on the event stream and the paged history read. A structural marker
change re-attaches for a fresh baseline; a moved history head repairs the
transcript through paged reads; a newer revision rebuilds state from markers
plus the approvals query. Deterministic refusals (`payload_too_large`,
`invalid_argument`, or an authoritative denial) end the affected observation
with their own code; transient failures leave the affected state stale until
the next check. Unwatch is best effort. Explicit close, ordered disconnect,
snapshot repair or a connection-instance change closes only that connection instance's
observations. Current Core admits one active watch per instance so device
WebSocket connections cannot compete internally.

Approvals and runtime state are current-state projections outside history cursor
arithmetic. `SessionState` is a bounded transition summary (session, epoch,
revision, history head, run phase, projection identity and question descriptor):
pending approvals are content and travel only through the bounded `ApprovalList`
query, so neither a baseline, a state update nor a version check can grow with
the pending approval set. Approval execution always revalidates the native
pending action.
The complete schema and Source invariants are in
[the Harness contract](../../docs/architecture/harness-contract.md).

### Attachment reads

Committed `AttachmentContent` carries a display name, media type, declared size,
availability and an opaque `attachment_ref` occurrence identity scoped to the
session. Bytes never travel in conversation events, history pages or the
encrypted transcript cache. An explicit read uses the existing encrypted
query/result path:

| Query | Result | Purpose |
|---|---|---|
| `OpenAttachment{session, attachment_ref}` | `OpenAttachmentResult{attachment}` | Authorize the exact occurrence and return authoritative metadata plus one encrypted relay object. |

`AttachmentMetadata` returns `SessionKey`, `attachment_ref`, `media_type`, a
display-only `name`, authoritative `size`, the effective `AttachmentPolicy`
(total bytes, chunk bytes, concurrent reads, idle and overall time), the
expires-at timestamp and a required `AttachmentObject`. The object names its
Access `PayloadReference` and carries the 32-byte symmetric key, the 7-byte
fragmented-STREAM nonce (or the legacy 12-byte whole-object nonce), the
plaintext SHA-256 and the plaintext length. The referenced ciphertext is fetched
through the ordinary relay-object path; the reference's `ciphertext_bytes` and
`sha256` describe ciphertext, never plaintext. Transfer-only metadata (a
`transfer_id` without an object) is retired: a peer that emits it is rejected as
a security failure before any byte is read.

A declared `size` of zero means the Host could not report a native byte count
(old history). In that case `AttachmentObject.plaintext_bytes` is the
authoritative total for the progress total, the policy check and the final
length/digest verification. A nonzero `size` must equal `plaintext_bytes`; a
mismatch is `payload_digest_mismatch` before any read.

#### Attachment object STREAM profile v4

The attachment object profile is version 4. Its AEAD is ChaCha20-Poly1305 over
the 7-byte nonce and the STREAM construction:

```text
frame_nonce = nonce7 || uint32_be(counter) || last_flag
```

`counter` counts completed non-final frames and `last_flag` is `0x00` for
`encrypt_next`/`decrypt_next` and `0x01` for the final frame. The associated
data for every frame is one UTF-8 string:

```text
whalerein/attachment/v4|{nonce_hex}|{plaintext_bytes}
```

`nonce_hex` is the lowercase hex of the 7-byte nonce and `plaintext_bytes` is
the decimal effective total (never the ciphertext length).

The relay object is a sequence of frames:

```text
u32_be(ciphertext_len) || ciphertext
```

Every non-final frame carries exactly 1 MiB of plaintext, so its ciphertext is
`1048576 + 16 = 1048592` bytes and the frame is 1048596 bytes on the wire. Only
the final frame may be shorter, including an empty final frame (ciphertext 16
bytes). The decoder rejects a short non-final frame, a frame that overruns the
declared ciphertext, trailing bytes after the final frame, and a plaintext
length or SHA-256 that differs from the metadata. `ciphertext_bytes` is the sum
of all `4 + ciphertext_len` values.

The legacy 12-byte one-shot profile remains decodable for older Hosts and
fixtures, but only through an `AttachmentObject`: its AAD is
`whalerein/attachment/v2|{attachment_ref}|{plaintext_bytes}` and the whole
ciphertext is one ChaCha20-Poly1305 record. It is never selected without an
object.

`proto/v1/testdata/attachment_stream_v4.json` is the shared golden vector,
generated by an independent Python `cryptography` implementation. It pins the
plaintext, key, nonce, AAD, frame lengths and ciphertext SHA-256 for a final
frame and an empty final frame, plus one legacy object, so Host and Core tests
decode the same bytes rather than each other's encoder.

The client authenticates each frame with the AAD above, verifies the effective
plaintext length and SHA-256, and publishes no completed file when either
differs (`payload_digest_mismatch`). A declared size above the effective total
fails with `payload_too_large` before any native byte read; unsupported or
missing native storage is `unsupported_capability` or `not_found`. A missing
object is a security failure, not a fallback to another read path.

A relay read has no application-level close or cancel message: cancelling or
timing out the download drops the authorized HTTP response, which aborts the
body read at the transport. Any staging file is removed on every failure path,
including cancellation and a mid-stream frame, length or digest failure, and a
download never publishes a final name unless the stream ended exactly on its
final frame with the declared plaintext length and SHA-256.

The object is scoped to the authenticated device, Host, session and occurrence.
Substituting any of them fails with a stable scoped error and reaches no native
byte read. The Host-verified occurrence is resolved in hot or cold session
history before the reader opens. Filenames are display suggestions; the client
validates a safe local name, stages data under its own temporary file and only
publishes the final name after a successful save. A failed save preserves
existing data and removes only the download's temporary data.

### Remote filesystem reads and composer completion

`ListDirectory` (380), `SearchWorkspaceFiles` (381) and `CreateDirectory` (382)
are additive encrypted query payloads served directly by the Host. They carry no
durable command receipt: a caller observes an effect through a later
`ListDirectory` read. `ListComposerCommands` (400) resolves the `/` command and
skill catalog of one checked Agent and requires `agent_id`. All four are
advertised through `HostCapabilities` (`remote_fs_browse`, `remote_fs_mkdir`,
`composer_commands`); a client MUST NOT call a family the Host did not
advertise. An unreadable path is a typed failure (`forbidden`,
`not_found`), never an empty success.

The Host echoes the display-safe canonical `home_path` and `parent_path` and
classifies entries as directory, file or image. Entry ordering (directories
first, then files, each case-insensitively sorted), the hidden-entry rule, the
truncated `total_count` and stateless pagination (`ListDirectory.cursor` /
`DirectoryListing.next_cursor`) are Host-owned; a client renders them verbatim. A
recursive workspace search prunes dependency and build directories, never
follows a symlinked directory, and is bounded by result count and visited-entry
budget. The Host never logs a filename, directory path or search query.

### Composer attachments on `SendMessage`

`SendMessage` carries three additive attachment families beside the existing
bounded `images`:

| Field | Meaning |
|---|---|
| `remote_refs` | Host-side path references. The Host re-resolves and verifies each canonical path before forwarding it; a vanished path is `not_found`. |
| `uploaded_files` | Encrypted client-uploaded files. The client seals the plaintext with a fresh symmetric key and nonce, publishes the ciphertext to Access and submits the `AttachmentObject`. The Host downloads by reference, verifies the ciphertext digest, decrypts, then verifies `plaintext_sha256` and `plaintext_bytes` before staging. |
| `inline_files` | Bounded inline plaintext files for deployments without a relay object store. |

The Host stages uploaded and inline files under a session-scoped directory,
forwards them to the Agent, and removes them on session close and on startup
sweep. A referenced file is never served from a client-declared size or digest;
the staged bytes are the authority. A missing Access relay object store is
`unsupported_capability`; exceeding a Host bound is `payload_too_large`. These
fields are advertised by `HostCapabilities.file_attachments`.

### Contract surface snapshot

`proto/v1/compat/surface.json` pins the public contract surface: HTTP routes,
WebSocket channel patterns, protobuf message and enum names, the `ErrorCode`
vocabulary, and the harness type aliases below. A route or type rename must
update the snapshot, WIRE.md and the Harness contract in one reviewed change;
`proto/v1/bindings/rust/tests/compat.rs` fails otherwise.

| Harness contract name | Wire type |
|---|---|
| `Message` | `ConversationMessage` |
| `HistoryBatch` | `HistoryBatch` |
| `LiveFrame` | `LiveFrame` |
| `RuntimeState` | `SessionState` |
| `ApprovalState` | `Approval` (and the `ApprovalState` enum) |
| `HistoryReset` | `HistoryReset` |

The snapshot also records the zero-value policy (`omitted`), so a reader cannot
silently start distinguishing an absent field from its default.

## Approval digest

```text
escape(field) = field with "\" -> "\\" and "|" -> "\|"
digest = SHA-256(
  "whalerein/v2/approval|{escape(approval_id)}|{escape(session_id)}|" +
  "{escape(tool_name)}|{escape(call_id)}|{escape(reason)}|" +
  "{escape(review_action)}|{escape(review_target)}|{escape(review_impact)}|" +
  "{availability}|{version}|{expires_at_unix_ms}"
)
availability = complete | incomplete | unavailable
```

Every string field is escaped before joining, so content that contains `|` or
`\` cannot shift a field boundary. `value` changes when a bounded review fact
changes, so a caller that reviewed one target cannot resolve a call whose target
now differs. Both Core (`core::security::approval_digest`) and the Host
connector (`approvalDigest`) must match the vectors in
`proto/v1/approval_digest_vectors.json`; the Rust and Node unit tests read the
same file.

The Host projects `review_action`, `review_target`, `review_impact` and
`review_availability` from the live native approval only. The values are
bounded, credential-masked and never contain the raw argument map. The review
fields are advisory display data, not an authorization gate. The Host admits an
explicit remote `approve` even when the review is `incomplete`/`unavailable`,
because the pinned DSH exposes no argument map before the approval waterfall;
clients show the limitation and send the version/digest guard with
`ResolveApproval`, and never infer unavailable context from a tool name, reason
or free text. `reject` and local review remain available.

The digest and version live only inside encrypted commands and events. The
client sends them back with `ResolveApproval`; Core submits the decision
directly without re-reading the approval first. The Host Hub checks approval
existence, Agent eligibility and expiry, then compares the expected version and
the public digest with the recorded approval before admitting the decision. A
version or digest guard mismatch returns `approval_version_mismatch`; an
expired, already-resolved or unavailable approval returns `approval_expired`,
`approval_already_resolved` or `approval_unavailable`. These refusals reach
neither the adapter nor DSH. After admission the adapter re-checks its private
native guard and the plugin resolves the native answerer exactly once; a race
there fails without a second native effect. Core classifies a Host
`payload_digest_mismatch` response to `ResolveApproval` as
`ApprovalDigestMismatch`.

## Logical WebSocket transport

One coordinated relay epoch (`relay_version=6`) replaces the retired epoch-4 relay and transport v2. On the
control class a complete application message travels in exactly one WebSocket
binary frame. Each hop picks the representation for its own outgoing frame:

- **inline** — the serialized outer envelope carries the complete opaque body
  (`HostRequest.body`, `HostResult.result_body`, or `EventEnvelope.ciphertext`);
- **reference** — the same envelope carries an opaque `PayloadReference` to the
  exact ciphertext stored on its owning Access node. An `EventEnvelope` keeps
  its `nonce` in either representation; only the ciphertext moves. The reader
  fetches the complete ciphertext over the HTTPS directory, verifies length and
  SHA-256, and then applies the same AEAD and business validation as for an
  inline packet.

Only routing, expiry and size metadata travel outside the seal. Application
message identity, AEAD keys, channel binding and authoritative ordering do not
change with the representation. A business handler receives one resolved
complete body.

```text
HostRequest      body                    | body_reference
HostResult      result_body              | result_reference
EventEnvelope    nonce + ciphertext      | nonce + payload_reference
```

### WsFrame envelope

Every WebSocket message on `/v1/ws` (subprotocol `whalerein.v1`) is one
serialized `whalerein.v1.WsFrame` in a binary message. The listener requires the
subprotocol and the `Authorization: Bearer <permit>` header at the handshake.
The contract is binary-only: a text message is refused with close code `1003`
(Unsupported Data). One frame is at most `MaxFrameSize` (1 MiB) or the lower
configured `ws.max_frame`, and an oversize binary message closes the connection
with `1009`.

| `WsFrame` field | Meaning |
|---|---|
| `type` | `WsFrameType`: `1 SUBSCRIBE`, `2 UNSUBSCRIBE`, `3 PUBLISH`, `4 DELIVER`, `5 ACK`, `8 REAUTH`. `0 UNSPECIFIED` and every other value are protocol errors. |
| `flags` | Bit `0x1` is `FLAG_RELIABLE`. Every other bit is a protocol error; a frame with an unknown flag is rejected rather than ignored. |
| `message_id` | Publisher-assigned delivery identity, unique and increasing within one connection. `0` means absent. An ACK echoes the id it acknowledges. |
| `deadline_unix_ms` | Absolute application deadline. `0` means no deadline; a nonzero value is not the Unix epoch. The receiver drops an expired frame instead of sending it. |
| `error_code` | Status carried by an ACK, or by a server-authored DELIVER on the `receipt`, `state` and `heartbeat-ack` channels. Zero means success. See the vocabularies below. |
| `channel` | One canonical channel from the Channels table. It is never a wildcard or a pattern. |
| `correlation` | UTF-8 request id. Command-lane `read` and `heartbeat` carry the request id here with an empty body; query and reply frames carry the admitted request id. |
| `body` | One complete serialized protobuf message, opaque to the transport, or empty for the server-only status lanes. |
| `reason` | Optional `ErrorCode` explaining a retryable status on the `receipt`, `state` and `heartbeat-ack` channels. Zero means none. A workspace quota block is `error_code` `503` with `reason` `quota_exhausted`. Readers that do not know the field ignore it and treat `503` as retryable. |
| `retry_after_ms` | Optional server hint in milliseconds before a retryable status can succeed, taken from the quota meter reset. Zero means unknown; the client keeps its normal backoff. |

| Type | Direction | Body | Purpose |
|---|---|---|---|
| `SUBSCRIBE` | client to Access | empty | Subscribe to one exact channel; ACK `0`, `1` or `2`. |
| `UNSUBSCRIBE` | client to Access | empty | Remove one subscription; always ACK `0`. |
| `PUBLISH` | client to Access | complete message | Publish on one authorized channel; ACK the admission status. Presence is server-published only and is refused with ACK `1`. |
| `DELIVER` | Access to client | complete message or empty | One routed message. Server-to-client only; a client DELIVER is a protocol error. |
| `ACK` | client to Access, Access to client | empty | Acknowledge one delivery, or answer one client request, by `message_id`. |
| `REAUTH` | Device to Access | fresh permit | Replace the permit deadline for the same authenticated device and session; a mismatched or expired permit closes `4402`. |

Frame direction is part of the contract: a client-sent `DELIVER` is a protocol
error (`1002`). The reverse case is lenient by design: a Host that receives
`SUBSCRIBE`, `UNSUBSCRIBE` or `REAUTH` silently ignores it — an explicitly
permitted no-op, neither a protocol error nor a connection close — because those
types are client-originated and a conforming relay never sends them to a Host.

`FLAG_RELIABLE = 0x1` marks an ordered delivery that the receiver acknowledges.
Access assigns a fresh nonzero `message_id`, keeps bounded accounting for the
unacknowledged entry and clears it on ACK, deadline or close. The bit never
promises retransmission: Access retains no payload copy, so a reliable DELIVER
is delivered zero or one time (at most once). `SUBSCRIBE`, `UNSUBSCRIBE` and
`PUBLISH` may carry the same bit, but for those client-to-Access types the ACK
path is selected by `message_id`, not by the flag: Access acknowledges a frame
when `message_id` is nonzero, independent of `FLAG_RELIABLE`, and that ACK
echoes the id and reports admission rather than end-to-end delivery. The Host
therefore publishes its reliable control frames with a fresh nonzero
`message_id` and with `FLAG_RELIABLE` clear; Access ACKs on `message_id` alone.
A Host publish with `message_id` zero is best effort and is used for `/live`
previews.

An ACK frame uses this `error_code` vocabulary:

| Code | Name | Meaning |
|---|---|---|
| `0` | success | The subscription, publish or delivery was accepted. |
| `1` | forbidden | The principal may not use that channel or direction. The connection stays open; this is not a revocation. |
| `2` | too many subscriptions | The connection already holds the maximum subscription set. |

Server-authored DELIVER frames on `receipt`, `state` and `heartbeat-ack` carry
a different `error_code` vocabulary: `0` success, `403` forbidden, `404` not
found or not owned by this device, `409` conflict or expired, and `503`
temporarily unavailable and retryable. `403` means the principal lost its
authority and nothing else; a workspace quota block is `503` with
`reason=quota_exhausted` and a `retry_after_ms` hint, so it never looks like a
revocation. A client must not automatically retry a quota-blocked command
submission, and backs off reads and heartbeats by `retry_after_ms`. These codes are application replies, not
ACK statuses; a client must not read ACK code `1` as "unauthorized" or a
`403` reply as a transport-level rejection.

Access closes the connection with an RFC 6455 close frame in the application
range. A peer that reconnects after a transient code presents a fresh permit;
`4403` is terminal until the device is paired again.

| Close code | Meaning | Client action |
|---|---|---|
| `4400` | Non-quota policy violation by the connection principal that the socket cannot continue after (for example a request its authority forbids outright). This build reserves the code; quota blocks and a blocked-principal REAUTH use `4410`. | Correct the request before reconnecting. |
| `4401` | Permit expired without a valid in-band REAUTH, or the peer tried to REAUTH without a Device permit. | Reconnect with a fresh permit. |
| `4402` | REAUTH failed: the permit was invalid, expired, or belonged to another device or session. | Reconnect with a fresh permit for the same session. |
| `4403` | The device session or Host grant was revoked. | Stop; re-pair or obtain a new grant. Core treats this as terminal. |
| `4404`–`4407` | Reserved; never emitted by this build. | Treat as a generic server disconnect. |
| `4408` | Slow consumer: the outbound queue or unacknowledged budget is exhausted. | Reconnect with backoff and reduce in-flight work. |
| `4409` | Idle timeout: the peer stopped answering keepalive pings. | Reconnect; this is not a permit or revocation failure. |
| `4410` | Workspace quota block: the relay meter is exhausted until its reset. Covers enforcer kicks and a valid REAUTH from a blocked principal. The pairing and grants remain valid. | Reconnect with backoff and retry after the quota reset; do not re-pair. |

Standard WebSocket codes also apply: `1002` for an unknown frame type, unknown
flag bit or client-sent DELIVER, `1003` for a non-binary (text) message, `1009`
for an oversize frame, `1011` when the authority store is unavailable, and
`1013` when a revocation or enforcement action advanced the revocation epoch
between handshake authentication and registration (retryable; the connection
was never subscribed). A handshake without a valid permit is
refused with HTTP `401` before the upgrade, so no close code is sent. A handshake
from a principal blocked by a workspace quota block is refused with HTTP `429`
before the upgrade; the client keeps its pairing and grants and retries with
backoff.

### Per-hop frame fit

`TransportBudget.packet_bytes` is the largest complete encoded WebSocket binary
frame a receiver accepts. The full frame counts, not just ciphertext:

```text
frame_bytes = len(serialized WsFrame)
```

Every frame is one serialized `whalerein.v1.WsFrame`, so `frame_bytes` is the
protobuf encoding of that envelope: its scalar fields (`type`, `flags`,
`message_id`, `deadline_unix_ms`, `error_code`, `reason`, `retry_after_ms`), the
`channel` and `correlation` strings and the `body` bytes, each with the field tag
and length prefix protobuf emits. `body` is the serialized outer envelope, which
already contains every protocol field, the reference or inline body, nonce, and
the 16-byte ChaCha20-Poly1305 tag. A sender sizes the frame with the actual
channel and correlation it will use, and never estimates from ciphertext length
alone. Packaged profiles carry a local `packet_overhead_bytes` planning reserve
for that framing, but it is not a wire field: the encoded frame is
authoritative.

The receiver budget and the frame-fit rule below apply identically to reliable
and best-effort channels; a best-effort frame simply has no acknowledgement.

For one hop:

```text
limit = min(local MaxFrame,
            receiver ReceiveAdvertisement.budget.packet_bytes)
```

The sender then applies exact semantics:

| Complete encoded frame | Action |
|---|---|
| `< limit` (below) | Send one inline frame. |
| `== limit` (at) | Send one inline frame; the boundary is inclusive. |
| `> limit` with a ready object | Send one reference frame only. |
| `> limit` and the reference frame also `> limit` | Send nothing; use a route with a larger limit or fail explicitly before sending. |

A reference is never published before its complete ciphertext is readable.
`envelope_bytes` is checked separately on the complete serialized message; a
message above it fails with `payload_too_large` and no partial representation is
sent. The relay never truncates, fragments, reassembles or retries at the
application packet layer. A receiver with a smaller limit than the minimum
reference envelope makes that route ineligible instead of receiving a broken
packet.

### Per-hop rewrite

Access is a ciphertext relay. It can receive an inline envelope and publish a
reference for the next hop, or reuse a reference:

1. keep the same message identity (`request_id` + `command_id` +
   `payload_digest`, or the event channel and creation identity);
2. store the exact received ciphertext if no readable object exists, under the
   matching `PayloadPurpose`, owner, scope and fixed expiry;
3. publish a `PayloadReference` only after length, digest and publication
   complete.

The reverse rewrite is also allowed when the complete ciphertext is readable
and the inline packet fits. Access never inspects, re-encrypts or reorders the
body, and the Host always dispatches the same complete message once.

### Ordered control delivery

The control class is ordered and acknowledged at most once. Every delivered
frame carries `FLAG_RELIABLE` and a unique per-connection `message_id`; the
receiver ACKs it, and Access clears the matching pending entry. Reliability here
means the sender observes the ACK and keeps bounded backpressure accounting, not
that the transport retransmits: Access retains no payload copy after the write,
and a frame lost in flight or discarded when the connection closes is delivered
zero times, never twice. `message_id` is unique within one connection, so a
duplicate id can only come from a buggy peer.

At-most-once is sufficient because the application identity is durable. A
reconnecting sender re-submits under the same `request_id` and
`command_id`/digest, the same event sequence or the same query correlation and
deadline. Receivers deduplicate by that application identity and never by the
transport `message_id`. The command lane additionally persists admission before
the `receipt` reply, so a missing receipt is retried as the same submission
rather than as a new command.

Each connection has a bounded outbound queue (256 frames and 8 MiB) and a bounded
unacknowledged budget (1024 deliveries and 8 MiB). Queue or pending exhaustion
closes with `4408`; an unacknowledged entry is dropped when its deadline elapses
or the connection closes. A blocked bulk HTTPS transfer cannot stall an
eligible small frame, and a slow consumer cannot pin memory without bound.

The Host client side of the same link is deliberately asymmetric: it uses a
512-frame control outbound queue (previews use the separate live lane described
below) and the same 8 MiB unacknowledged-payload budget, but it caps that budget
by bytes only (Access additionally caps unacknowledged deliveries at 1024).
Host queue or budget exhaustion is not a wire close code:
the Host records the link as degraded and reconnects. Overflow of an
authoritative control frame forces the reconnect so clients resynchronize from
their watch baseline (the session-alert lane has no watch baseline; a refused
alert is retained and replayed as described under Session alert signals); a
full live lane drops the oldest pending preview. The Host records the control
overflow once as a bounded `transport_outbox_overflow` diagnostic before
reconnecting. Other Host recycle causes (publish retry exhaustion, the
unacknowledged byte budget, ping/writer/publish-enqueue failures and keepalive
timeout) likewise record one bounded `transport_*` diagnostic before
reconnecting; no wire behavior changes. An alert handed to the connection
writer but never attempted is returned to the carry buffer and re-published on
the replacement connection; an alert whose own write failed stays at-most-once.
A reliable Host publish is tracked by ACK deadline and byte accounting only —
no payload copy is retained — and an unacknowledged publish also recycles the
connection after its bounded ACK retries.

### Live delivery class

The live class is best effort on the dedicated `/live` channels. It is not
ordered by the control queue, never waits for an acknowledgement, never enters a
durable outbox or receipt and never uses the HTTPS reference carrier. A live
send failure is a drop, not a retry. Turn-level `Ended` outcomes also travel in
this best-effort class; a lost or dropped outcome is not retried, and the next
authoritative state (for example an idle run phase) cannot by itself distinguish
completion from failure. Control messages are never queued
behind a live preview: the Host writes control frames first and routes previews
through a dedicated bounded live lane.

**Host live publication.** The Host sends each frame-sized preview as one
best-effort `EventEnvelope` directly on the granted Device's
`host/{host_id}/device/{device_id}/live` channel. Access neither subscribes to
nor republishes it. The frame-fit and UTF-8-safe split rules still apply, so a
preview above the route frame budget is split into ordered pieces before
sending; a live preview never becomes a reference. There is no ACK wait and no
per-watch or per-channel live serialization chain. A bounded per-connection live
queue protects memory: at most 64 previews are held, a full lane drops the
oldest pending preview, and previews are held until `HostReady` and any carried
session alerts have been queued. The connection writer drains control first,
so a queued preview is never written ahead of a control or query frame and
never displaces one; a slow socket can delay a queued control frame by at most
the one preview already being written. Previews still queued when the
connection is recycled or shut down are discarded.
Previews are never sent on the control `event` channel. Text deltas coalesce in
the watch layer (40 ms window) before sealing, so the lane drops sealed frames
oldest-first rather than re-coalescing ciphertext.

The server's authorization check for that channel requires an authenticated Host
publisher, the exact Host/Device channel and a current grant for the receiving
Device connection. A preview that would outlive a grant is fenced or dropped
rather than delivered under a newer grant. Access adds no durable row, outbox
entry, receipt or notice for a live preview.

**Core live reception.** Core subscribes to its Device live channel in addition
to the control event channel and delivers live frames to the same
observation pipeline with the same sequence and duplicate checks. A gap or loss
marks the preview incomplete; it never fails the observation, never retries and
never sends an ACK, and it never blocks control delivery. The committed message
arriving on the control path or an explicit authoritative HTTPS read supplies
the complete state and repairs the derived preview.

## Transport budgets and configuration

`proto/v1/transport_profiles.json` is the single packaged profile vocabulary
shared by Access, Host and Core. `default` preserves the measured operating
profile: a 512 KiB complete WebSocket frame and a 16 MiB logical envelope.
`compact` and `roomy` are valid alternate profiles.

`TransportBudget` is packet-based:

| Field | Meaning |
|---|---|
| `packet_bytes` | Largest complete encoded `WsFrame` accepted, including its field tags and length prefixes, `channel`, `correlation`, the outer envelope and ciphertext framing. |
| `envelope_bytes` | Largest complete encoded message accepted in any representation. |
| `bulk_concurrency` | Concurrent HTTPS ciphertext transfers admitted per receiver. |
| `reserved_bytes` | Ciphertext bytes the receiver may hold reserved or in flight. |
| `transfer_timeout_ms` | One bound for a complete HTTPS upload or fetch. |

The retired fragment geometry (`fragment_payload_bytes`, `fragment_count`,
`fragment_idle_timeout_ms`) no longer exists. The profile document may still
carry a local `packetOverheadBytes` planning reserve, but it is not a wire
budget: the actual encoded frame is authoritative.

| Limit | Default | Compact | Roomy | Validation |
|---|---|---|---|---|
| Complete WebSocket frame | 512 KiB | 256 KiB | 1024 KiB | Positive, representable, and `<= MaxFrameSize` (1 MiB). |
| Logical envelope | 16 MiB | 8 MiB | 32 MiB | Positive, representable, and `>= packet_bytes`. |
| Concurrent HTTPS transfers | 4 | 2 | 8 | Positive. |
| Reserved bytes | 32 MiB | 8 MiB | 64 MiB | `>= envelope_bytes`. |
| Transfer timeout | 120 s | 120 s | 300 s | Positive and representable in `uint32`. |

The default profile must retain the 512 KiB frame / 16 MiB envelope semantic.
A budget may carry validated operator overrides instead of matching a packaged
profile exactly. Values are never clamped: a sender takes the minimum of its
local limit and every advertised receiver limit. Invalid or
contradictory settings fail before readiness or connection use. Every value is
validated at admission, never repaired by truncation.

`proto/v1/transport_profiles.json` is authoritative. `./repo proto` generates
three committed runtime artifacts from it, and `./repo check proto` fails on any
drift:

| Runtime | Committed artifact | Loaded through |
|---|---|---|
| Access (Go) | `proto/v1/bindings/go/transport_profiles_gen.go` | `whalereinv1.TransportProfileValuesFor` and `ValidateTransportProfiles` |
| JS / integration (Node) | `proto/v1/bindings/js/transport-profiles.mjs` | Imported directly by JS/integration drivers |
| Core & Hub (Rust) | `proto/v1/bindings/rust/src/transport_profiles.rs` | `transport_profile_values` and `validate_transport_profiles` |

Edit the JSON, then run `./repo proto`; never hand-edit a generated profile
artifact.

### Authenticated receive advertisements

`ReceiveAdvertisement` is the only exchange of receive limits. It carries a
named `profile`, the validated `budget`, an authenticated
`connection_generation` and the required `relay_version=6`. A generation is
scoped to the leg that carries the advertisement; generations from different
legs are never compared. A delayed or replayed advertisement cannot update a
newer connection, and a peer cannot raise another peer's limit.

| Leg | Carrier | Registered against |
|---|---|---|
| Access -> Host request hop | `HostReady.receive` | Host's authenticated WebSocket connection generation |
| Host -> Access result/event hop | `REQUEST_KIND_ACCESS_READY` body | Access's advertised generation for that Host connection |
| Host <-> Device end-to-end | `ChannelHello.receive` / `ChannelReady.receive` | That authenticated SIGMA-I channel generation |

Access has no advertised receiver budget for the Access-to-Device hop, so it
bounds those frames with its local profile and `ws.max_frame` only.

A shared event route uses the minimum eligible receiver budget for its hop. For
preview splitting, the Host uses the smallest usable payload budget across:

```text
min(Host local send frame limit,
    Access REQUEST_KIND_ACCESS_READY receive budget,
    Device ChannelHello.receive budget)
```

It splits only on valid UTF-8 boundaries, assigns contiguous normalized preview
intervals, and rechecks the fully encoded frame against that minimum before
publication. Reconnect binds a fresh advertisement to the new generation.
Access registers only receive information across these seams; it never lets a
Device, Host or stored reference raise a local or transport limit.

`HostRequest.transport` binds four request-scoped values at submission:
`result_max_bytes` is the device's validated HTTPS result bound, while
`grant_generation`, `revocation_generation` and `enrollment_generation` are the
durable Access revisions for the `(host_id, device_id)` grant and its managed
enrollment. Access captures them from durable state when it admits the request
and keeps all four values attached to the exact durable command request across
restarts.

For a query-lane request, Access additionally fills the top-level
`HostRequest.connection_ref`, `HostRequest.grant_generation` and
`HostRequest.enrollment_generation` from the admitted connection and
current authority. Those fields are immutable for the life of the transient
waiter; Host binds observation ownership and reply affinity to them and rejects
a query or handshake that lacks them.

At ciphertext release Access requires exact equality of both revisions against
the current durable grant row, and the grant must still be active. It applies
that rule on every release path: a first GET, a repeat GET, a GET after
revocation, and a GET after a later re-grant. A stored request admitted before
a revoke stays fenced after that Host-scoped revoke, which bumps only
`revocation_generation`, and it stays fenced through any re-grant that bumps
`grant_generation`; a request admitted after the re-grant carries the new stamp
and can release. No positive release decision is cached, and the comparison
uses the two integer revisions rather than a packed or cached revision.

A QUERY, including attachment objects, whose request metadata is missing either
revision fails closed and releases no ciphertext. A COMMAND applies the same
no-body rule on a missing or unequal stamp but keeps metadata-only recovery:
status, error code, command ID and payload digest stay readable so
deduplication and durable command recovery continue to work. Access never
inspects the encrypted body; the revisions and the result bound are metadata
only. Previously delivered bytes are outside revocation's reach.

A complete canonical message that cannot fit an effective result or event budget
fails explicitly with `payload_too_large`; the last cursor and receipt stay
valid, the batch does not advance, and a later read with sufficient capacity can
progress. Packing and admission never truncate canonical content or rewrite a
committed message.

| Limit | Value | Validation |
|---|---|---|
| Access default HTTP request body | 24 MiB, allowing base64 expansion and envelope overhead | Independent of profile bytes. |
| WebSocket frame ceiling | `MaxFrameSize`, 1 MiB | Every profile frame budget must not exceed it; ingress limits remain independently enforced. |
| Relay object upload | Reserved exact length, `<= envelope_bytes` | Missing, shorter, longer or digest-mismatched bodies never publish. |
| Relay object fetch | Exact stored length | A truncated stream is never a complete object. |

Oversized messages fail explicitly; snapshots must not silently become
successful partial results. Keep clients, channel authorization and HTTP/reverse-proxy
limits aligned. This source description does not imply that interoperability
has been verified.

## Relay cutover

The cutover is one coordinated hard cut to epoch 6:

- **One required epoch.** `relay_version=6` is the only accepted relay.
  Older epochs are retired, their enum numbers and names are reserved, and
  they are rejected with `protocol_version_incompatible`. There is no unframed
  fallback, no dual epoch, and no compatibility bridge. `TransportFrame`,
  fragment fields, transfer receipts, and separate acknowledgement channels are
  not part of the contract.
- **One delivery contract.** Epoch 6 keeps the reliable control channels, adds
  the `query`/`reply` request-reply pair for post-pairing SIGMA-I and session
  queries, and moves previews to direct best-effort Host-to-Device publication
  on `/live`. A preview is never published on the control `event` channel or
  through Access; a query is never admitted on the retired HTTPS handshake/query
  route; `RelayTransport` never carries a live frame. There is no old-contract
  reader, no feature flag and no dual publish path.
- **Readiness gate.** Access marks a Host ready only after a valid
  `HostReady` with `relay_version=6` and a valid advertisement. Access rejects
  a Host advertisement with any other epoch, including epochs 3 and
  4. Admission of a `HostRequest`, `HostResult`, `EventEnvelope`,
  `RequestStateNotice`, query-lane message or relay object request requires the
  matching epoch and application `protocol_version=1`; direct live delivery
  additionally requires an active grant for the receiving Device and a current
  WebSocket connection instance.
- **Legacy artifact rejection.** An older Access, Host, Core, CLI, mobile build
  or channel authorization that attempts v2 framing, a removed receipt/ack channel, a retired
  epoch-4 query or preview path, an epoch-3 or epoch-4 advertisement, or the
  retired Host `.../live` channel fails explicitly before business delivery;
  those paths reject with `protocol_version_incompatible`. Current Access still
  recognizes the retired `.../live` spelling at parse time and refuses a Host
  publish to it with a `forbidden` ACK instead of `protocol_version_incompatible`;
  whether to make that rejection a version error is an owner decision (see
  Channels). A mixed artifact set is not a supported release.
- **Separate application version.** The application protocol is version 1 and the relay epoch remains 6.
  The epoch is the transport cut: it changes the query ingress, removes the
  preview relay and watch renewal, and does not change the semantics of grants,
  keys, sessions, history, approvals or command identity. Existing pairing
  credentials, Noise identities, pins, grants and durable command recovery
  identities remain valid across the cut.
- **Operator coordination.** Access, Host, channel authorization, Core and supported
  clients deploy together. Quiesce old admissions; drain or expire old
  in-flight queries; preserve original command identities, ambiguity and
  durable command rows; add the query/reply pair and direct Device live policy
  to channel authorization in the same release; then gate readiness on the new
  contract. A retired Device Will is not a presence or revocation fallback:
  ordered connection lifecycle events, the connection epoch and snapshot reconciliation
  establish scoped disconnects. Rollback requires its own fenced admission and
  verified recovery; a live mixed-epoch rollback is outside the contract.

## Model operations

The encrypted payload has separate catalog and passive session-model queries,
and a journaled `select_session_model` command. A `ModelChoice` distinguishes
an absent effort from an explicitly supplied value. The selection receipt
carries the accepted choice, its source-default attempt scope, and an
`unconfirmed` persistence value; it does not indicate that a prompt ran.
`SourceCapabilities.model_selection`, `model_catalog` and `model_read` declare
the per-instance operations; a missing field means the Source does not
advertise that operation. The Host Hub enforces the selected instance's
capability set at admission, so catalog, passive-read and selection requests
for an instance without that capability return `unsupported_capability` and
never reach the adapter. Core submits them directly and maps that refusal to
`Unsupported`; it does not pre-query per-Agent capabilities. The shared
`get_host_capabilities` query still returns `HostCapabilities`, with absent
`model_catalog` and `model_read` fields meaning unsupported; it remains the
per-Agent source for the pre-#185 create-discovery fallback. Native DSH exposes
`next` and `last_used`; `pending_known=false` means that projection cannot
prove whether a pending record exists, even when a next choice is present.
For model queries, the complete encoded `HostResult`, including the encrypted
response envelope, is checked against the effective `envelope_bytes`; an
oversized result fails with `payload_too_large`.
### Session lifecycle receipts

`ForkSession` is a session-scoped control with a source session ID and no native
history boundary. Creation and fork return a `LifecycleReceipt` with one of four
dispositions:

- `READY` requires a confirmed `session_id` and carries no warning.
- `READY_WITH_WARNING` requires a confirmed `session_id` and a `warning_code`;
  the operation succeeded and must not be retried or deleted.
- `FAILED` proves no native effect; it carries `reason_code`, `retryable`, and
  no identity.
- `UNKNOWN` means a native effect may have happened. It never carries identity
  and always names a `reconcile_mode` (`OPERATION_ID`, `PREFERRED_SESSION_ID`,
  `PARENT_SESSION_ID`, or `MANUAL`) plus an optional `reconcile_key`.

`phase` is coarse (`PREFLIGHT`, `NATIVE`, `ATTACH`, `PERSIST`, `COMPLETE`).
`operation_id` is a stable correlation identity independent of the command
journal. The warning code `workspace_attach_failed` preserves a child identity
when native workspace attachment failed after creation. A confirmed create or
fork reply may carry `LifecycleReceipt.session` (tag 13), the confirmed child
or created `SessionSummary`, including its source-reported `cwd`, so a client
can resolve the child location and row metadata without a post-mutation read.
Recovery of a confirmed receipt from the durable journal omits `session`; the
durable journal result still stores no working directory, workspace data or
raw native diagnostics, so a client that needs the directory falls back to
reading the session. The Host enforces `session_create` and `session_fork` at
admission: a lifecycle command for an instance without that capability is
rejected as `unsupported_capability` and never reaches the adapter.
`SourceCapabilities.session_create` and `SourceCapabilities.session_fork`
advertise what the instance can prove. Core does not preflight `session_fork`
before dispatch; creation discovery uses the pre-#185 `GetHostCapabilities`
fallback described under the routed source contract.

`pairing_fenced` (exit 8) is an Access rejection proving that an unfinished
pairing intent cannot commit. Revocation or migration of an older unfinished
intent can invalidate it. A client may discard that exact pending FINISH and
start a newly confirmed invitation. Transport errors and other pairing failures
do not establish this fact.

`pairing_committed_unavailable` (exit 8) proves the exact FINISH was committed,
but its original grant/credential is no longer active. It does not identify why
the grant became unavailable. Clients retain a redacted completion record before
replacing the pending FINISH; it is distinct from an uncommitted fenced intent.

`pairing_committed_unconfirmed` (exit 8) proves Access committed the exact FINISH
and the original grant remains active, but its Host COMMIT confirmation is not
available. It does not assert Host activation. The client retains its original
pending FINISH and credential, as well as redacted evidence, for user review.
If neither a durable matching proof nor sufficient retained evidence exists,
the client does not automatically start a new pairing.

After Access has durably recorded an authenticated Host COMMIT acknowledgement
for the exact grant and public key, with its persisted COMMIT binding verified,
a matching original FINISH may be recovered
after cleanup while that original grant remains active. This does not resubmit
a new grant. If confirmation was never durably recorded, the outcome remains
`pairing_committed_unconfirmed`.

An old active outcome whose retained data cannot prove its COMMIT binding and
matching, timely authorized Host acknowledgement also remains
`pairing_committed_unconfirmed`; its prior confirmation flag alone is not
sufficient. The binding record is derived in the Access database under its
device fence, not an independent cryptographic signature.

Access serializes pairing, acknowledgement, and revocation for one Device under
a database device fence, and it rechecks the invitation and operation deadlines
after a fence wait so contention cannot extend them. A claim that cannot take
its in-process invitation serialization before its own deadline fails with
`conflict` (HTTP 409) and changes no durable state; it never reports a Host
transport failure. The Core CLI maps `unavailable` to exit 5 and `conflict` to
exit 8.

## Independent Access nodes

One Access node serves one Host at a time. Central owns the durable route row,
node health and bounded managed authority; an Access node owns its local SQLite
database, temporary ciphertext and the WebSocket listener. Node control messages
carry metadata only and never contain request bodies, prompts, results or
temporary ciphertext.

- **Node report.** Access sends `NodeReport` every 10 seconds with a strictly
  increasing sequence for its incarnation. Central uses its own receipt time.
  A duplicate or stale sequence does not refresh health. At 30 seconds without
  a fresh report Central excludes the node from new placements.
- **Drain.** An operator marks one live incarnation drained through
  `NodeDrain` with the node credential. A drained node keeps its established
  routes but is never advertised for a new placement; a heartbeat does not
  clear the flag. Resume only after the node is healthy again.
- **Attach.** The Host increments a persistent generation before starting an
  attachment. Access forwards `HostRouteAttach` with proof that it observed an
  authenticated Host transport and the Host signature over the exact service,
  environment, Host, node, incarnation, generation, challenge and keys. Central
  returns `committed`, `idempotent`, `route_stale` or `conflict`. A greater
  proved generation replaces the route; an equal open tuple is idempotent; a
  closed or lower generation is stale and never reopens.
- **Close.** A graceful Host shutdown publishes `HostReady{route_closing=true}`
  with the same attach proof; Access forwards the exact tuple as
  `HostRouteClose`. A transient disconnect does not close the route, so the same
  process can reattach without a new generation. `HostRouteClose` for a
  generation at or above the high-water mark
  persists a terminal closed row even when its attach has not arrived. A close
  for a greater generation needs the same Host proof as an attach. A forged
  close changes nothing. Duplicate closes are idempotent.
- **Discovery.** Only an open route is advertised. A directory answer reports
  the node address, route generation and Central freshness separately from the
  endpoint's local liveness. A stale hint never grants access.
- **Authority.** `ScopedAuthority` v2 binds issuer, environment, workspace,
  Host, Device, App session, the immutable App-session proof key, policy
  revision and an absolute expiry that Central clamps to 60 seconds by default
  (configurable, never above 300 seconds). It is client-delivered. For a
  brand-new channel, Core fetches it from
  `POST /api/v1/client/hosts/{host_id}/authority` and carries the serialized
  message in `ChannelHello.scoped_authority` on SIGMA-I Msg 1 without an Access
  relay hop; the Host verifies the signature, scope and expiry and stages it
  atomically with the hello before it admits Msg 3. An established managed
  channel renews the permit in-channel: Core re-fetches it from Central and
  relays the refreshed message through the live Access route
  `POST /v1/hosts/{host_id}/authority`, Access forwards it as
  `RequestKind::AUTHORITY`, and the Host stages it for subsequent
  `proof_expected` dispatches. Access tracks no authority delivery state. A
  renewal never replaces the proof key or extends beyond the committed
  maximum, and an authority older than the staged one for the same session is
  rejected. Core applies the same immutability from the client side: before it
  stages a fetched authority in `ChannelHello.scoped_authority` or relays a
  renewal, it compares the minted `ScopedAuthority.session_proof_public_key`
  with its own App-session proof key and fails closed with
  `AuthenticationRequired` on any mismatch, so a Central mint that names a
  different key never reaches the Host. Cloud's authority relay distinguishes a
  Host/grant refusal (`403 scope_revoked` with `"scope":"host"`), a session-scoped refusal
  for a revoked/expired App session, disabled account or legacy session-scope
  fence (`403 scope_revoked` with `"scope":"session"`), and global Device
  installation or client revocation (`403 device_revoked`); clients must not
  treat Host- or session-scoped refusals as a global sign-out. Precedence is
  global device > session > host. Older Cloud servers may omit `scope` on
  `scope_revoked`, which new clients treat as global revocation; older clients
  treat `scope_revoked` as an authorization refusal. New clients map
  `scope:"session"` to re-authentication rather than global Device revocation.
- **Revocation.** Central records the revocation first and refuses issuance
  under the affected revision. The `RevocationStatus` state is
  `pending_enforcement` until the frozen maximum affected deadline and
  `effective` afterwards. Node acknowledgements record delivery progress only.
- **Denial vocabulary.** `route_stale` means the directory may supply a newer
  route and a Device may retry on the current node; `policy_denied` is terminal
  for the scope and must never trigger a retry elsewhere.

### Node control endpoints

Access nodes communicate with Central exclusively via five stateless,
node-initiated HTTPS endpoints authenticated with the per-node bearer
credential. There is no long-poll loop, no outbox/inbox table, and no
digest/snapshot repair.

- **`POST /api/v1/nodes/heartbeat`**: periodic registration, drain state,
  health/NIC counters, and local Host enrollment & Cloud device-grant snapshots.
  Central persists the snapshot into `node_enrollments` / `node_device_grants`
  and returns placement eligibility, dynamic `reportIntervalMs`, and
  `activeWorkspaceBlocks` for workspaces served by that node.
- **`POST /api/v1/nodes/routes/{attach,close,inventory}`**: direct synchronous
  proto3 JSON route operations (`HostRouteAttach`, `HostRouteClose`,
  `NodeInventory`). Non-committed/refused attach or close outcomes return `409
  Conflict` with the protobuf receipt.
- **`GET /api/v1/nodes/revocations`**: monotonic cursor-paged revocation log
  (`session_revoked`, `host_removed`, `device_revoked`, `device_cleared`)
  polled by Access nodes. `device_revoked` fences one Device at a Host's
  current enrollment generation. `device_cleared` is emitted by client-key
  rotation for each listed Host and removes that Host-scoped Device tombstone
  across all generations (including `generation = 0` foreign tombstones), so
  the rotated installation can re-pair; a Host enrolled under another
  workspace is left untouched. The clear is idempotent, and a store failure
  fails the page so the cursor does not advance. Access nodes that predate
  `device_cleared` skip unknown kinds and retain the tombstone, so upgrade
  Access nodes before relying on rotation to re-pair previously paired Hosts.
  Access re-reads a bounded overlap behind its durable cursor. Because
  `host_removed`, `device_revoked` and `device_cleared` change durable target
  state, Access records each applied command sequence durably after the
  mutation succeeds and before the cursor advances: overlap re-reads skip
  recorded sequences, an unrecorded late-committing lower sequence is applied
  once, and entries below the overlap floor are pruned. A crash before the
  ledger write replays the command rather than skipping it.
  Each page carries `entries`, the next cursor as `next`, and the additive
  `compactedThrough` int64 watermark: the highest sequence a purge has
  permanently deleted. A node whose durable cursor is below
  `compactedThrough` has lost a permanent revocation. It must fail closed with
  `ErrRevocationGap`, advance neither its cursor nor its freshness timestamp,
  and remain unavailable until its database is rebuilt; re-enrolling while
  retaining the database does not clear the durable sync proof. A database that
  has never completed a sync is the one exception: cursor 0 is its initial
  state, so it baselines at `compactedThrough` while still applying retained
  entries (including any below the watermark), and later compactions remain
  detectable. A previously synced cursor 0 is not exempt. Sequence continuity
  is not a gap signal: environment-filtered pages and rolled-back sequences
  legitimately leave unused sequence ids, so only `compactedThrough` proves a
  loss and a first retained entry skipping past `cursor + 1` is accepted. The
  page and the watermark are read in one transaction, so a concurrent purge
  cannot hide an entry without reporting the gap; a Central that predates the
  field omits it and the node reads zero.
- **`POST /api/v1/nodes/session-alerts`**: desensitized session-transition
  forwarding. The JSON body is exactly
  `{"host_id","route_key","event_id","phase","pending_count","timestamp_unix_ms","relay_version"}`
  where `phase` is one of `running`, `awaiting_approval`, `awaiting_question`,
  `completed`, `failed`, `route_key`/`event_id` are 32 lowercase hex characters
  and `relay_version` is 6. No plaintext content is carried. Any 2xx means
  accepted. Acceptance is anchored at Central's durable `(workspace, event_id)`
  dedupe claim: once that claim commits, Central completes the fan-out even if
  the Access request is cancelled or times out, and a retry after acceptance is
  an idempotent 2xx without a second fan-out. A 4xx is a definitive drop; a 5xx
  or timeout is retried at most once for an attention or terminal phase and
  never for `running`. Fan-out after acceptance is at-most-once with a delivery
  attempt, not exactly-once: a process crash, an ambiguous database failure, or
  a claim write that reaches Central's bounded claim-write budget as it commits
  can still leave a committed claim without a fan-out; closing that needs
  claim/delivered state. Central's APNs sender allows at most one retry for
  `429`/`5xx` or one transport error: a `Retry-After` that fits the remaining
  delivery budget is honored, otherwise the retry is skipped (no other backoff
  or retry queue); `403 ExpiredProviderToken` remains one-shot by design.
  Ordering is preserved through the Host and Access lanes only: Central does
  not serialize fan-out per binding, so APNs delivery order is not guaranteed.
- **`POST /api/v1/nodes/usage`**: per-workspace usage reporting. The JSON body
  carries `nodeId`, a durable random `incarnation`, a monotonic `seq`, and
  per-workspace `samples` (`workspaceId`, `meter`, `bytesIn`, `bytesOut`,
  `windowStartUnixMs`, `windowEndUnixMs`). The batch identity is
  `usage-<incarnation>-<seq>`, so a node database rebuild (which draws a new
  incarnation) never collides with the retained dedupe window. Central books a
  report once per batch and answers `200` with `{accepted, dropped}`; a report
  whose samples were all expired or invalid is answered `200` with
  `accepted: 0` and is logged as an alert, so the node can discard those
  unbookable windows instead of retrying them forever. A sequence at or below
  the durable high-water for the incarnation is answered `409
  usage_seq_rollback`; the node rotates its incarnation (resetting the
  sequence) and retries. Only a 2xx lets the node clear its pending deltas, and
  a lost response retries the same batch id, which Central deduplicates.
