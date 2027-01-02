# WhaleRein App Server Protocol v1

[Overview](../README.md) · [Hub](../architecture/hub.md) ·
[DSH plugin](../architecture/dsh-plugin.md) · [Streaming](../streaming.md) ·
[Glossary](../glossary.md)

Status: **stable, version 1**. This document is the normative contract between a
WhaleRein Hub (the local Host) and a product-specific App Server plugin. It is
100% product-agnostic: DSH is the first implementation and OpenCode is the
second, but nothing in the wire format depends on either product's native event
names, services or session storage.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are to be interpreted
as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

Reference implementations:

- [`@whalerein/app-server-kit`](../../host/plugins/app-server-kit/) —
  zero-dependency Node.js/Bun library that implements the transport, handshake,
  runtime directory, fencing, idempotency, watch isolation and approval
  arbitration for a product.
- [`whalerein-hub-app-server`](../../host/adapters/app-server/) — product-agnostic
  Rust Hub adapter that consumes this protocol, parameterized by a `ProductSpec`.
- [`@whalerein/dsh-app-server`](../../host/plugins/dsh-app-server/README.md) —
  the DSH product implementation ("DSH" `ProductSpec` plus normalization in
  `src/projector.js`).
- [`@whalerein/opencode-app-server`](../../host/plugins/opencode-app-server/README.md) —
  the OpenCode product implementation: a native OpenCode plugin that normalizes
  OpenCode messages, parts and permission events into this protocol and ships
  as one self-contained plugin file (Appendix C.1).

## 1. Goals and principles

### 1.1 Primary principle: the computer works, the phone approves

The user keeps working in the agent's own terminal or desktop UI. WhaleRein adds
remote observation and remote decisions without changing how the agent is
launched or used: the phone sees live progress and can approve, answer, steer
and interrupt, competing fairly with the local UI. The protocol exists to carry
exactly that, from any agent.

### 1.2 One protocol, normalized at the source

A product plugin normalizes its native events into the conversation model of
section 8 **before** they cross the socket. Native event names, native payload
JSON, native sequence arithmetic, retry state and display heuristics never travel
over this protocol. The Hub is therefore a generic consumer: it maps this
protocol onto Host types once, and a new product only needs a plugin that emits
the same records.

This has two consequences that every implementation must preserve:

- A Hub built against this RFC does not need a product-specific code path to
  read history, live output, tool activity, notices, attachments, state,
  questions or approvals.
- Product-specific behavior that cannot be expressed generically is either a
  capability the product declines to advertise, or a product-owned value
  (projection id, source locator, runtime-directory name), never a new shape.

### 1.3 Capability negotiation over a stable base

Methods are named individually in `initialize.capabilities`. A client MUST NOT
call a method that is not advertised, and MUST treat a missing optional method as
absent rather than emulated. Capability names are method names; the vocabulary is
extensible by adding strings and MUST NOT be extended by changing a method's
meaning.

### 1.4 Fair, single-winner approvals

Every pending approval can be answered by the local UI or by any subscribed
remote client. The first valid decision wins; every other participant is told
immediately through `approval.changed`. Section 11 is normative.

### 1.5 Fail-closed identity and version checks

A Hub attaches only to the product, protocol version and projection it expects,
and fences all writes to one live process incarnation. A version, product or
projection mismatch is a hard failure, never a degraded session. A missing
fence is a parameter error; a stale fence is an incarnation error. Section 5 and
section 7 are normative.

### 1.6 Privacy by default

Conversation content, tool parameters, question text, approval reasons,
attachment bytes, credentials and tokens never enter logs or diagnostics.
Endpoints are owner-only. Section 12 is normative.

### 1.7 Non-goals

This RFC does not define the Hub-to-Access-to-client wire
([`proto/v1/WIRE.md`](../../proto/v1/WIRE.md)), client Core policy, the user
interface, or how a product stores sessions. It also does not standardize native
upload or streaming APIs: only the records and methods listed here cross the
socket.

## 2. Product model

### 2.1 Product

A **product** is one agent implementation (for example `dsh`). It is identified
by a stable lower-case key and a human label. One plugin process serves exactly
one product, one profile and one `incarnation_id`; it listens on one endpoint and
accepts many client connections.

### 2.2 Profile and identity

| Value | Lifetime | Meaning |
| --- | --- | --- |
| `product` | permanent | Stable product key, e.g. `dsh`. |
| `display_name` | permanent | Human label, e.g. `DSH`. |
| `projection` | protocol version | Normalized record projection id. For this RFC it MUST be `whalerein/app-server/v1`. |
| `profile` | durable | The product's own profile dimension (DSH: the DSH profile name; a terminal harness: the workspace label). Display-only key. |
| `profile_id` | durable | Stable identity of that profile: 32–64 lower-case hex characters. Survives process restarts. |
| `profile_dir` | durable | Absolute canonical directory that owns the profile identity. |
| `home_dir` | durable | Absolute canonical product home directory. Renamed from the DSH-only `dsh_home`, which version 1 does not send. |
| `incarnation_id` | per process | 32 lower-case hex characters, fresh for every plugin process start. The Hub adapter accepts exactly 32 hex characters and rejects anything else. |
| `server_version` | per build | Implementation version string (semver for shipped products). |

Rules:

- `profile_id` MUST be stable across restarts of the same profile and MUST NOT be
  derived from `incarnation_id`. Already-paired Agents depend on it.
- `incarnation_id` MUST change on every process start. Two live processes with
  the same `(product, profile_id)` are a conflict for the Hub, not a supported
  configuration.
- `profile_dir` and `home_dir` MUST be absolute, canonical (no symlinks) paths.
  A Hub that cannot canonicalize them MUST refuse to attach.
- The Hub builds its Agent label as `<display_name> · <profile>`; the plugin
  supplies the two halves and never formats the label itself.

### 2.3 Deriving profiles per product

The profile dimension MUST be chosen so that concurrently open windows of the
same product are distinct identities and never collide.

- **Product with a durable profile store (DSH).** `profile` is the product's
  profile name. `profile_id` is read from a durable write-once file inside the
  profile directory (`run/profile-id` in DSH). If the directory is not writable,
  the plugin falls back to the SHA-256 of the canonical profile path. DSH keeps
  this exact derivation so an upgraded plugin does not strand a paired Agent.
- **Terminal harness without a profile store.** The recommended derivation is
  `profile = <workspace directory name>` and
  `profile_id = sha256(product + "\0" + canonical_workspace_root)` (lower-case
  hex). Two terminal windows in different repositories then produce
  `OpenCode · whalerein` and `OpenCode · my-app` as independent Agents, and two
  windows in the same repository deliberately share one Agent.

A product plugin MUST document its own derivation in its README; the Hub treats
`profile` and `profile_id` as opaque values.

### 2.4 Multi-window concurrency

The design target is several windows of the same product running at once:

- Each live process binds its own endpoint and its own `incarnation_id`
  (section 3.3). Endpoint files never collide because the name contains both the
  profile hash and the incarnation hash.
- Two profiles are two Agents. They can stream, queue and approve in parallel
  without arbitration between them.
- Two live processes for the **same** `profile_id` are a Hub conflict: the Hub
  attaches to one confirmed-live incarnation, reports `conflict` and closes
  remote watches for that Agent. A plugin MUST NOT silently reuse another live
  process's endpoint, socket or pipe.
- A plugin restart replaces its endpoint and `incarnation_id` but keeps
  `profile_id`, so the Agent identity and its pairing survive.

### 2.5 Online semantics

The plugin lives in the agent's own host process and has no daemon of its own.
Therefore:

- The Agent is **online** exactly while a live plugin process serves an endpoint.
  Host exit means the Agent is offline.
- Going offline releases every watch and pending approval; clients fall back to
  their cached projection for browsing.
- A client SHOULD surface "start the corresponding Agent to bring this computer
  online" rather than a generic connection error.
- `ping` (section 4.6) is the liveness probe; an endpoint that refuses
  connections is dead and is cleaned up per section 3.4.

### 2.6 What a product must provide

A conforming product implementation supplies, outside the wire (in its own
configuration or in a `ProductSpec`-like structure):

1. `product`, `display_name`, `projection`, `server_version`.
2. runtime-directory names and environment overrides (section 3.1).
3. profile derivation and identity file handling (section 2.3).
4. the callable method set, the fenced-write set, the bulk allow-list and the
   idempotent-method set;
5. the watch channel descriptor used for backpressure collapsing (section 10.4);
6. any product error-code extensions (the shared table reserves `-32016` and
   `-32017` for create-placement failures; DSH maps its missing workspace and
   agent preset to them);
7. its projection implementation, which turns native events into section 8
   records and section 10 notifications.

## 3. Discovery and runtime directory

### 3.1 Runtime directory resolution

The runtime directory is a per-user, per-product directory that holds exactly the
live endpoints of running plugin processes.

Resolution order (first match wins):

1. The generic override `WHALEREIN_APP_SERVER_RUN_DIR`, when set to a non-empty
   value. It is resolved to an absolute path and used as the runtime directory
   itself: no product component is appended. It is shared by every product, so
   a machine that runs several products at once cannot use it to separate them.
2. The product's own override variables, in the order the product declares
   them. DSH declares `DSH_APP_SERVER_RUN_DIR` (compatibility; the integration
   harness uses it). Like the generic override it names the product-scoped
   directory itself, is resolved to an absolute path, and is ignored when unset
   or empty.
3. The platform default root, with the product directory `<runDirName>`
   appended:

| Platform | Default root | Resulting directory (DSH, `runDirName = dsh`) |
| --- | --- | --- |
| macOS | `~/.whalerein-as` | `~/.whalerein-as/dsh/` |
| Linux | `${XDG_RUNTIME_DIR:-$HOME/.cache}/whalerein-as` | `<root>/whalerein-as/dsh/` |
| Windows | `%LOCALAPPDATA%\whalerein-app-server\run` | `<root>\whalerein-app-server\run\dsh\` |

Only the macOS default places the directory directly under the home directory,
to stay below the 104-byte Unix-domain-socket path limit (Linux allows 108
bytes). A plugin MUST refuse to start when the resolved endpoint path would
exceed the platform limit.

The Linux root segment is `whalerein-as` with no leading dot; the former
`dsh-as` directories are legacy locations of section 3.5, not defaults. The
plugin and the Hub adapter MUST resolve the same directory from the same
inputs; they are separate processes and cannot negotiate it on the wire.

### 3.2 Directory and endpoint security

The runtime directory and its entries are a security boundary:

- The directory MUST be a real directory (not a symlink), owned by the running
  uid, with mode `0700`.
- A POSIX endpoint MUST be a socket, owned by the running uid, with mode `0600`.
- Those permissions are the peer check: the OS refuses a connection from any
  other uid, so a plugin enforces same-uid access through the owner-only
  directory and entry rather than by parsing peer credentials. A plugin MAY
  additionally verify the peer credential where its platform exposes it.
- A plugin MUST NOT follow symlinks anywhere in this resolution and MUST refuse
  to start if an existing path has the wrong type, owner or mode.
- The Hub adapter applies the same checks before connecting and skips entries
  that fail them.

### 3.3 Endpoint names

- POSIX: the endpoint file name is `<profileHash8>-<incarnation8>.sock`, where
  `profileHash8` is the first 8 lower-case hex characters of the SHA-256 of the
  canonical profile directory and `incarnation8` is the first 8 characters of
  `incarnation_id`.
- Windows: the plugin publishes a pointer file `<endpointId>.pipe` whose content
  is the full named-pipe path (`\\.\pipe\...`). `endpointId` is
  `<profileHash8>-<incarnation8>`. DSH uses the pipe base
  `\\.\pipe\dsh-app-server-`; the prefix is product-owned and is carried in the
  `ProductSpec`. The pipe, its pointer file and their directories are protected
  by an owner-only DACL.
- Loopback TCP (optional, plugin configuration only): `tcp://127.0.0.1:<port>`
  with an exclusive bind, plus a `<prefix>.token` file in the same directory
  (32 random bytes as lower-case hex plus `\n`, mode `0600`, created
  exclusively).

### 3.4 Dead endpoint cleanup

A crashed or `kill -9`ed agent leaves stale endpoints behind. Cleanup is
cooperative and defensive:

