# Mosquitto Line Architecture

[Access](access.md) · [Deployment](../../deploy/README.md) · [Wire contract](../../proto/v1/WIRE.md)

The line runs one active Access (backed by node-local SQLite) and one pinned
Mosquitto per line. Mosquitto 2.1.4 owns MQTT connections,
topic routing and local access enforcement. A narrow native plugin
(`deploy/mosquitto/plugin`) owns the boundary that Mosquitto does not provide:
deferred credential validation against Access, revision-fenced policy,
connection snapshots and notifications, and targeted disconnects.

## Why a plugin

Upstream Dynamic Security stores its own client credentials and roles. That
would duplicate device credential authority in the broker and it cannot consult
Access asynchronously during CONNECT. The Mosquitto 2.1.4 plugin interface
provides the required hooks directly:

| Capability | Native interface |
|---|---|
| Deferred CONNECT validation | `MOSQ_EVT_BASIC_AUTH` with `MOSQ_ERR_AUTH_DELAYED` and `mosquitto_complete_basic_auth()` |
| Local publish, subscribe and delivery checks | `MOSQ_EVT_ACL_CHECK` with `MOSQ_ACL_WRITE`, `MOSQ_ACL_SUBSCRIBE` and `MOSQ_ACL_READ` |
| Trusted ingress identity | `MOSQ_EVT_MESSAGE_IN`, which stamps the authenticated connection reference and rejects a client-supplied one |
| Final delivery fence | `MOSQ_EVT_MESSAGE_OUT`, which re-checks the receiving connection, target and current policy after queueing |
| Connection notifications | `MOSQ_EVT_CONNECT`, `MOSQ_EVT_DISCONNECT`, `MOSQ_EVT_CLIENT_OFFLINE` |
| Private management | `MOSQ_EVT_CONTROL` on `$CONTROL/whalerein/v1` |
| Targeted disconnect | `mosquitto_kick_client_by_clientid()` and `mosquitto_kick_client_by_username()` |
| Snapshot | Plugin-maintained connection registry indexed by a monotonic sequence |
| Usage metering | `MOSQ_EVT_MESSAGE_IN`/`MOSQ_EVT_MESSAGE_OUT` byte counters, flushed from `MOSQ_EVT_TICK` |
| Completion scheduling | `MOSQ_EVT_TICK` |

## Connection admission and policy

An external Core, Host or device CONNECT carries its existing username and
password. The plugin validates the client-id/username shape locally, then posts
the credentials to Access `POST /internal/broker/connect` from a bounded worker
pool. The broker event loop never performs network I/O; the result is applied
from `MOSQ_EVT_TICK`, where `mosquitto_complete_basic_auth()` is called.

The Access response installs one connection policy:

```text
whalerein/1
ok
kind <host|device|probe>
host <host id or empty>
device <device id or empty>
revision <monotonic policy revision>
ready <0|1>
acl <write|read|subscribe> <grant revision> <host or -> <topic filter>
...
```

`acl` entries are the complete decision set for the connection. Grants that are
not listed are absent for this session. Each entry carries the durable grant
revision it was derived from, so a revocation can fence exactly the entries it
supersedes. Every `CONNECT`, `publish`, `subscribe` and delivery decision after
admission is local; the broker makes no per-operation request to Access.

The internal Access identity authenticates locally against a broker
configuration credential (`plugin_opt_access_password_file`) so the control path
survives Access restarts and Access HTTP outages. Device credentials never
appear in broker configuration or in plugin state.

## Managing policy

Access is the only principal allowed to publish on `$CONTROL/whalerein/v1`.
Control requests and replies use the same versioned line protocol.

| Operation | Fields | Effect |
|---|---|---|
| `ping` | `epoch`, `revision` | Confirms the line for the observed broker epoch. It does not renew managed connection policy. |
| `set` | `client`, `kind`, `host`, `device`, `revision`, `ttl`, `acl...` | Replaces one connected client policy. Managed updates also require the exact `ref`, `session`, `session_revision`, `deadline_ms` and the expected connection `policy_sequence`. They atomically install the ACL and renew that connection's short policy lease. |
| `remove` | `client`, optional `ref` or `conn`, optional `kick` | Invalidates one client policy. Managed suspension uses the full reference, so a delayed removal cannot clear a same-ID replacement or a connection accepted by a new broker. |
| `deny` | `device`, `generation`, optional `host`, optional `conn`, optional `kick` | Fences a device-wide or Host-scoped revocation, removes superseded ACL entries and optionally disconnects matching clients. With `conn`, a delayed scope cannot fence a replacement that already holds newer authority. |
| `kick` | `client` (optional `conn`) or `username` | Disconnects the current connection. With `conn`, a delayed kick is reported absent instead of closing a same-ID replacement. |
| `snapshot` | none | Returns the current connection registry with its sequence boundary. |
| `block set` | `principal <host\|device\|session> <id> <until-unix-ms> <revision>` entries | Adds or updates blocked principals. A line older than the stored revision is ignored; otherwise the entry is upserted, or removed when `until` has already passed. |
| `block clear` | optional `principal <host\|device\|session> <id> <until-unix-ms> <revision>` entries | With no entries, clears the whole blocked set. With entries, removes only principals whose stored revision is not newer than the line's revision. |
| `managed_snapshot` | optional `before` | Pages live managed connections in stable registry order for renewal. The reply's `before` continues the sweep in the same broker epoch. |