- **Adapter (discovery):** an endpoint whose connect probe fails with
  `ECONNREFUSED` is skipped silently; discovery keeps scanning. A pointer file
  whose pipe no longer exists is skipped.
- **Plugin (startup):** before binding, a plugin MAY clean the runtime
  directory. A plugin that does MUST:
  1. only consider entries whose type, owner uid and mode pass section 3.2;
  2. probe each candidate with a bounded connect (a few hundred milliseconds);
  3. unlink only same-uid, `0600`, non-symlink socket (or token/pointer) entries
     whose probe failed;
  4. re-`lstat` and compare `(device, inode)` immediately before unlinking, so a
     process that bound the path between probe and unlink is not killed;
  5. never throw: cleanup is best effort and a failure leaves the directory
     untouched. On Windows, pointer cleanup goes through the DACL-verifying
     helper, never a raw unlink.
- A plugin MUST NOT remove a live endpoint, another uid's entry, a directory, a
  symlink or anything whose mode/owner cannot be proven.

### 3.5 Transitional compatibility

The Hub adapter additionally scans the product's legacy runtime directories so
an endpoint published by a pre-upgrade plugin version that still speaks this
protocol remains attachable during the transition. For DSH those are
`~/.dsh-as/` (macOS), `${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as/` (Linux) and
`%LOCALAPPDATA%\dsh-app-server\run\` (Windows). Legacy endpoints pass the same
directory/socket security checks, handshake validation and fencing as current
ones; a legacy endpoint that speaks a pre-v1 handshake is rejected, never
degraded. New products MUST NOT rely on this mechanism and a plugin MUST NOT
publish new endpoints there: the legacy directories are discovery-only and the
kit exposes them separately (`legacyRuntimeDirectories`).

### 3.6 Installation and health (Hub-side)

Discovery is paired with an install/health state machine. It is not part of the
wire, but clients and product owners depend on its names and rules, so version 1
fixes them:

| State | Meaning | Offered action |
| --- | --- | --- |
| `missing` | The plugin package is not installed for this profile. | Install |
| `update` | Installed, but its manifest version differs from the version bundled with this Hub build (even when the protocol key still matches). | Update (repair) |
| `restart` | Installed and compatible, but no live process serves this profile yet, or a running process predates the last install/repair. | Restart the product (no install action required) |
| `unhealthy` | A live process serves the profile but does not advertise the product's ready capability (`session.list` for DSH), or its package files cannot be resolved. | Repair |
| `conflict` | A legacy plugin package is also installed, or two live processes serve the same `profile_id`. | Repair / quit the duplicate |
| `ready` | A live process serves the profile and advertises the ready capability. | — |

A health result also carries the `bundled_version`, the `installed_version` and
the `running_version` (the handshake `server_version`), plus a `repairable`
flag that decides whether an install/repair action is offered and an optional
redacted `detail` string, so the UI can explain the state. Rules:

- An installed package is compatible only when its manifest protocol key equals
  `1` **and** its package version equals the version bundled with the Hub.
  Version equality is required because a stale package may speak the same wire
  while lacking fixes; a mismatch reports `update`, and repair reinstalls the
  bundled package.
- A handshake that identifies a different product, protocol version or
  projection is rejected at attach, so a stale plugin can never be presented as
  ready (section 5.4).
- Installing or repairing while the product is running records a restart
  requirement; the running incarnation is reported as `restart` until the
  product is restarted.

## 4. Transport and framing

### 4.1 Framing

- Full-duplex NDJSON over a byte stream: one JSON object per frame, terminated
  by a single `\n` (LF). UTF-8 only. No batch arrays, no `Content-Length`, no
  half-close, no application fragmentation.
- The maximum frame size is **8 MiB (8,388,608 bytes) before the trailing
  newline.** A partial line that would exceed it is answered with
  `-32013 limit_exceeded` and the connection is closed.
- A malformed JSON frame or invalid UTF-8 is `-32600 invalid_request` with
  `id: null`; the connection MAY be closed.
- A blank or whitespace-only line is malformed JSON, not framing noise: it is
  answered with `-32600 invalid_request` (`id: null`) like any other malformed
  frame. A conforming client MUST NOT send blank lines.

### 4.2 JSON-RPC envelopes

Requests, responses and notifications use JSON-RPC 2.0:

```json
{"jsonrpc":"2.0","id":1,"method":"session.list","params":{}}
{"jsonrpc":"2.0","id":1,"result":{}}
{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"invalid_params"}}
{"jsonrpc":"2.0","method":"live.delta","params":{}}
```

- A present `id` MUST be a finite JSON number or a string of at most **256
  UTF-8 bytes**. A `null` id is answered with `id: null`. Any other id
  (boolean, object, array, oversized string) is `-32600` with `id: null`.
- `params` absent means `{}`. A non-object `params` is `-32602` when a
  correlated `id` is present and is otherwise dropped.
- The server sends notifications for methods of section 10. A client MUST NOT
  send JSON-RPC notifications; every client frame is a request in this RFC.
  The server never replies to a client frame without a correlated `id`.
- Error responses use the code table of section 6. A `result` of `null` is a
  valid success value only where this RFC says so; errors are never encoded as
  `result`.

### 4.3 Limits and backpressure

A plugin MUST enforce at least these bounds (a product may lower them, not
remove them):

| Limit | Value |
| --- | --- |
| Frame size before `\n` | 8 MiB |
| Concurrent connections | 32 per process |
| Concurrent in-flight requests per connection | 64 |
| Pending output bytes per connection | 16 MiB (2 × frame limit) |
| Queued output frames per connection | 1024 |
| Queued frames per watch | 256 |
| Handshake timeout | 5 000 ms |

Backpressure rules:

- Control responses (any non-watch frame) MUST NOT be dropped. When the output
  queue is full, queued **watch** frames are discarded first and collapsed into
  one `session.gap` for that client (section 10.4).
- An oversized result that cannot be represented is answered with
  `-32015 response_too_large`, keeping request correlation; a single frame that
  exceeds the frame limit must not tear down unrelated requests.
- A per-watch queue overflow, a re-queued already-gapped watch, or an oversized
  watch frame collapses **that watch only** into one `session.gap`. Other
  watches and other clients are unaffected.
- Exceeding the in-flight request cap answers `-32013 limit_exceeded` (without
  tearing down the connection).

### 4.4 Connection lifecycle

- Before `initialize` completes, a request other than `initialize` is
  `-32600`; notifications are dropped silently (including an `initialize`
  notification, which does not complete the handshake).
- A second `initialize` on an initialized connection is `-32600`.
- A connection that does not complete `initialize` within 5 s is destroyed.
- Each connection owns one cancellation scope, aborted when the socket closes.
  Closing one connection MUST release only that connection's watches, activity
  watches, approval subscriptions, attachment handles, waits and bulk
  transfers. It MUST NOT disturb any other client.
- `session.wait` and `question.answer` additionally create per-client handles
  that `session.cancel_wait` and `question.abort_answer` can abort on the same
  connection.

### 4.5 Bulk transfers (`rpc.bulk.*`)

Bulk staging transports JSON payloads too large for one frame. It is advertised
by the `rpc.bulk` capability.

| Method | Params | Result |
| --- | --- | --- |
| `bulk.open` | `{method, size}` | `{id}` |
| `bulk.write` | `{id, offset, data}` (base64) | `{offset}` |
| `bulk.exec` | `{method, params}` or `{id}` | `{result}` or `{id, size}` |
| `bulk.read` | `{id, offset}` | `{data}` (base64) |
| `bulk.close` | `{id}` | `{ok:true}` |

Rules:

- Chunks are **2 MiB** of decoded bytes. `bulk.write` offsets are sequential and
  exact: offset, decoded length and canonical base64 are all validated.
- Inline results up to 4 MiB (`frame limit / 2`) are returned directly. A larger
  result is returned as `{id, size}` and read back in 2 MiB chunks.
- A connection may hold at most 4 transfers. A process shares a 100 MiB staging
  quota across connections (default; a product may lower it). A transfer that is
  idle for 60 s is released. Disconnect and `bulk.close` release immediately.
- Only the product's bulk allow-list may go through `bulk.exec`. DSH advertises
  `session.state`, `session.send`, `queue.read`, `queue.update`. A disallowed
  method is `-32602`. Fencing, capability checks and idempotency apply exactly
  as on the direct path.
- The shipped kit advertises `rpc.bulk` for every product, so a product whose
  allow-list is empty still accepts `bulk.*` envelopes and rejects every
  `bulk.exec` method with `-32602`. A client knows which methods are
  bulk-eligible from its product configuration, not from the wire.
- A staged reply larger than the quota is `-32015 response_too_large`.
- `session.send` stays bulk-eligible because one submission can carry inline
  image bytes. The additive `staged_file` and `remote_ref` parts of section
  8.13 are metadata-only: they name a Host-side path and never carry file
  bytes, so large local files travel through the Host staging directory
  instead of a bulk transfer. `commands.list` results are small and are never
  bulk-eligible.

### 4.6 Ping

`ping` with `{}` returns `{ok:true, incarnation_id, uptime_ms}`. It is a
liveness probe only: not fenced, not an application keepalive, and not available
before `initialize`.

### 4.7 Loopback TCP

TCP is opt-in (plugin configuration) and is never advertised implicitly. The
token file of section 3.3 is the only credential; the client MUST pass its
content as `initialize.auth_token`. The server compares it in constant time,
closes the connection on failure, and never logs it. Everything else in this RFC
is transport-independent: Unix socket, Windows pipe and loopback TCP MUST
produce identical handshakes, frames and behavior.

## 5. Handshake

### 5.1 Request

`initialize`, as the first request on every connection:

```json
{
  "protocol_version": 1,
  "client": {"name": "WhaleRein Hub", "version": "0.1.0"},
  "auth_token": "<only for loopback TCP>"
}
```

| Field | Type | Rules |
| --- | --- | --- |
| `protocol_version` | integer | Required; MUST equal `1`. |
| `client.name` | string | Required, non-empty. |
| `client.version` | string | Required, non-empty. |
| `auth_token` | string | Required only for loopback TCP. |

### 5.2 Result

The result MUST contain all of the following fields:

```json
{
  "protocol_version": 1,
  "server_version": "0.1.0",
  "product": "dsh",
  "display_name": "DSH",
  "projection": "whalerein/app-server/v1",
  "profile": "web",
  "profile_id": "<32-64 lower-case hex>",
  "profile_dir": "/abs/path",
  "home_dir": "/abs/path",
  "incarnation_id": "<32 lower-case hex>",
  "capabilities": ["session.list", "session.history", "session.watch", "..."],
  "features": {
    "live_text": true,
    "live_reasoning": true,
    "tool_activity": true,
    "conversation_notices": true,
    "attachments": true
  }
}
```

`capabilities` lists the callable method names (section 5.5) and may carry
additional non-method tokens. Bulk transfers need only the `rpc.bulk` token: the
`bulk.*` method names are not listed, and `initialize`/`ping` are never
advertised because every client may call them.

`server_version` is the version of the plugin implementation and is required.
When a product can detect the version of the host application it is embedded in
(DSH reports the DSH runtime version), it SHOULD also include the optional,
additive `product_version` field; it never substitutes for `server_version` and
a client treats it as diagnostics.

`features` is a summary for user-interface decisions, not a substitute for
capabilities:

| Feature | Meaning |
| --- | --- |
| `live_text` | The product emits `live.delta` for assistant text. |
| `live_reasoning` | The product emits `live.delta` with `kind:"reasoning"`. |
| `tool_activity` | History and live records carry `tool_activity` blocks. |
| `conversation_notices` | History records carry `notice` blocks. |
| `attachments` | `attachment.*` is advertised and records may carry attachments. |

`features` MUST contain all five keys above; a product that does not support
a feature reports `false` for it. Additional result fields MAY be present (for
example `pid`, `started_at_unix_ms`, or a product-native version alias such as
DSH's `dsh_version`, which duplicates `product_version`). Clients MUST ignore
unknown fields.

### 5.3 Server-side validation

- `protocol_version` missing, non-integer or not `1` → `-32011
  protocol_mismatch` (with `data.protocol_version` when known) and close the
  connection.
- `client` missing, not an object, or either member empty/non-string →
  `-32602`.
- Loopback TCP with a missing or wrong `auth_token` → `-32600` and close.
- After a successful `initialize`, the server MUST treat the connection's
  `expected_incarnation_id` fence value as the returned `incarnation_id`.

### 5.4 Client-side validation (strict)

A Hub MUST fail the attach — and close the connection — unless **all** of the
following hold:

1. `protocol_version` is exactly `1`; anything else is a protocol mismatch.
2. `product` is present, non-empty and equal to the product the Hub expects for
   this candidate; a missing or different product is a mismatch.
3. `projection` is exactly `whalerein/app-server/v1`. Unknown future
   projections are a mismatch: a Hub does not guess at an unknown projection.
4. `display_name`, `profile`, `profile_id`, `profile_dir`, `home_dir` and
   `incarnation_id` are present and well formed (section 2.2); `profile_dir`
   and `home_dir` are canonical absolute paths and, where the Hub already
   knows the expected product home, match it; `incarnation_id` has the
   documented shape.
5. `capabilities` is an array of strings and `features` is an object. Unknown
   strings and fields are ignored (section 13), not errors.

A Hub MUST NOT accept an implementation that omits `product`, `display_name`,
`home_dir` or `projection`, even if `protocol_version` is `1`: those fields are
mandatory in version 1, so their absence identifies a pre-standard build.
DSH's Hub adapter additionally requires an `incarnation_id` of exactly 32 hex
characters (a product MUST emit lower-case), an optional `product_version` that
is non-empty when present, and `profile`/`profile_id` values accepted by the
product spec's validator. A handshake from a pre-v1 build cannot deserialize
into the version-1 shape at all, so it is rejected rather than partially
trusted.

### 5.5 Capabilities and features

- `capabilities` MUST contain the exact method name of every callable method
  except `initialize`, `ping` and the `bulk.*` methods. Bulk staging is
  advertised by the `rpc.bulk` token alone; the kit adds that token
  automatically. A client MUST treat capabilities as the only authority for
  whether a method may be called.
- The following additional tokens are recognized. They gate finer features and
  MAY also appear; a client MUST ignore tokens it does not know:

| Token | Meaning |
| --- | --- |
| `rpc.bulk` | Bulk staging is available. |
| `session.wait_ids` | `session.wait`/`session.cancel_wait` support independently scoped waits. |
| `session.history_forward` | `session.history` accepts `after_seq` for forward repair. |
| `session.history_before_seq` | `session.history` accepts `before_seq` for an older-page bound. |
| `question.answer_admission` | `question.answer` accepts `admission_receipt`. |
| `question.list_stamp` | `question.list` returns a collection stamp. |
| `question.content` | `question.content` chunked detail is available. |
| `session.send.staged_file` | `session.send` accepts `staged_file` content parts. |
| `session.send.remote_ref` | `session.send` accepts `remote_ref` content parts. |

- Coarse group tokens (for example `session`, `model`, `queue`, `question`,
  `attachment`, `approval`) carry no meaning in this RFC.
  Current plugins also emit them when the corresponding group has bound
  methods (DSH emits `session`, `model`, `question`, `attachment` and
  `approval` when applicable). They MAY be present and clients MUST ignore
  them; the method-name list is authoritative.
- The two `session.send.*` part tokens gate the additive content parts of
  section 8.13, which are not part of the baseline `session.send` contract.
  A product that accepts a part type advertises the matching token; a product
  that does not MUST reject a submission carrying that part with `-32602`
  (section 8.13) and MUST NOT drop it. A client MUST NOT send a gated part to a
  product that did not advertise the token.

## 6. Errors

Errors use the JSON-RPC error object with a stable numeric `code`, a short
fixed `message`, and optional `data`. Error `message` text is for humans and MUST
NOT carry conversation content, paths, prompts, tool parameters or tokens.

| Code | Name | Meaning |
| --- | --- | --- |
| `-32600` | `invalid_request` | Malformed frame, bad id, pre-init request, duplicate `initialize`, failed bearer. |
| `-32601` | `method_not_found` | Method is not part of this product's vocabulary. |
| `-32602` | `invalid_params` | Wrong shape, missing fence on a fenced method, invalid content/cursor/offset. |
| `-32001` | `unsupported_capability` | Method is known but not callable in this profile (feature detection declined). |
| `-32002` | `not_found` | Session, item, handle, transfer or approval does not exist (or no longer does). |
| `-32003` | `already_resolved` | Approval/question was already settled; the stored receipt is authoritative. |
| `-32004` | `expired` | Approval/question/attachment handle expired. |
| `-32005` | `guard_mismatch` / `version_mismatch` | A guard, version, cursor, inventory fingerprint or idempotency digest no longer matches. |
| `-32010` | `incarnation_mismatch` | `expected_incarnation_id` names a different live process. |
| `-32011` | `protocol_mismatch` | `protocol_version` mismatch at handshake. |
| `-32012` | `unavailable` | The product cannot serve this right now; outcome is not definite. |
| `-32013` | `limit_exceeded` | A connection, transfer, watch, handle or wait bound was hit. |
| `-32014` | `unauthorized` | The connection/token is not authorized. |
| `-32015` | `response_too_large` | The result cannot be represented within the page/bulk/frame budget. |
| `-32016` | `create_workspace_not_found` | Reserved create-placement code: the requested workspace does not exist (DSH uses it). |
| `-32017` | `create_preset_not_found` | Reserved create-placement code: the requested agent preset does not exist (DSH uses it). |

Rules:

- A client MUST NOT treat an unknown code as success; it maps it to an internal
  failure and MAY disconnect.
- Errors are terminal for that request. An uncertain native outcome is **not** an
  error: it is a successful result with an explicit `unknown`/uncertain state
  (for example `session.send` → `{"outcome":"unknown"}`).
- A duplicate decision/answer is `already_resolved` (or an `already_resolved`
  outcome) with the stored terminal receipt, never a fabricated second effect.

## 7. Fencing and idempotency

### 7.1 `expected_incarnation_id` (mandatory fencing)

Every mutating method MUST be called with `expected_incarnation_id`, set to the
`incarnation_id` from `initialize`:

`session.create`, `session.fork`, `session.send`, `session.cancel`,
`session.wait`, `session.cancel_wait`, `model.select`, `queue.update`,
`approval.decide`, `question.answer`, `question.cancel`,
`question.abort_answer`.

- Absent (`undefined`) → `-32602 invalid_params`.
- Present but different from the live `incarnation_id` → `-32010
  incarnation_mismatch`. This includes `null` and non-string values: the field
  is either the exact live incarnation or a mismatch. No `data` members are
  guaranteed; a client MUST NOT rely on diagnostics there.
- The fence is checked before any side effect, including on a replayed
  idempotent request.
- Read methods are not fenced. `ping` is not fenced.

A plugin MUST NOT accept a missing fence "for compatibility": a write that
cannot be fenced cannot be safely routed to one process incarnation.

### 7.2 `client_request_id` (idempotent writes)

`client_request_id` is an optional string of 1–128 UTF-8 bytes that identifies
one logical mutation across client retries. In version 1 the server MUST honor
it on `session.send`; a product MAY honor it on other mutating methods and MUST
ignore it where unsupported.

Contract:

- **Scope** is the server incarnation. Ids are meaningless after a restart
  (`incarnation_id` changed).
- **Digest** is a hash of the method plus the request payload with
  `client_request_id` removed. Reusing one id for a different method or payload
  is therefore a digest mismatch, not a second cache entry.
- Same id with the same digest inside the TTL returns the cached result with
  `"replayed": true` (object results only) and performs no second side effect.
- Same id with a different digest is `-32005 guard_mismatch` with
  `data.reason: "client_request_id_reused"`.
- Only definite results are cached. For `session.send` that means
  `{"outcome":"accepted"}`. Error replies and `{"outcome":"unknown"}` are never
  cached: a retry after an uncertain outcome re-executes and may still return
  uncertain.
- TTL is 10 minutes; the table holds at most 1024 entries per incarnation, with
  least-recently-used eviction. Expiry re-executes.
- Fencing and capability checks still run on a replay.
- Concurrent duplicates of the same id and digest coalesce onto one execution
  and both callers receive the same result.
- Absent `client_request_id` means no deduplication; a client MUST NOT blind
  retry a write that it did not label.

## 8. Data model

All JSON is compact camelCase-free: every field name in this section is exactly
as written, and enum values are lower-case snake_case unless stated otherwise.
Fields marked optional are omitted when absent. Unknown fields MUST be ignored
by clients (section 13).

### 8.1 `Message`

A committed conversation item in one History View.

```json
{
  "message_id": "msg-1",
  "role": "assistant",
  "authored_at_unix_ms": 1730000000000,
  "text": "The tests pass.",
  "origin_attempt": "attempt-1",
  "delivery_id": "submission-7",
  "blocks": [{"type": "text", "text": "The tests pass."}]
}
```

| Field | Type | Rules |
| --- | --- | --- |
| `message_id` | string | Stable within the session/projection; unique per message. |
| `role` | enum | `user`, `assistant`, `tool` or `notice`. |
| `authored_at_unix_ms` | integer | Source authoring time; clamped to `>= 0`; `0` when unknown. |
| `text` | string | Display fallback; MAY be empty. `blocks` is authoritative when present. |
| `blocks` | array | Ordered `HistoryBlock`s; omitted when empty. |
| `origin_attempt` | string | Optional. The Attempt that committed this message. Absent for user/notice rows and for interrupted assistant messages. |
| `delivery_id` | string | Optional. The submission identity that produced this message. Only needed when the product separates it from `message_id`; when present on a user message it MUST equal the `message_id` returned by `session.send` for that submission. DSH folds the submission identity into `message_id` and sets `delivery_id` to the same value on user messages (it is omitted when the source recorded no submission identity). |

When `blocks` is empty or absent, a client renders `text` as one Text block.
When the source knows only that content existed but cannot show it, it emits a
`notice` block instead of inventing text.

### 8.2 `HistoryBlock`

Tagged by `type`.

```json
{"type":"text","text":"..."}
{"type":"reasoning","text":"..."}
{"type":"tool_activity","call_id":"call-1","name":"Bash","summary":"cargo test","stages":["preparation","settlement"],"result":[{"type":"text","text":"ok"}],"outcome":"succeeded"}
{"type":"notice","category":"retry","state":"scheduled","summary":"Model request retry scheduled"}
{"type":"attachment","media_type":"image/png","name":"shot.png","size":9,"available":true,"native":{"attachment_id":"sha256:...","media_type":"image/png","width":1,"height":1,"bytes":9,"name":"shot.png"}}
```

| `type` | Fields |
| --- | --- |
| `text` | `text` |
| `reasoning` | `text` |
| `tool_activity` | `call_id`, `name`, `summary?`, `progress?`, `stages?`, `result?`, `outcome`, `failure_code?`, `questions?` |
| `notice` | `category`, `state`, `summary?` |
| `attachment` | `media_type`, `name`, `size`, `available`, `native` (`null` when unavailable) |

Ordering inside `blocks` is source order and is meaningful. The protocol does
not require a product to bound block text, but a product that truncates MUST
append an `omission`/`unsupported_content` notice rather than silently cutting
content (section 8.4).

`stages`, `result` and `questions` are omitted when empty rather than sent as
empty arrays. `outcome` is always present.

### 8.3 `ToolActivity`

| Field | Type | Rules |
| --- | --- | --- |
| `call_id` | string | The source call identity; stable across its preparation/settlement records. |
| `name` | string | Tool or activity name. Products SHOULD normalize to a stable label. |
| `summary` | string | Optional display-safe one-line summary (bounded, sanitized; never raw arguments). |
| `progress` | string | Optional display-safe progress text. |
| `stages` | array | Optional. Ordered subset of `preparation`, `execution`, `progress`, `settlement`; omitted when empty. |
| `result` | array | Optional. Ordered result parts: `{"type":"text","text":...}` or `{"type":"attachment", <AttachmentContent>}`; omitted when empty. |
| `outcome` | enum | `unspecified`, `succeeded`, `failed`, `interrupted`, `unknown`. |
| `failure_code` | string | Optional stable code, e.g. `tool_error`. |
| `questions` | array | Optional `ToolQuestionPrompt`s extracted from the call; omitted when empty. |

A single conversation turn MAY produce several messages (tool rows, notices),
but a merged Turn Activity record MAY also carry several `tool_activity` blocks.
Both are valid; clients render blocks in order.

`ToolQuestionPrompt`:

```json
{"id":"q1","question":"Pick one","header":"Choice","options":["a","b"],"multi_select":false}
```

`question`, `id` and `multi_select` are always present; `header` and `options`
are omitted when the source has none. `options` are display labels only (plain
strings, not objects — the object form of section 8.9 applies to the live
question inventory). The protocol bounds prompts, and a product is never
required to forward questions that are not display-safe. DSH applies: 32
prompts, 32 KiB total prompt bytes, 128-byte id, 4 KiB question text, 256-byte
header and option label, and 16 options per prompt.

### 8.4 `Notice`

| Field | Type | Rules |
| --- | --- | --- |
| `category` | enum | `unspecified`, `retry`, `max_output`, `compaction`, `command`, `context`, `omission`, `unsupported_content`, `turn`. |
| `state` | enum | `unspecified`, `scheduled`, `started`, `cancelled`, `completed`, `failed`, `reached`. |
| `summary` | string | Optional fixed, display-safe summary. |

A notice is a safe projection of source context that is not user conversation
content. Source context bodies MUST never be projected as user or assistant
text; they become a `context`/`omission` notice with a fixed label, or they are
dropped. `omission` and `unsupported_content` notices are how a product reports
"something existed but this projection cannot show it".

### 8.5 `Attachment`

`AttachmentContent` (inside a block or tool result):

```json
{
  "media_type": "image/png",
  "name": "shot.png",
  "size": 9,
  "available": true,
  "native": {
    "attachment_id": "sha256:<64 lower-case hex>",
    "media_type": "image/png",
    "width": 1,
    "height": 1,
    "bytes": 9,
    "name": "shot.png"
  }
}
```

- `size` is the source-declared byte size, `0` when unknown.
- `available` is `false` when there is no usable native reference; the metadata
  still renders.
- `native` is the source handle used by `attachment.open`. Bytes never travel in
  a history record. It is `null` when there is no usable source handle, which
  also makes `available` false.
- `media_type` MUST be a valid lower-case media type; products SHOULD default a
  generic file to `application/octet-stream` rather than invent a type.
- `name` is display-safe (no path separators, control characters stripped,
  bounded). The native name, if different, is for the source only.

### 8.6 `SessionSummary`

The normalized inventory row; `session.list` returns only this shape.

```json
{
  "session_id": "s-1",
  "title": "Fix the parser",
  "cwd": "/repo",
  "updated_at_unix_ms": 1730000000000,
  "running": false,
  "queued_prompts": 0,
  "archived": false,
  "needs_confirmation": false
}
```

- `title` MAY be empty; clients fall back to a placeholder.
- `cwd` is optional and display-only; it MUST NOT be treated as a filesystem
  capability.
- `archived` is a source fact, not deletion: archived sessions stay listed and
  a client may hide them by default.
- `needs_confirmation` reflects pending approvals or questions **known at list
  time**; it is a hint. The authoritative state is `approval.list` and
  `question.list`.

### 8.7 Session state and wait state

`session.state` result:

```json
{"state":{"running":false,"active":true,"turn_id":"7","phase":"idle"}}
```

- `phase` MUST be `running` while a turn is executing, `idle` while the session
  is loaded but not running, and `inactive` when the source cannot observe it.
- `turn_id` is optional, source-defined and opaque.
- `running`, `active` and `phase` MUST agree.

`WaitState` (used by `session.wait_state` and by `session.wait`):

```json
{"state":{"active":true,"running":true,"queue_available":true,"pending_input":["approval"]}}
```

`pending_input` is an ordered set of `approval`, `question`, `other`. It is
evidenced pending input, never a guess: a product reports `approval` only for an
approval it currently exposes, and `question` only for an answerable question.
`queue_available` is true only while the source can observe the session's
pending queue at all (a cold session reports false even when it has no queued
prompts). A normalized wait state MUST include every pending input the plugin
itself brokers: DSH adds `approval` for an approval the App Server arbitration
holds and `question` for an answerable question from the normalized inventory,
because the native local wait state only reports in-flight native requests.
Unknown native pending-input kinds degrade to `other`, and duplicates are
removed.

### 8.8 Queue

```json
{"items":[{"id":"q-1","rpcId":"submission-7","placement":"queued","content":[{"type":"text","text":"hi"}]}],"version":"<64 lower-case hex>","running":true}
```

- `items` are pending prompt occurrences in source order.
- `id` is the occurrence identity; `rpcId` is the delivery/submission identity
  (the same value returned as `message_id` by the sending `session.send`). The
  field name `rpcId` is retained from the shipped DSH queue path; it is the only
  camelCase field in this RFC and products MUST use this exact spelling.
  `rpcId` is omitted for an occurrence that has no submission identity.
- `placement` is `queued`, `steering`, `context` or an unknown string.
- `content` is an array of source content parts; only display-safe text should
  be rendered. An item without a delivery identity is not remotely editable and
  a product MUST present its content as unavailable rather than raw.
- `version` is an opaque equality token for the queue snapshot (DSH uses the
  SHA-256 hex of the encoded queue, without a prefix; clients MUST NOT parse
  it). Mutations pass the last seen `version` as `expected_version`; a mismatch
  is `-32005`.
- `running` tells whether a turn is in progress (promotion is only meaningful
  then).

Only user-submitted occurrences are remotely editable. System, producer or
context items MUST be rejected with `-32005` rather than rewritten.

### 8.9 Question

```json
{
  "question_id": "qid-1",
  "session_id": "s-1",
  "call_id": "call-1",
  "source_epoch": "epoch-1",
  "answerable": true,
  "guard": "<opaque equality guard>",
  "version": 3,
  "state": "open",
  "questions": [
    {
      "id": "q1",
      "question": "Which branch?",
      "header": "Branch",
      "options": [{"label": "main", "description": null}],
      "multi_select": false
    }
  ],
  "expires_at_unix_ms": 1730000000000
}
```

- `question_id` is an opaque public identity; products may encode it, clients
  never parse it.
- `state` is `open`, `continued` or `reply_queued` (a queued reply is visible
  but not yet answerable).
- `answerable` says whether an answer can be accepted right now; a client MUST
  use it rather than assume.
- `guard` binds the answer to the observed native owner and version. It is
  rechecked on every answer and on every `question.content` chunk. It is an
  opaque string (DSH uses a bare SHA-256 hex digest); clients compare it and
  never parse it.
- `version` is the source owner generation; a replaced owner advances it.
- `questions[]` is the batch, in order. Each item carries `id`, `question`,
  `multi_select`, optional `header` and `detail`, an optional `options` array of
  `{"label","description"?}` objects (object form, unlike the display-only
  string labels inside a history `tool_activity` block), and an optional
  product-defined `intent`.
- `expires_at_unix_ms` is optional; DSH's current question inventory does not
  set it.
- When detail is deferred, the item carries
  `"content":{"serialized_bytes":N,"minimum_wire_bytes":M}` instead of the full
  `questions` detail, fetched through `question.content`. `minimum_wire_bytes`
  is a lower bound for the bytes guaranteed to reach a remote client, so a
  relay can reject a page before taking a source claim.

Collection stamp (`question.list`): `{"observation_epoch":"...","revision":0}`.
`observation_epoch` changes when the collection is renewed; `revision` advances
monotonically on any change to the answerable inventory inside one epoch;
`answerable` and `guard` changes count. Clients discard partial pages across
stamp changes.

### 8.10 Approval

```json
{
  "approval_id": "ap-1",
  "session_id": "s-1",
  "tool_name": "Bash",
  "call_id": "call-1",
  "reason": "Run tests",
  "audit_id": "audit-1",
  "guard": "<opaque equality guard>",
  "version": 1,
  "created_at_unix_ms": 1730000000000,
  "expires_at_unix_ms": 1730000300000
}
```

- `tool_name` and `call_id` are display/identity metadata; `reason` is a short
  display summary of the requested action, not tool parameters.
- `guard` and `version` are the CAS pair for `approval.decide`. `guard` is an
  opaque string (DSH uses a random 32-hex token); clients compare it and never
  parse it.
- `audit_id` is optional and source-defined.
- `turn_id` is optional. DSH does not currently populate it; a client MUST NOT
  require it.
- Approvals are per session and per native request; they are never merged.

### 8.11 Model

`Selection` (used by `model.list`, `model.read`, `model.select` and the catalog
default):

```json
{"provider":"anthropic","model":"claude-x","effort":"high"}
```

`provider` identifies the catalog group, `model` the model id inside it, and
`effort` (the product's reasoning effort) is optional. A product normalizes its
native field name to `effort` on the wire; DSH maps its `reasoningEffort` here.

`model.list` result (native-neutral catalog):

```json
{
  "groups": [
    {
      "id": "anthropic",
      "name": "Anthropic",
      "models": [
        {
          "id": "claude-x",
          "name": "Claude X",
          "reasoning": {
            "efforts": [{"id": "low"}, {"id": "high"}],
            "defaultEffort": "high"
          }
        }
      ]
    }
  ],
  "default_selection": {"provider":"anthropic","model":"claude-x","effort":"high"},
  "failures": [{"id": "openai", "name": "OpenAI", "code": "unavailable"}],
  "effect_scope": "session_and_source_default_attempt",
  "complete": true
}
```

- `groups[].id` is the provider key and `groups[].name` and `models[].name` are
  the display labels; there is no separate `label` field.
- `models[].reasoning` is optional and carries the supported efforts as
  objects (`[{"id": ...}]`, ordered) plus an optional `defaultEffort`. A model
  without a reasoning catalog simply omits the member.
- `default_selection` is the catalog's default session selection, or `null`
  when the catalog has no default.
- `failures` lists catalog providers that could not be read this time, with the
  display `name` and an optional stable `code` (DSH reports
  `"code":"unavailable"` for every current failure).
- `complete` is `true` only when `failures` is empty; otherwise the catalog is
  partial and a client keeps the groups it already showed.
- `effect_scope` is opaque to clients and echoed by `model.select`.
- Params are a JSON object; version 1 ignores their content. (DSH ignores all
  params; the Hub happens to send `session_id`.)

`model.read` result:

```json
{
  "pending": null,
  "last_used": {"provider":"anthropic","model":"claude-x","effort":"high"},
  "default_selection": {"provider":"anthropic","model":"claude-x","effort":"high"},
  "default_is_fallback": false,
  "next": {"provider":"anthropic","model":"claude-x","effort":"high"},
  "pending_known": false
}
```

Every selection member may be `null`:

- `next` is the source's session selection for the next turn (`null` when the
  session has no explicit selection).
- `last_used` is the selection of the last observed turn (`null` when the
  source cannot report it).
- `pending` is `next` when `next` and `last_used` are not equal (a selection
  change the source has not yet confirmed with a completed turn), else `null`.
- `pending_known` is `false` only when `next` and `last_used` are both present
  and equal; otherwise it is `true`. It is therefore `true` in the fallback
  case where `next` is `null` even though `pending` is also `null` there.
- `default_selection` is the catalog default and may be `null`.
- `default_is_fallback` is `true` when `next` is `null`, meaning the session
  will use the catalog/default selection rather than an explicit one.

`model.select` params are a `Selection` plus `session_id` and
`expected_incarnation_id`. Result:

```json
{"selected":{"provider":"anthropic","model":"claude-x","effort":"high"},"effect_scope":"session_and_source_default_attempt","default_persistence":"unconfirmed"}
```

`default_persistence` currently has exactly one value, `"unconfirmed"`: the
source accepted the session selection but persistence of a new product default
is asynchronous and unconfirmed.

### 8.12 Session activity

`session.activity` carries `kind`:

- `turn_started` — a turn began; the session is running.
- `turn_ended` — a turn boundary was observed; `committed` says whether the
  source reported a successful committed turn. This is a hint for attention
  routing; the authoritative outcome is `live.ended` on the session watch.
- `questions_changed` — the answerable question inventory changed.

### 8.13 Content parts for `session.send`

`content` is a string (shorthand for one text part) or an array of parts;
`attachments` is an optional array of extra parts appended after `content`.

```json
{"type":"text","text":"hello"}
{"type":"image","data":"<base64>","mediaType":"image/png","name":"shot.png"}
{"type":"file","receiptId":"<source upload receipt>"}
{"type":"staged_file","path":"<absolute Host staging path>","mediaType":"application/pdf","name":"report.pdf"}
{"type":"remote_ref","path":"<canonical Host path>","kind":"file"}
{"type":"remote_ref","path":"<canonical Host path>","kind":"directory"}
```

- At least one non-text part, or at least one non-blank text part, is required;
  empty content is `-32602`.
- A product that does not accept a part type MUST reject the request with
  `-32602` rather than silently dropping the part.
- `receiptId` is a product-issued upload identity; a product documents how to
  obtain it. The Hub never inspects upload contents.
- `staged_file` names one file the Host already received (decrypted Relay
  upload or inline local file) and wrote to its session-scoped staging
  directory. `path` is absolute and Host-owned; the bytes never travel over
  this protocol. `mediaType` and `name` are the Hub's presentation metadata.
  Advertised by `session.send.staged_file`.
- `remote_ref` names one path on the Host that the Agent may read directly; it
  carries no bytes. `path` is canonical and absolute, and `kind` is `file` or
  `directory`. Advertised by `session.send.remote_ref`.
- `staged_file` and `remote_ref` are additive and gated by their capability
  tokens (section 5.5). A product that does not advertise the token MUST reject
  the submission with `-32602`; it MUST NOT drop the part, silently substitute
  text, or read Host paths it was not asked to read.

### 8.14 Enumerations

| Enum | Values |
| --- | --- |
| `role` | `user`, `assistant`, `tool`, `notice` |
| `ToolStage` | `preparation`, `execution`, `progress`, `settlement` |
| `ToolOutcome` | `unspecified`, `succeeded`, `failed`, `interrupted`, `unknown` |
| `NoticeCategory` | `unspecified`, `retry`, `max_output`, `compaction`, `command`, `context`, `omission`, `unsupported_content`, `turn` |
| `NoticeState` | `unspecified`, `scheduled`, `started`, `cancelled`, `completed`, `failed`, `reached` |
| `LiveBlockKind` | `text`, `reasoning` |
| `SessionPhase` | `running`, `idle`, `inactive` |
| `QueuePlacement` | `queued`, `steering`, `context` (unknown values treated as unspecified) |
| `WaitReason` | `idle`, `input-required`, `timeout` |

A client that meets an unknown enum value MUST treat it as the corresponding
`unspecified`/unknown case and MUST NOT disconnect.

## 9. Methods

### 9.1 Conventions

- Params and results are JSON objects. `session_id` is required on every method
  that names a session and is an opaque string.
- `cursor`, `next_cursor`, `from_seq` and `after_seq` are source-owned; cursor
  values are opaque and clients never parse them. A cursor is bound to session,
  view and projection. `head_seq`, `baseline_seq` and `latest_seq` are the
  source's native numeric positions and are not opaque strings.
- A mutating method returns a definite receipt (`outcome` or committed state) or
  an explicit uncertain state; it never returns an error for an unknown native
  outcome.
- All mutating methods carry `expected_incarnation_id` (section 7.1).
- Errors a method documents are the definite refusals; anything the product
  cannot confirm is an uncertain result (`unknown`) rather than an error.

### 9.2 Method and capability table

`F` = fenced; `B` = bulk allow-list; `D` = idempotent (`client_request_id`).

| Method | Group | Advertisement | Flags |
| --- | --- | --- | --- |
| `initialize` | handshake | never listed; callable pre-init only | — |
| `ping` | handshake | never listed; callable post-init | — |
| `session.list` | sessions | required | — |
| `session.create` | sessions | required | F |
| `session.history` | sessions | required | — |
| `session.state` | sessions | required | B |
| `session.watch` | sessions | required | — |
| `session.unwatch` | sessions | required | — |
| `session.watch_activity` | sessions | required | — |
| `session.unwatch_activity` | sessions | required | — |
| `session.send` | sessions | required | F, B, D |
| `session.cancel` | sessions | required | F |
| `session.fork` | sessions | optional (`session.fork`) | F |
| `session.wait` | sessions | optional (`session.wait`) | F |
| `session.wait_state` | sessions | optional (`session.wait_state`) | — |
| `session.cancel_wait` | sessions | optional (`session.wait`) | F |
| `session.message_reply` | sessions | optional (`session.message_reply`) | — |
| `approval.list` | approvals | required | — |
| `approval.subscribe` | approvals | required | — |
| `approval.unsubscribe` | approvals | required | — |
| `approval.decide` | approvals | required | F |
| `model.list` | models | optional (`model.list`) | — |
| `model.read` | models | optional (`model.read`) | — |
| `model.select` | models | optional (`model.select`) | F |
| `queue.read` | queue | optional (`queue.read`) | B |
| `queue.update` | queue | optional (`queue.update`) | F, B |
| `commands.list` | completions | optional (`commands.list`) | — |
| `question.list` | questions | optional (`question.list`) | — |
| `question.content` | questions | optional (`question.content`) | — |
| `question.answer` | questions | optional (`question.answer`) | F |
| `question.cancel` | questions | optional (`question.cancel`) | F |
| `question.abort_answer` | questions | optional (`question.abort_answer`) | F |
| `attachment.open` | attachments | optional (`attachment.open`) | — |
| `attachment.pull` | attachments | optional (`attachment.pull`) | — |
| `attachment.close` | attachments | optional (`attachment.close`) | — |
| `bulk.open` / `bulk.write` / `bulk.exec` / `bulk.read` / `bulk.close` | transport | with `rpc.bulk` | — |

Per-connection resource caps that clients must expect:

| Resource | Cap per connection |
| --- | --- |
| Session watches | 64 |
| Activity watches | 4 |
| Approval subscriptions | 16 |
| Waits | 64 |
| Attachment handles | 4 |
| Bulk transfers | 4 |

### 9.3 Core methods

#### `session.list`

Params: `{"cursor"?, "limit"?, "summary_only"?}` — `limit` is 1–500, default
100; `cursor` is a previous `next_cursor`; `summary_only` requests the
lightweight inventory view (all rows are `SessionSummary` regardless).

Result: `{"items":[SessionSummary], "next_cursor"?, "complete":bool}`.

- `complete` is the source's inventory completeness for the sampled window.
  `false` means the listing may be partial; clients keep their previous complete
  snapshot and retry rather than replacing membership with a partial page.
- DSH reports `complete:true` whenever it read the whole inventory; a page
  trimmed by the frame budget still carries `next_cursor` and stays complete.
- A cursor whose inventory changed since it was issued is `-32005`.
- This method never carries conversation content.

#### `session.create`

Params: `{"cwd"?, "workspace_id"?, "preset"?, "preferred_session_id"?}` —
`cwd` and `workspace_id` are mutually exclusive (`-32602`). `preset` is a
product-defined agent preset. `preferred_session_id` asks to reuse an existing
session; the source decides and reports the disposition.

Result: `{"session_id":..., "disposition":"accepted"|"reused"|"created"}`.

- `accepted` means the preferred id was accepted but reuse was not proven;
  `reused` means the preferred session was reused; `created` means a new
  session was created (also the disposition when no preference was supplied).
- A product MAY include `warning_code:"workspace_attach_failed"` when the
  session was created but its workspace could not be attached; the session is
  still valid.
- Errors: `-32602` (shape), `-32016` (unknown workspace), `-32017` (unknown
  preset), `-32010` (stale fence), `-32012` (not creatable now).

#### `session.history`

Params:

```json
{
  "session_id": "s-1",
  "limit": 100,
  "cursor": null,
  "through_seq": null,
  "before_seq": null,
  "after_seq": null
}
```

- `limit` is 1–500, default 100.
- Backward page: `cursor` (a previous `next_cursor`) or `before_seq`, under the
  same cut. `through_seq` pins the cut (a source position; `-1` means "the
  source's current head" where supported).
- Forward repair: `after_seq` alone (`-1` means from the beginning of what is
  retained). It MUST NOT be combined with `cursor` or `before_seq`.
- `through_seq` and `before_seq` MUST be integers; `after_seq` MUST be `>= -1`.
  A structurally invalid cursor, an invalid window (for example `before_seq`
  beyond the cut, `after_seq` past the head, or a forward read combined with an
  older-page position) is `-32602`. A valid cursor whose cut or projection
  changed, or that is bound to a different session, is `-32602`; a projected
  cursor whose pinned head changed is `-32005`, and the client restarts from a
  fresh cut.
- `max_bytes` is an **adapter-only** optional tuning parameter (it does not
  change the record shape, so it is not a capability). A client may omit it; the
  Hub adapter forwards the byte budget Core asks for when it is greater than
  zero. Absent or `0` means no byte trim: the page is bounded only by `limit`
  and the frame/`-32015` rules.
  When set, a backward page stops adding older messages once the next message
  would exceed the budget (DSH budgets `floor(max_bytes * 4 / 5)` with a 4 KiB
  floor); a forward repair page ignores it. Negative or non-integer values are
  `-32602`.
- Cursors are opaque and source-owned; a client MUST NOT parse or construct
  them. DSH currently issues two source-specific forms that MAY be treated as
  examples only: `seq:<n>` for a forward/repair position and
  `dsh-projected:<head>:<before>:<emitted>` for an older page pinned to a cut.
  DSH also accepts the source-owned sentinels `history-start` and
  `history-end` as cursor/cut values. Another product may use entirely
  different opaque strings.

Result:

```json
{
  "messages": [Message],
  "head_seq": 42,
  "next_cursor": "<opaque continuation>",
  "has_more": true,
  "projection_id": "whalerein/app-server/v1"
}
```

- `messages` are normalized committed Messages, oldest first, in the selected
  History View, already folded according to the product's projection (one turn
  may be one message with many blocks).
- `head_seq` is the numeric source position of the page's cut. It is present
  for every DSH page and MUST be echoed as `through_seq` on later reads of the
  same cut.
- `next_cursor` is present exactly when `has_more` is true; `has_more` and a
  missing cursor is a protocol error the Hub rejects.
- `has_more` means an older or further page exists in the requested direction.
- `projection_id` MUST be `whalerein/app-server/v1`. A client reading a
  different projection MUST NOT continue the traversal. This is the handshake
  projection; it is not the product-specific `session.message_reply` projection
  of section 9.3.
- The server MUST return at most `limit` messages. A single message that cannot
  fit the page/response budget is `-32015 response_too_large` (the read cannot
  progress by retrying). A page that cannot advance at all is `-32012`.
- A backward page starts on a turn boundary whenever older history remains, so
  an older page can never re-project part of a turn under a different message
  id. A turn too large to split is `-32015` rather than a partial page.

#### `session.state`

Params: `{"session_id"}` → `{"state":{...}}` (section 8.7). `-32002` when the
session is unknown.

#### `session.wait_state`

Params: `{"session_id"}` → `{"state":{...}}` (section 8.7). The returned
`pending_input` includes approvals and questions brokered by the App Server, not
only the ones the native local wait state reports.

#### `session.watch`

Params: `{"session_id", "from_seq"?, "interests"?}` where `interests` is
`{"conversation"?:bool, "questions"?:bool}`. `interests.conversation` is true
unless explicitly `false`; `interests.questions` is false unless `true`.

Result: `{"watch_id", "baseline_seq", "live_epoch"}`.

- The watch is owned by the calling connection and is released on
  `session.unwatch` or disconnect.
- The opening snapshot carries no committed messages: committed history is read
  through `session.history`, never replayed through the watch. `baseline_seq` is
  the source position of the opening snapshot. On open the server emits one
  `history.batch` with no `messages` that establishes that cursor (and its
  `from` is omitted); if an assistant attempt is already streaming, it also
  emits that attempt's `live.started` followed by replayed `live.delta` frames
  before any newer frame for the attempt.
- `live_epoch` identifies the plugin process's live stream generation. It is
  stable for the process lifetime (it does not change when a watch is reset or
  reopened) and opaque; a client compares it across opens to detect that its
  earlier stream no longer applies. A new process reports a new value.
- If `from_seq` is supplied and differs from `baseline_seq`, the server sends
  `session.gap` with `reason:"resume_unavailable"` instead of replaying missed
  history; the client re-reads history and keeps using the watch from the new
  baseline.
- Exceeding 64 watches on one connection is `-32013`.

#### `session.unwatch`

Params: `{"watch_id"}` → `{"ok":true}`. Releasing a watch owned by another
connection MUST NOT affect it.

#### `session.watch_activity` / `session.unwatch_activity`

`session.watch_activity` with `{}` returns `{"watch_id"}`. The activity watch is
connection-scoped and delivers `session.activity` for every top-level session
(section 10.5). The cap is 4 per connection (`-32013`).
`session.unwatch_activity` with `{"watch_id"}` returns `{"ok":true}`.

#### `session.send`

Params:

```json
{
  "session_id": "s-1",
  "content": "run the tests",
  "attachments": [],
  "request_id": "submission-7",
  "mode": "queue",
  "expected_turn": "7",
  "expected_incarnation_id": "<incarnation>",
  "client_request_id": "retry-key-1"
}
```

- `content`/`attachments` as in section 8.13.
- `request_id` is the submission identity; when supplied it is echoed as
  `message_id` and becomes the `delivery_id` of the committed user message.
  When absent the server generates one. DSH folds the submission identity into
  the committed user message's `message_id`, so `message_id` and `delivery_id`
  are the same value there.
- `mode` is `queue` (default) or `steer`.
- `expected_turn` asks the server to reject the delivery if the target turn is
  no longer running (`-32005`); it is advisory fencing for the client's intent.
- `client_request_id` is the idempotency key (section 7.2).

Result: `{"outcome":"accepted"|"unknown", "message_id"?}`.

- `accepted` means the source admitted the delivery and `message_id` identifies
  the submission. It is **not** a turn-success claim.
- `unknown` means the source could not confirm admission (for example the
  acknowledgement was lost). The client MUST NOT retry blindly; retry with the
  same `client_request_id` and the same payload to obtain a replay.
- A typed refusal is an error (`-32602` invalid content, `-32005` target turn
  gone, `-32002` session gone, `-32012` unavailable). Only an unconfirmed
  outcome is `unknown`.
- `-32010` is returned when the fence does not match the live process
  (section 7.1); `-32602` when `mode` is not `queue`/`steer`, `request_id` is
  empty, or `client_request_id` is empty or longer than 128 UTF-8 bytes.
- A `staged_file` or `remote_ref` part whose capability token the product did
  not advertise is `-32602` (section 8.13); the product never drops it.

#### `session.cancel`

Params: `{"session_id", "expected_turn"?, "expected_incarnation_id"}` →
`{"outcome":"accepted"|"rejected"}`. It interrupts the running turn; it does not
delete queued work (queue edits are separate).

#### `session.fork`

Params: `{"session_id", "at_seq"?, "expected_incarnation_id"}` →
`{"session_id", "parent_session_id"}`. Forks at the given source position or
the latest complete turn. When the parent has no complete turn, the source
refuses with `-32005 guard_mismatch` (DSH reports its native
`session/fork-unavailable` this way; no `data.reason` is guaranteed). `-32002`
when the session is unknown.

#### `session.wait`

Params: `{"session_id", "wait_id"?, "timeout_ms"?, "after_seq"?, "limit"?, "expected_incarnation_id"}`.

- `timeout_ms` is 1–60000; `wait_id` scopes an independently cancellable wait;
  `after_seq` (`>= -1`) and `limit` (1–500) bound the returned output window.
- Result: `{"reason":"idle"|"input-required"|"timeout", "state":WaitState}`.
  `output` MAY be present and is product-defined display data; clients MUST NOT
  depend on it, and a relay ignores it.
- `reason:"input-required"` means new actionable input (approval or question)
  was observed; `idle` means the session became idle; `timeout` means the wait
  deadline elapsed. The `state` is the normalized WaitState of section 8.7,
  including App-Server-brokered pending input.
- At most 64 concurrent waits per connection (`-32013`). Cancelling a wait with
  `session.cancel_wait` does not cancel the native turn. Reusing one
  `(session_id, wait_id)` pair while it is still pending is `-32013`;
  `expected_incarnation_id` is required.

#### `session.cancel_wait`

Params: `{"session_id", "wait_id"?, "expected_incarnation_id"}` →
`{"outcome":"cancelled"|"not_pending"}`. Only the calling connection's own wait
can be cancelled.

#### `session.message_reply`

Optional capability. Params: `{"session_id", "submitted_message_id"}` where
`submitted_message_id` is the `message_id` returned by `session.send`.

Exactly one result shape:

```json
{"state":"committed","message_id":"assistant-message-id","source_locator":"dsh:seq:42","projection_id":"whalerein/dsh/v1"}
```

```json
{"state":"uncertain"}
{"state":"pending"}
{"state":"input_required","kinds":["approval"]}
```

- `committed` proves only that the source associated the exact submission with a
  canonical committed message. It is not a turn-success claim.
- `uncertain` means the source cannot decide (the evidence is not conclusive);
  a client treats it as unknown and does not fabricate a committed message.
- `pending` means the source observes the submission but has not committed it
  yet.
- `input_required` means the submission is blocked on actionable input; `kinds`
  is a non-empty ordered subset of `approval`, `question`, `other`.
- `source_locator` is an opaque product-specific source position; `projection_id`
  identifies the product's source-locator projection. This is deliberately a
  different projection from the handshake/history `whalerein/app-server/v1`:
  the committed `message_id` and `source_locator` are source-projection facts.
  DSH reports `projection_id:"whalerein/dsh/v1"` and a locator of the form
  `dsh:seq:<n>`. Clients MUST NOT parse either value.
- `committed` MUST carry all three of `message_id`, `source_locator` and
  `projection_id`; `input_required` MUST carry a non-empty `kinds`. DSH derives
  `input_required` from the normalized pending-input set, so it may report
  `approval` or `question` even when the native wait state is silent.

### 9.4 Optional capability groups

#### Approvals

- `approval.list` params `{"session_id"?}` → `{"items":[Approval]}`.
- `approval.subscribe` params `{"session_id"?}` →
  `{"subscription_id", "pending":[Approval]}`. The subscription is owned by the
  connection (released on `approval.unsubscribe` or disconnect) and delivers
  `approval.changed` (section 11). Cap 16 per connection (`-32013`).
- `approval.unsubscribe` params `{"subscription_id"}` → `{"ok":true}`.
- `approval.decide` params
  `{"approval_id","guard","version","decision":"approve"|"reject","expected_incarnation_id"}`
  → `{"outcome":"confirmed"|"already_resolved"|"expired", "winner":"local"|"remote"|null, "decision":"approve"|"reject", "settled_at_unix_ms"}`.
  - `guard`/`version` mismatch → `-32005`; unknown id → `-32002`.
  - `already_resolved` returns the stored terminal receipt; it never applies a
    second decision.
  - `decision` is only meaningful for `outcome:"confirmed"`. An `expired`
    result (and the receipt of a terminal `expired`/`cancelled` notification)
    carries `winner:null` and a `decision` of `"reject"`, because the wire enum
    has no "undecided" value; a client MUST gate on `outcome`/`kind`, never on
    `decision` alone.

#### Models

- `model.list` params are ignored in version 1 (the Hub sends `session_id`;
  DSH ignores it) → the global catalog (section 8.11). A profile without a
  catalog service does not advertise the method; calling it anyway is
  `-32001 unsupported_capability`.
- `model.read` params `{"session_id"}` → session model state (section 8.11);
  `-32002` unknown session, `-32012` when the source cannot project the
  session's selection (for example a cold or non-sequenced projection).
- `model.select` params
  `{"session_id","provider","model","effort"?,"expected_incarnation_id"}` →
  `{"selected":Selection,"effect_scope":string,"default_persistence":"unconfirmed"}`.
  - Re-selecting the effective selection is a no-op for the source and still
    returns a receipt.
  - An unknown model/effort or an unavailable provider is `-32602`: DSH reports
    both an unknown choice and a provider outage as native
    `session/model-unavailable`, so the plugin classifies them as invalid
    selection rather than as a definite unknown. Other native failures map to
    the generic table (`-32012` when the outcome is not definite).
  - `default_persistence:"unconfirmed"` means the source accepted the session
    selection but persistence of the new default was not confirmed.

#### Queue

- `queue.read` params `{"session_id"}` → section 8.8. `-32012` when the source
  has no queue view. A source MAY represent an observable empty queue as
  `{"items":[],"version":"<opaque>","running":false}`; DSH reports a cold
  session whose native queue is not readable with `-32012` instead, and its Hub
  adapter consults `session.wait_state.queue_available` first.
- `queue.update` params
  `{"session_id","item_id","op":"edit"|"remove"|"promote","content"?,"expected_version"?,"expected_incarnation_id"}`
  → `{"outcome":"accepted"|"rejected"|"unknown", "items":[QueueItem], "version":string, "running":bool}`.
  - `edit` requires `content` (text only); `remove` deletes; `promote` moves a
    queued item into steering while a turn is running.
  - Mutations for one session are serialized by the server; `expected_version`
    mismatch is `-32005`.
  - Only user-submitted occurrences are editable; system/context items are
    read-only (`-32005`). Promotion additionally requires a running turn and a
    `queued` item (`-32005`), and an unknown `item_id` is `-32002`.
  - `unknown` means a native promotion may have partially applied; the client
    refreshes and does not retry blindly.

#### Composer catalog (`commands.list`)

Optional capability. The product advertises the literal method name
`commands.list` when it can prove a composer `/` catalog; a product without one
does not advertise it (calling it anyway is `-32001 unsupported_capability`).

Params: `{"session_id"?}` — the session whose composition selects the catalog.
The session is optional on the wire because a product may expose an
instance-wide catalog; a product whose catalog is composition-scoped (the
normal case) requires it and rejects an absent `session_id` with `-32602`.

Result:

```json
{"entries":[
  {"id":"<source-owned identity>","triggerName":"compact","description":"<one line>","kind":"command","instant":true},
  {"id":"<source-owned identity>","triggerName":"bug-patrol","description":"<one line>","kind":"skill","instant":false}
]}
```

- `entries` are the real entries the product's own composer would offer for
  that composition. A product MUST NOT fabricate, translate or guess entries,
  and MUST return an empty array (not an error) when the catalog is provably
  empty.
- `id` is a stable, source-owned identity, unique within one result. It is what
  a client echoes when it later resolves a selection; it is not a trigger name.
  `triggerName` is the token a user types after `/`, without the slash.
- `kind` is `command` or `skill`. `instant:true` marks a zero-argument command
  that the product runs immediately when selected; every other entry is
  inserted into the composer for further input.
- An entry the product cannot read now (unknown session, unresolvable agent
  composition) is a definite error: `-32002` for an unknown session and
  `-32012` when the catalog cannot be read without changing state. A catalog
  that is merely empty is a successful empty result.
- The catalog is display metadata; the RFC does not require the product to
  execute a `command` entry through `session.send`. A product that documents
  such routing (DSH does) applies it to the line a client submits.

#### Questions

- `question.list` params
  `{"session_id"?, "normalize_admission"?, "defer_content"?}` →
  `{"availability":"available"|"unavailable", "items":[Question], "stamp":{"observation_epoch","revision"}}`.
  - `unavailable` means the inventory cannot be read now; `items` may be partial
    and a client keeps its previous complete view.
  - `normalize_admission:true` projects queued native replies as
    non-answerable while keeping the question visible.
  - `defer_content:true` replaces large detail with `content` metadata.
- `question.content` params
  `{"session_id","question_id","guard","offset"}` →
  `{"offset","serialized_bytes","data_base64"}`. Chunks are at most 4 MiB; the
  guard is rechecked on every chunk and a changed guard is `-32005`;
  an invalid or out-of-range offset is `-32602`.
- `question.answer` params
  `{"question_id","guard","answer":{"answers":[{"id","selected":[label],"custom"?}]},"answer_id"?,"admission_receipt"?,"preserve_native_selection"?, "expected_incarnation_id"}`
  → `{"outcome":"confirmed"|"unknown"|"already_resolved"|"reply_queued"}`.
  - `answers` must cover every question in the batch exactly once; selections
    must be offered labels, and single-select questions accept at most one
    (`-32602`).
  - `preserve_native_selection:true` forwards the provider's own selection
    semantics (for example multi-label single-select) instead of enforcing the
    strict rule above; approval intents still require exactly one offered label
    and never accept free text.
  - `reply_queued` (only with `admission_receipt:true`) means the complete
    answer was queued for admission; the question remains visible until the
    source admits it.
  - `unknown` means settlement could not be observed; the client keeps the
    question visible.
  - `already_resolved` means the question was settled elsewhere (or is no
    longer owned by this profile); the client refreshes the inventory.
  - A continued question (visible from the durable projection, not an open live
    request) is answered through native admission and requires a live agent:
    `-32012` when none exists, `-32005` when the agent/owner guard changed.
  - An optional `answer_id` enables `question.abort_answer` on the same
    connection; it is a per-connection cancellation token, not an
    authorization claim. Reusing a pending `answer_id` is `-32005`.
- `question.cancel` params like `question.answer` without `answer` →
  `{"outcome":"cancelled"|"already_resolved"}`. Only open questions can be
  cancelled; a continued question cannot be cancelled and reports `-32001`.
- `question.abort_answer` params `{"answer_id","expected_incarnation_id"}` →
  `{"outcome":"cancelled"|"not_pending"}`. It aborts only the calling
  connection's in-flight answer and leaves the question available.

#### Attachments

- `attachment.open` params `{"session_id","attachment_ref"}` where
  `attachment_ref` is an object or its JSON string:
  `{"attachmentId":"sha256:<64 lower-case hex>","bytes":N,"mediaType"?,"width"?,"height"?,"name"?}`.
  → `{"handle","media_type","name","size","max_chunk_bytes","expires_at_unix_ms"}`.
  - Handles are connection-scoped (cap 4, `-32013`) and expire after 60 s.
  - Invalid references are `-32602`; a missing object is `-32002`.
- `attachment.pull` params `{"handle","offset","max_bytes"?}` →
  `{"offset","length","data_base64","final","total_size"?,"sha256_hex"?}`.
  - Chunks are at most 4 MiB, `max_bytes` defaults to 1 MiB and is clamped to
    the 4 MiB maximum (an oversized value does not fail).
  - Sequential only. Repeating the last delivered offset replays that chunk only
    when the new `max_bytes` still bounds it; a smaller bound is `-32005`. Any
    other position mismatch (including a read past the final chunk) is
    `-32602`, an unknown handle is `-32002`, and a source read that violates
    the declared size is `-32012`.
  - The final chunk carries the total size and the SHA-256 of all delivered
    bytes.
- `attachment.close` params `{"handle"}` → `{"ok":true}`. Expiry and disconnect
  also release the read.

## 10. Watching, delivery and gaps

### 10.1 Notification envelope

All watch notifications carry `watch_id` (or `subscription_id` for approvals)
and, where applicable, `session_id`. They are per-client: one client's watch
never receives another client's frames.

### 10.2 Notification catalogue

| Method | Params |
| --- | --- |
| `history.batch` | `{watch_id, session_id, cursor, from?, messages:[Message]}` |
| `history.reset` | `{watch_id, session_id, reason}` |
| `live.started` | `{watch_id, session_id, attempt, turn, step}` |
| `live.delta` | `{watch_id, session_id, attempt, block_id, kind:"text"\|"reasoning", text}` |
| `live.reset` | `{watch_id, session_id, attempt, block_id, kind:"text"\|"reasoning", text}` |
| `live.ended` | `{watch_id, session_id, attempt, committed:bool, committed_seq?}` |
| `run_phase` | `{watch_id, session_id, running:bool}` |
| `session.gap` | `{watch_id, session_id, reason, latest_seq?}` |
| `session.activity` | `{watch_id, session_id, kind:"turn_started"\|"turn_ended"\|"questions_changed", committed?}` |
| `approval.changed` | `{subscription_id, kind:"asked"\|"resolved"\|"expired"\|"cancelled", approval:Approval, winner?, decision?, settled_at_unix_ms?}` |
| `questions.changed` | `{watch_id?, session_id}` |

`questions.changed` is delivered per watch in DSH, so `watch_id` is always
present there; the token stays optional for a product that publishes it at
connection scope. `session.activity` carries `committed` only for
`kind:"turn_ended"`, where it is a hint (section 8.12).

Examples:

```json
{"jsonrpc":"2.0","method":"history.batch","params":{"watch_id":"w1","session_id":"s1","from":"seq:10","cursor":"seq:12","messages":[{"message_id":"m1","role":"assistant","authored_at_unix_ms":1730000000000,"text":"Done","blocks":[{"type":"text","text":"Done"}]}]}}
```

```json
{"jsonrpc":"2.0","method":"live.delta","params":{"watch_id":"w1","session_id":"s1","attempt":"a1","block_id":"text-0","kind":"text","text":"The "}}
```

```json
{"jsonrpc":"2.0","method":"approval.changed","params":{"subscription_id":"sub1","kind":"resolved","approval":{"approval_id":"ap1","session_id":"s1","tool_name":"Bash","call_id":"c1","reason":"Run tests","guard":"<opaque>","version":1,"created_at_unix_ms":1730000000000,"expires_at_unix_ms":1730000300000},"winner":"remote","decision":"approve","settled_at_unix_ms":1730000001000}}
```

### 10.3 Delivery and ordering

- `history.batch` carries committed messages produced by one source event, in
  source order, with `cursor` after the batch. `messages` MAY be empty when the
  source event advanced the cursor without producing a committed message (the
  opening batch of a watch is always empty). `from` is the previous delivered
  cursor and is omitted for the first batch after a reset, for the opening
  batch, or when the previous position is unknown.
- `live.started` MUST precede any `live.delta`/`live.reset` for that `attempt`.
  `attempt` is stable for the attempt; `block_id` is stable for the block and
  `kind` may not change.
- `live.delta` appends `text` to the block; `live.reset` replaces the whole block
  with `text` (a source-side correction). Clients replace provisional content in
  place and never append a reset.
- `live.ended` is the single authoritative turn outcome for a turn boundary:
  - `committed:true` — the source reported a successful committed turn.
  - `committed:false` — failed, interrupted, aborted or otherwise not committed.
  - `committed_seq` is the committed message position when known.
  - A per-attempt settlement is **not** a turn outcome and MUST NOT emit
    `live.ended` unless the source itself decided the turn.
- `run_phase` reports the session run phase; `running:true` at turn start and
  `running:false` at turn end.
- Turn-boundary ordering: any `history.batch` for the ending turn is delivered
  first, then `live.ended`, then `run_phase` with `running:false`. `live.ended`
  MUST immediately precede that `run_phase` for the same watch, with no other
  notification for the same session interleaved.
- A client that observes `run_phase:false` without a preceding `live.ended`
  (for example after a lost frame) MUST treat the turn as completed rather than
  inventing a failure.
- `history.batch` and `live.*` for one watch are delivered in one order per
  connection; clients MUST apply them in arrival order.
- Live previews are best effort as a whole: a client that reports a gap MUST
  resynchronize committed history; it MUST NOT present preview text as committed.

### 10.4 Backpressure and gaps

- Each watch has a bounded queue (default 256 frames). On overflow, an oversized
  watch frame, or a re-queued already-gapped watch, the server discards that
  watch's queued frames and sends one `session.gap` for that watch only.
- A `session.gap` MUST NOT affect other watches, other sessions or other
  clients.
- Standard `reason` values (a client treats any value as a full resync and does
  not parse it): `overflow`, `event_too_large`, `snapshot_too_large`,
  `resume_unavailable`, `native_watch_closed`, `native_watch_unavailable`.
  `latest_seq` is the source position up to which delivery was attempted.
- `history.reset` is the projection-level reset: the source view, cut or
  projection changed and old cursors cannot be continued. The client re-reads
  history with a fresh cut and continues on the same watch. `reason` is a short
  diagnostic token that clients MUST NOT interpret.
- After any gap/reset the client MUST NOT assume any position survives; it
  re-reads `session.history` at the current baseline.

### 10.5 Activity watches

`session.watch_activity` delivers connection-wide, O(1) status only: turn
boundaries and question-inventory changes for top-level sessions. It never
streams text and never opens per-session history. It is the mechanism a Hub uses
to route attention/notifications without watching every session, so it is part
of the required version-1 surface: a product that cannot observe connection-wide
turn boundaries cannot serve it and is not a conforming version-1 product.

### 10.6 Reserved connection-scope notifications

Version 1 reserves, but does not require, these optional notifications:

| Method | Params | Meaning |
| --- | --- | --- |
| `session.upserted` | `{session: SessionSummary}` | A session was created or changed. |
| `session.withdrawn` | `{session_id}` | A session disappeared from the source inventory. |
| `queue.changed` | `{session_id, entries}` | The pending queue changed. |

A server MAY emit them; a client MUST ignore unknown notification methods. DSH
does not emit them in version 1 because `session.activity` covers attention.

## 11. Approval arbitration

The approval contract is deliberately identical for the local UI and remote
clients:

1. When the source asks for approval, the plugin creates one pending item
   (section 8.10) with a random `approval_id`, a `guard` bound to the native
   request, `version:1`, creation time and an expiry time (default TTL 300 s).
2. The local UI participates through the product's normal native handler. The
   plugin wraps that handler so its answer and any remote answer race, with
   exactly one winner.
3. Any subscribed remote client may call `approval.decide` with the exact
   `(guard, version)` it observed.
4. The first valid outcome among local answer, remote decision, expiry and
   caller abort wins. The winner is recorded with a receipt
   `{winner:"local"|"remote"|null, decision:"approve"|"reject", settled_at_unix_ms}`.
   Expiry and caller abort record `winner:null`; because `decision` has no
   "undecided" value they carry `decision:"reject"`, and a client MUST read the
   outcome/`kind` (`expired`/`cancelled`) rather than infer a rejection from it.
5. Subscribers receive `approval.changed` with `kind:"asked"` for a newly
   visible approval and then exactly one terminal `kind` (`resolved`,
   `cancelled` or `expired`) carrying the receipt. A late subscriber receives
   the currently pending items in `approval.subscribe.pending` and nothing is
   replayed for already-settled approvals.
6. A duplicate decision after settlement returns `already_resolved` (or
   `expired`) with the stored receipt, never a second effect. `guard`/`version`
   are rechecked before that lookup; a mismatch is `-32005`.
7. Disconnect releases only that connection's subscriptions and pending remote
   waiters; the local UI remains able to answer.
8. Receipts are bounded (the shipped kit keeps at most 256 settled items and
   evicts the oldest) and are not time-expired separately from the approval.
   While a receipt is retained, a duplicate decision returns
   `already_resolved`/`expired`; once it is evicted the same call is `-32002`,
   never a fabricated result.

A client MUST present the approval and then remove/disable it as soon as it
receives the terminal `approval.changed`, regardless of who won.

## 12. Privacy and security

- **Logs and diagnostics.** A plugin MUST NOT log or export message text,
  reasoning, tool parameters or arguments, approval reasons, question text,
  attachment bytes, file paths, tokens, bearer credentials or client keys.
  A plugin MAY log method names, stable error codes, request counts, byte
  counts, durations and watch/connection counts. Error `message` strings are
  fixed and never interpolated with source content.
- **Endpoints are owner-only.** Section 3.2's directory/socket/pipe ownership
  rules are mandatory: the `0700` directory plus `0600` socket (or Owner-DACL
  pipe) is how a plugin rejects a peer whose uid is not the running uid. A
  plugin that cannot prove an endpoint or directory is its own MUST refuse to
  serve it.
- **Token mode.** Loopback TCP requires the owner-readable `.token` file; the
  token is compared in constant time and closes the connection on failure. It is
  never logged and never returned in `initialize`.
- **Attachment sealing.** Conversation records carry metadata and a native
  reference only; bytes are served through `attachment.*` to an authorized
  connection and are never written to logs or history. The Hub seals source
  attachment references before they reach clients ([security](../security.md)).
- **Least content.** Normalized records carry display-safe summaries, not raw
  native payloads. Source context bodies, system prompts, injected instructions
  and unrecognized author kinds are dropped or reduced to fixed notices; they
  MUST never surface as user or assistant text.
- **No fabricated certainty.** An observation the source cannot make is
  `unknown`/`unavailable`, never zero, empty or success. This is a privacy and
  correctness rule: a client must be able to distinguish "nothing pending" from
  "could not read".
- **Local-only.** The plugin listens on a local endpoint only (Unix socket,
  named pipe or explicitly configured loopback TCP). It has no network listener,
  no telemetry and no cloud credential.

## 13. Versioning and evolution

### 13.1 Version identity

- `protocol_version` is an integer and version 1 is defined by this document.
  It is also reported in the product's package metadata (DSH keeps the
  `dshAppServerProtocol: 1` manifest key) and the Hub's installer compares the
  installed plugin version to the bundled version to surface
  `Update`/repair (section 3.6).
- `server_version` is the version of the plugin package that is actually
  serving, and it is what the Hub reports as the running version. `product_version`
  (section 5.2) is the optional version of the host application the plugin is
  embedded in; it never substitutes for `server_version`.
- Client and server MUST both be exactly `1`; there is no negotiation of a
  different version.
- An implementation that predates this RFC and used the number `1` for a
  DSH-native wire is **not** a valid version-1 implementation: it omits the
  mandatory handshake fields (`product`, `display_name`, `home_dir`,
  `projection`) and emits `session.event` instead of section 10 notifications.
  A Hub rejects it at handshake. An implementation MUST NOT emulate the old
  wire.

### 13.2 Additive (does not bump the version)

- New optional request/result fields.
- New methods and capability strings.
- New notification methods (clients ignore unknown notifications).
- New error codes or `error.data` fields (clients must not treat unknown codes
  as success).
- New `features` keys and new capability tokens.
- New enum member values where a client has an `unspecified`/unknown fallback.
- New capability-gated `session.send` content parts (version 1 added
  `staged_file` and `remote_ref` in section 8.13). The part-type tokens in
  section 5.5 are what make the addition safe for existing products: an old
  product does not advertise them and rejects such a submission with `-32602`.

### 13.3 Breaking (requires a new `protocol_version`)

- Changing or removing a field's name, type or meaning.
- Changing a method's params/result semantics, or removing a method.
- Changing a notification's name, params or ordering guarantees.
- Changing the projection identifier `whalerein/app-server/v1`.
- Changing framing, frame limits, the handshake, the error-code base, fencing or
  idempotency semantics.
- Changing the approval arbitration or watch gap/reset contract.

### 13.4 Compatibility rules for both sides

- Unknown JSON object fields MUST be ignored, never rejected.
- Unknown notification methods MUST be ignored, never disconnect.
- Unknown capability strings and `features` keys MUST be ignored.
- Unknown enum values MUST degrade to the documented unknown/unspecified case.
- Unknown error codes are failures; clients MAY disconnect.
- A client MUST NOT call a method it did not see advertised, and MUST NOT infer
  a capability from a `features` flag alone.
- Deprecation: an old field or method may be kept for a transition, but a
  removed shape requires a version bump. Version 1 has no dual-read window.

## 14. Conformance

A conforming **server**:

1. resolves and secures the runtime directory, publishes one endpoint per live
   process and cleans up only provably dead endpoints (section 3);
2. speaks NDJSON JSON-RPC 2.0 with the limits and backpressure of section 4;
3. returns the complete handshake of section 5 and advertises every callable
   method name except `initialize`, `ping` and `bulk.*` (bulk is advertised by
   `rpc.bulk`);
4. implements the required core methods and, for each optional capability it
   advertises, the exact shapes and errors of section 9;
5. enforces mandatory fencing and `session.send` idempotency (section 7);
6. emits at most the section 10 notifications, with the ordering guarantees and
   per-client gap isolation;
7. arbitrates approvals fairly and single-winner (section 11);
8. honors section 12 privacy rules.

A conforming **client** (Hub):

1. validates version, product, projection and identity strictly (section 5.4);
2. sends `expected_incarnation_id` on every fenced method and reuses
   `client_request_id` on retries;
3. treats capabilities as authoritative, ignores unknown fields, notifications
   and enum values, and never emulates an unadvertised method;
4. resynchronizes on every gap/reset and never promotes preview text to
   committed history;
5. derives turn outcome only from `live.ended` and applies the approval
   terminal state from `approval.changed`;
6. never logs content, parameters, tokens or attachment bytes;
7. treats uncertain results as unknown, never as success or failure.

## Appendix A. Reference implementations

- [`@whalerein/app-server-kit`](../../host/plugins/app-server-kit/) —
  `defineProduct`/`ProductSpec`, runtime directory and dead-socket cleanup,
  NDJSON transport, bulk, fencing, `client_request_id` dedupe, watch books and
  the approval arbiter. Zero third-party dependencies, Node ≥ 20 and
  Bun-compatible.
- [`whalerein-hub-app-server`](../../host/adapters/app-server/) — the generic
  Rust client of this RFC, parameterized by `ProductSpec`.
- [`@whalerein/dsh-app-server`](../../host/plugins/dsh-app-server/README.md) —
  the DSH `ProductSpec` and the `projector.js`/`history.js` normalization that
  produces the section 8 records. It imports the kit at runtime, so an installed
  bundle must contain the kit under its own `node_modules` (the Hub installer
  stages it; the DSH plugin manager and Tauri bundle layout are unchanged
  otherwise).
- [`@whalerein/opencode-app-server`](../../host/plugins/opencode-app-server/README.md) —
  the OpenCode `ProductSpec` and the normalization that produces the section 8
  records from OpenCode messages, transient `Part` values and the
  `permission.asked`/`permission.replied` event pair. It is built as one
  self-contained `.mjs` file with the kit bundled into it, so the Hub installs
  it as a file instead of staging `node_modules`. See Appendix C.1 for its
  product values.

## Appendix B. Example flow

```text
client                                      plugin (product dsh, profile web)
  |-- initialize {protocol_version:1, client:{name,version}} -->|
  |<-- {product:"dsh", display_name:"DSH", projection:...,
  |     profile_id:"...", incarnation_id:"...", capabilities:[...]} --|
  |-- session.list {} ----------------------------------------->|
  |<-- {items:[SessionSummary], complete:true} -----------------|
  |-- session.history {session_id, limit:50} ------------------>|
  |<-- {messages:[...], head_seq:42, has_more:false,
  |     projection_id:"whalerein/app-server/v1"} ---------------|
  |-- session.watch {session_id, from_seq:42} ----------------->|
  |<-- {watch_id:"w1", baseline_seq:42, live_epoch:"e1"} -------|
  |<-- history.batch {cursor:"seq:42", messages:[]} ------------|
  |<-- live.started {attempt:"a1", turn:8, step:1} -------------|
  |<-- live.delta   {attempt:"a1", block_id:"text-0", ...} -----|
  |<-- history.batch {from:"seq:42", cursor:"seq:43", messages:[...]}-|
  |<-- live.ended   {attempt:"a1", committed:true} -------------|
  |<-- run_phase    {running:false} -----------------------------|
  |-- session.send {content:"next", expected_incarnation_id,
  |                client_request_id:"k1"} -------------------->|
  |<-- {outcome:"accepted", message_id:"submission-9"} ---------|
  |-- approval.decide {approval_id, guard, version, decision,
  |                    expected_incarnation_id} ---------------->|
  |<-- {outcome:"confirmed", winner:"remote", decision:"approve",
  |     settled_at_unix_ms:...} --------------------------------|
  |-- session.unwatch {watch_id:"w1"} ------------------------->|
  |<-- {ok:true} ----------------------------------------------|
  ```

## Appendix C. Product implementation notes

This appendix is informative. The normative rules remain in the body; each
product section below records only the values a shipped implementation
registers for fields the body leaves product-owned.

### C.1 OpenCode

`@whalerein/opencode-app-server` is a native OpenCode v2 plugin (OpenCode 2.0.0
minimum, verified on 2.7.0) that serves one workspace directory location. It is
a product implementation of this RFC, not a new protocol version: the wire, the
projection and the capability vocabulary are unchanged (section 13.2).

| Field | OpenCode value |
| --- | --- |
| `product` | `opencode` |
| `display_name` | `OpenCode` |
| `projection` | `whalerein/app-server/v1` |
| `server_version` | plugin package version |
| `product_version` | OpenCode version from `ctx.app.version` |
| `profile` | `Local` (one installation-wide Agent aggregating all active workspaces) |
| `profile_id` | `sha256("opencode\0" + canonical config directory)`, derived on every start and never persisted |
| `profile_dir` | the OpenCode config directory (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`) |
| `home_dir` | the OpenCode config directory (`$XDG_CONFIG_HOME/opencode` or `~/.config/opencode`) |
| Runtime directory | `<root>/opencode` (generic `WHALEREIN_APP_SERVER_RUN_DIR` override only; no product variable) |
| Source projection (reply evidence only) | `whalerein/opencode/v1`, locator `oc:msg:<assistant message id>` |

This is the terminal-harness profile derivation recommended by section 2.3: the
workspace is the profile, and the product-scoped hash of its canonical path is
the durable `profile_id`. No identity file is written, so two OpenCode windows
in one workspace deliberately share an Agent and windows in different
workspaces are independent Agents.

The advertised capability list (the required core group plus the optional
methods this product serves) is:

```text
session.list, session.state, session.wait_state, session.history,
session.watch, session.unwatch,
session.watch_activity, session.unwatch_activity,
session.create, session.send, session.cancel, session.message_reply,
model.list, model.read, model.select,
approval.list, approval.subscribe, approval.unsubscribe, approval.decide,
question.list, question.list_stamp, question.answer,
question.answer_admission, question.cancel,
commands.list,
attachment.open, attachment.pull, attachment.close,
rpc.bulk
```

`session.fork`, `queue.read`, `queue.update`, `question.content`,
`question.abort_answer`, `session.wait` and `session.cancel_wait` are omitted
because the OpenCode v2 plugin context exposes no fork, queue or blocking-wait
surface. `features` reports `live_text`, `live_reasoning`, `tool_activity`,
`conversation_notices` and `attachments` as `true`; `questions.changed` is
emitted when approval or question state changes.

Product behavior the body reserves:

- **Capability negotiation.** The product advertises only callable method
  names; clients that do not know a token or `features` key ignore it
  (sections 5.5 and 13.4).