Replies are published to `whalerein/v1/control/reply` and presence notifications
to `whalerein/v1/control/events`. Both topics are denied to every principal
except the Access identity. A reply carries the request id, `ok` or `error`, and
the applied sequence/revision.

### Blocked principals

Access pushes the quota block set over the same request topic:

```text
whalerein/1
id <request id>
op block set
principal <host|device|session> <id> <until-unix-ms> <revision>
...
```

`block set` upserts each listed principal. A line older than the stored
revision is ignored; otherwise the entry is upserted, or removed when its `until`
has already passed. Principals not listed are left unchanged. `op block clear`
with no `principal` lines clears the whole set; with lines it removes only
principals whose stored revision is not newer than the line's revision, so a
delayed clear cannot revoke a newer block. The reply carries `applied`,
`entries` and the highest `revision` in the request.

The set is checked synchronously in `basic_auth_callback` by principal kind and
id. A blocked Host or Device CONNECT returns `MOSQ_ERR_SERVER_BUSY`, which
Mosquitto maps to CONNACK 0x89. This deliberately does not use the deferred
completion path, which answers 0x87 and would be read by clients as a rejected
credential. `until` is an absolute Unix millisecond deadline: an expired entry is
ignored by the check and purged on `MOSQ_EVT_TICK`, so a block cannot outlive its
quota cycle while Access is unreachable. Access also pushes one `session`
principal for each live managed session of a blocked Device, so a `session:`
CONNECT is denied synchronously as well; the session's username carries no
Device id, so a Device entry alone cannot match it. Access keeps the targeted
kick as the path for sessions that are already connected.

## Connection identity

Every accepted connection receives a reference `<broker-epoch>:<conn-id>`. The
broker epoch is a random 16-hexadecimal value generated once per broker process;
`conn-id` is monotonic within that process. A broker restart therefore
invalidates every earlier reference. Events and snapshots carry both the numeric
`conn` and the `ref` string, and `disconnected`/`snapshot` reconciliation close
only observations bound to the exact reference.

`MOSQ_EVT_MESSAGE_IN` stamps `whalerein-connection=<ref>` on every external
PUBLISH after authorization and before the message is stored. A client that
supplies that reserved property, or `whalerein-target`, is rejected with
`not_authorized`; the connection stays open. Access is the only principal that
sets `whalerein-target`, naming the exact connection admitted for a queued
reply. `MOSQ_EVT_MESSAGE_OUT` re-checks the receiver's current policy and, for a
directed reply, requires the target to equal the receiver's current reference.
For a managed publisher, the plugin also stamps a reserved origin reference
at ingress and re-checks the publisher's connection and write ACL at delivery.
A queued or in-flight delivery therefore cannot outlive a grant, a replaced
connection or a broker epoch.

Message Expiry Interval is a broker-owned MQTT 5 property: Mosquitto stores it
outside the published property list and re-adds the remaining value at delivery.
It discards a queued copy whose delivery has not begun by then. Application
deadlines are still enforced by Access, Host and Core from the original
`expires_at_unix_ms`; the broker does not replace that contract.

## Presence

The plugin emits `connected` and `disconnected` events with a monotonic
sequence, the broker epoch, the client id, principal kind, host and device scope,
and the exact connection reference. Access applies events in sequence order and
treats a delayed event for a superseded connection (different `ref`) as stale.

On Access reconnect the plugin answers `snapshot` with the broker epoch, the
connection registry and the sequence boundary observed under the same lock that
assigns sequences. Access discards notification sequences at or below the
boundary, so a snapshot followed by later notifications cannot lose or duplicate
a transition. A device Will is not used: ordered broker lifecycle events plus
snapshot repair establish scoped disconnects, and a Will cannot name the
connection instance it replaced. Host `HostReady` confirms the request
subscription before a Host is treated as online. There is no HTTP/REST presence
fallback.

## Usage metering

The plugin counts topic plus payload bytes for every accepted Host and Device
PUBLISH at `MOSQ_EVT_MESSAGE_IN` ingress and at each `MOSQ_EVT_MESSAGE_OUT`
delivery. Counters are cumulative for one connection reference
(`<broker-epoch>:<conn-id>`) and are reset when a new reference replaces it; a
same-client-id takeover reports the superseded reference's remaining counters
before rebinding. Ingress and delivery both count, so one relayed message counts
twice (matching node NIC in+out). This is metering only: the plugin does not
rate-limit publishes and adds no connection cap. Access and probe connections
are not metered.

Once per second `MOSQ_EVT_TICK` emits at most one bounded usage event on
`whalerein/v1/control/events`. Connections whose counters did not change since
the previous flush are omitted and anything that does not fit waits for a later
flush. The message carries no topic or payload content.

```text
whalerein/1
event usage
epoch <broker epoch, 16 hexadecimal characters>
flush <broker-global flush sequence>
meter <host|device> <host id|-> <device id|-> <conn id> <epoch:conn id> <in bytes> <out bytes> <connection flush sequence>
...
count <meter line count>
```

- `-` means that scope is absent for the connection.
- `in bytes` and `out bytes` are cumulative for the exact `<epoch:conn id>`
  reference; a line reports only the matching principal's Host/Device
  connection.
- `connection flush sequence` starts at 1 and advances by one for every emitted
  line of that reference, so Access can discard a stale or repeated line.
- `flush` is a broker-process-wide sequence for the event message.

Access computes deltas from the cumulative values and needs no acknowledgement.
A broker restart generates a new epoch, so references from the old process are
never resumed. Counters not flushed before the broker process exits are lost
with it; the loss is bounded by one flush interval. The event is intentionally
distinct from presence: Access ignores it as a lifecycle notification, and a
metering failure never changes presence or authorization.

## Bounds and failure behavior

- Connection policy, presence state, usage counters and the blocked-principal
  set are session-bound and in memory. A broker restart drops all of it; Access
  rebuilds policy and the block set from its local store before external traffic
  is reopened.
- The line validity window (`policy_ttl_ms`, 15 s by default) opens only after
  Access verifies the broker snapshot and durable grant state. Once it expires,
  external CONNECT and ACL checks fail closed. Internal Access control remains
  available so the same broker can recover.
- Managed session reconciliation runs separately. Pending or unavailable
  authority closes only the observed connection; CONNECT still requires a
  freshly authorized policy on retry. Matching authority renews that
  connection's short policy lease without changing the line window. The
  existing session expiry and terminal fences also apply. An expired policy
  lease cannot be renewed on the same connection. Suspension also discards
  deferred authentication decisions that were queued before it. A later
  CONNECT asks Access for a new policy. The sequence for installing managed
  policy is independent of the highest remaining Host grant revision.
- Deploy the Access and Mosquitto changes together. Managed Access checks for
  `managed_policy_lease 1` in the broker snapshot before confirming the line.
- A revocation is complete only after the Access store commits, the plugin
  acknowledges the matching fence, and the superseded connection is closed or
  confirmed absent. Access keeps its own admission closed until then. A
  Host-scoped `deny` closes a device connection only when no other Host's grant
  remains on it; one device connection can hold several Host scopes. A
  connection-scoped `deny`/`remove`/`kick` targets that exact instance and
  cannot affect a same-ID replacement.
- Reconciliation projects only connections present in the broker snapshot.
  Ordinary device policy is skipped when its durable revision already
  matches; managed connection leases are refreshed only from a fresh
  session decision.
- The listener enables `set_tcp_nodelay`. Streaming acceptance measured ~40 ms
  visible-update batching without it (Nagle plus delayed ACK on small relayed
  frames), which distorted the 100 ms and 20 ms cadence profiles.
- Control replies are bounded to one MQTT message; a connection policy is
  limited to 1024 ACL entries and a control request body to 128 KiB.
- A usage event carries at most 128 `meter` lines and 16 KiB; a blocked set
  holds at most 4096 principals. A `block set` that would exceed the cap is
  refused instead of silently dropping an entry.
- Notification loss while Access is disconnected is repaired by the next
  snapshot; the broker never invents current state.

## Deployment

The broker image builds Mosquitto 2.1.4 from the pinned upstream release and
the plugin against the matching headers (`deploy/docker/mosquitto.Dockerfile`).
The patches in `deploy/mosquitto/patches/` ensure pending plugin ticks wake
the broker, deferred CONNECT distinguishes unavailable authority from rejected
credentials, and an ACL-denied outgoing message returns its QoS quota and
advances the queue. The listener keeps the existing address and TLS identity. External readiness requires the Access store, the Access MQTT session, a
completed policy reconciliation and a confirmed control ping. Epoch 5 changes
the topic grammar (it adds the Device `query`/`reply` pair and retires the Host
`.../live` relay); device credentials and URLs stay the same, so the cut is a
broker/plugin replacement plus the planned reconnect window.