- **Approvals.** Pending permissions are observed on the `ctx.event.subscribe()`
  stream (`permission.asked` / `permission.replied`) and hydrated on demand via
  `ctx.permission.list({ sessionID })`. A turn end or abort resolves any
  still-pending item as a local, terminal `cancelled`. Arbitration is the
  section 11 contract: one winner among the local OpenCode UI and any
  subscribed client, claimed before `ctx.permission.reply` is posted.
- **Source facts.** Reply evidence uses the product-owned source projection
  `whalerein/opencode/v1` and an `oc:msg:<assistant message id>` locator. The
  handshake `projection` and every `session.history` page are
  `whalerein/app-server/v1`, as version 1 requires. Clients must not parse
  either id or the locator.
- **Synthesized positions.** OpenCode has no native sequence or cursor, so
  `head_seq`, cursors and `latest_seq` are plugin-owned and opaque. A plugin
  restart keeps the profile identity; clients resynchronize after a gap or
  reset as section 10.4 requires.
- **Agent presets.** `session.create.preset` maps to an OpenCode v2 agent ID or
  name validated against `ctx.agent.list()` and applied via
  `ctx.session.switchAgent`.
- **Version pin.** The plugin targets OpenCode v2 (`>= 2.0.0`, default export
  `{ id, setup(ctx) }` returning a dispose callback), ignores unknown events
  and message types, and does not support OpenCode v1.
- **Platform.** macOS and Linux are supported (on macOS, Hub detects both
  `opencode` on `PATH` and `OpenCode.app/Contents/Resources/opencode-cli`).
  Windows is unsupported in this release (the product reports `Unsupported`;
  the kit's Windows transport needs a product-neutral native pipe helper), so a
  Hub on Windows never offers the OpenCode product as installable.

### C.2 DSH

The DSH implementation registers `product:"dsh"`, `display_name:"DSH"`, the
protocol projection `whalerein/app-server/v1` and the source projection
`whalerein/dsh/v1` with `dsh:seq:<n>` locators. Its profile is the DSH profile
name with a durable write-once `profile-id` file, its runtime directory is
`<root>/dsh` (with the compatibility `DSH_APP_SERVER_RUN_DIR` override), and
its optional `product_version` is the DSH runtime version. See
[DSH plugin](../architecture/dsh-plugin.md) and the
[package README](../../host/plugins/dsh-app-server/README.md) for the native
service bindings, capability detection and Windows packaging.
