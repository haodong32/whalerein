# @whalerein/app-server-kit

Product-neutral foundations for a WhaleRein **app server**: a local,
owner-only NDJSON JSON-RPC 2.0 endpoint that a product plugin exposes to the
WhaleRein Hub and other local clients.

The kit owns the parts that must be identical across products — framing and
transport, runtime-directory policy, durable profile identity, handshake
shape, mandatory write fencing, `client_request_id` dedupe, watch
backpressure, approval arbitration, bulk transfer staging and the Windows
owner-DACL named-pipe helper wiring. Products supply a small spec plus their method
handlers; DSH is the first product (`@whalerein/dsh-app-server`).

- Zero runtime dependencies, ES modules only.
- Node.js **>=20** and Bun-compatible sources: stable `node:*` APIs only, no
  `Promise.withResolvers`, no JSON import attributes, no unguarded
  `process.getuid` or `socket.destroySoon`.
- Protocol: `protocol_version: 1`, documented in the
  [App Server Protocol v1 RFC](../../../docs/specs/app-server-protocol-v1.md).

## Install and import

```sh
npm install @whalerein/app-server-kit@0.1.0
```

```js
import {
  defineProduct,
  createIdentity,
  createApprovalArbiter,
  startTransport,
} from '@whalerein/app-server-kit'
```

Only the package root is a supported entry point (`index.js`); deep imports
into `src/` are not part of the public API.

Besides the factories documented below, the root re-exports the protocol
constants and defaults a product may need, including `PROTOCOL_VERSION`,
`MAX_FRAME_BYTES`, `MAX_CONNECTIONS`, `MAX_REQUEST_ID_BYTES`,
`DEFAULT_INIT_TIMEOUT_MS`, `DEFAULT_WATCH_LIMIT`, `ERROR`, `RpcError`,
`rpcError`, `FENCED_METHODS`, `DEFAULT_DEDUPE_TTL_MS` and
`DEFAULT_DEDUPE_MAX_ENTRIES`.

## Quick start

```js
import {
  createApprovalArbiter,
  createIdentity,
  defineProduct,
  runtimeDirectory,
  startTransport,
} from '@whalerein/app-server-kit'

const product = defineProduct({
  product: 'acme',
  displayName: 'Acme',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  runDirName: 'acme',
  runDirEnvs: ['ACME_APP_SERVER_RUN_DIR'],
  knownMethods: ['session.list', 'session.send'],
  fencedMethods: ['session.send'],
  dedupedMethods: ['session.send'],
  bulkMethods: ['session.send'],
  watchChannel: {
    eventMethod: 'history.batch',
    gapMethod: 'session.gap',
    channelOf: params => params.watch_id,
    sessionOf: params => params.session_id,
    seqOf: params => params.seq,
  },
})

const identity = await createIdentity({
  product,
  profileContext: { dir: profileDir, home: homeDir, name: 'web' },
  describeVersion: '0.3.1',
  minimumVersion: '0.2.2-rc.1',
})

const server = await startTransport({
  product,
  identity,
  methods: {
    'session.send': async (params, client) => ({ outcome: 'accepted' }),
  },
  capabilities: ['session.list', 'session.send'],
  features: {},
  directory: runtimeDirectory({ product }),
})
// server.endpoint: `unix:///…/profileHash8-incarnation8.sock` (or tcp://…)
// server.close():    stop accepting, abort clients, remove the socket/token
```

Handlers receive `(params, client)` where `client` exposes:

- `client.notify(method, params, onWrite?)` — send a server notification.
  `onWrite(timestamp)` receives a `process.hrtime.bigint()` submission time
  once the frame is actually written (omitted if an evicted watch frame never
  reaches the socket).
- `client.cleanups` — `Set` of per-connection cleanup functions run as
  microtasks on disconnect (watches, subscriptions, transfers, waits).
- `client.signal` — `AbortSignal` aborted when the connection closes.

## Wire invariants (must not change per product)

- One JSON object per `\n` (LF), UTF-8, no batching, no `Content-Length`.
  A frame is at most **8 MiB** before the newline; a partial frame that would
  exceed it answers `-32013 limit_exceeded` then closes.
- Request IDs are finite numbers or strings of at most **256 UTF-8 bytes**.
- `initialize` must be the first request; only it can complete the handshake.
  Protocol mismatch answers `-32011 protocol_mismatch` and closes the
  connection; the handshake times out after **5 s**.
- Handshake result: `protocol_version`, `server_version`, `product`,
  `display_name`, `projection`, `profile`, `profile_id`, `profile_dir`,
  `home_dir`, `incarnation_id`, `pid`, `started_at_unix_ms`, `capabilities`
  (always including `rpc.bulk`), `features`. If the product supplies a
  detected version, an additive `product_version` field is included.
  A client must fail the handshake when `protocol_version` is not `1`,
  `product` is missing/mismatched, or `projection` is not the expected value.
- Error codes: `-32600` invalid_request, `-32601` method_not_found, `-32602`
  invalid_params, `-32001` unsupported_capability, `-32002` not_found,
  `-32003` already_resolved, `-32004` expired, `-32005`
  guard_mismatch/version_mismatch, `-32010` incarnation_mismatch, `-32011`
  protocol_mismatch, `-32012` unavailable, `-32013` limit_exceeded, `-32014`
  unauthorized, `-32015` response_too_large, `-32016`
  create_workspace_not_found, `-32017` create_preset_not_found. A method that
  exists in the product vocabulary but is not bound answers
  `-32001 unsupported_capability`; an unknown method answers `-32601`.
- **Mandatory write fencing.** Every method in the effective fenced set must
  carry `expected_incarnation_id`: absent → `-32602 invalid_params`, different
  value → `-32010 incarnation_mismatch`. The effective set is the generic
  protocol write set (see `FENCED_METHODS`) unioned with
  `product.fencedMethods`; fencing is checked before dedupe, so a replayed
  request is fenced too.
- **Per-client watch backpressure.** A watch channel declared in the product
  spec is queued per channel. Control frames evict queued watch frames
  (collapsing them into one gap frame for that channel) before the socket is
  dropped; never the reverse. A single channel that exceeds its queued-frame
  cap (`queuedLimit`, default 256, or the `watchLimit` option) also collapses
  into one gap for that client. Queued bytes are capped at 16 MiB and queued
  frames at 1024; a frame larger than 8 MiB destroys the socket except for the
  fixed `-32015 response_too_large` result fallback that keeps correlation.
- Up to **32 connections** per instance, **64** in-flight handlers per
  connection, and `ping` is an unfenced liveness probe returning
  `{ ok, incarnation_id, uptime_ms }`.
- On POSIX the endpoint is a `0600` socket inside a `0700` non-symlink
  user-owned directory; loopback TCP is opt-in (`listen:
  'tcp://127.0.0.1:<port>'`) and requires the `0600` `<prefix>.token` bearer
  token as `auth_token`. On Windows a native helper owns the public named pipe
  and a pointer file.

## Runtime directories

`runtimeDirectory({ product, env, platform, home })` is the single resolution
function; the Rust adapter mirrors it exactly.

1. `WHALEREIN_APP_SERVER_RUN_DIR` (generic override; resolved to an absolute
   path, no product segment appended)
2. every `product.runDirEnvs` entry in order (for DSH:
   `DSH_APP_SERVER_RUN_DIR`); same absolute-path semantics
3. per-platform default `<root>/<runDirName>`:
   - macOS: `~/.whalerein-as/<runDirName>`
   - Linux: `${XDG_RUNTIME_DIR:-$HOME/.cache}/whalerein-as/<runDirName>`
   - Windows: `%LOCALAPPDATA%\whalerein-app-server\run\<runDirName>`

An unset or empty override is ignored. Only the generic variable is shared by
several products; the product variables name that product's own directory.

`legacyRuntimeDirectories({ product, env, platform, home })` resolves the
product's transition-only legacy directories (DSH: `~/.dsh-as`,
`${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as`, `%LOCALAPPDATA%\dsh-app-server\run`).
Path templates support `~/`, `$HOME`, `${VAR}`, `${VAR:-fallback}` and
`%VAR%`; a template with an unresolvable variable is skipped.

`ensurePrivateDirectory(directory, uid?)` creates and verifies the `0700`
non-symlink same-UID directory. `cleanupDeadEndpoints({directory, platform,
uid, connectTimeoutMs, kinds, log})` never throws: it connect-probes
`*.sock` entries and unlinks only dead same-UID `0600` non-symlink sockets,
re-`lstat`ing `(dev, ino)` before unlink so a racing new binder is never
killed; a paired `<prefix>.token` is removed only with a proven-dead socket.
It resolves `{removed, kept, unsafe?, skipped?}`; on Windows it returns
`skipped: 'windows'` and leaves pointer cleanup to the DACL-verifying native
helper, which never raw-unlinks. `isPrivateFile(path, {uid, mode})` exposes the
entry-level check.

## Identity

`createIdentity({ product, profileContext, describeVersion, minimumVersion })`
returns `{ profile, profile_id, profile_dir, home_dir, product_version?,
incarnation_id, pid, started_at_unix_ms }`; both directories are `realpath`ed
and the incarnation is new per process. `describeVersion` may be a string or an
async function of the profile context; `minimumVersion` (with
`assertMinimumVersion`) enforces the product's minimum. No product-specific
fields (for example a legacy `dsh_home` or a native `dsh_version`) exist in the
kit; a product plugin adds its own aliases on top of the returned object.

`loadDurableProfileId(profileDir, {file?, validate?, fallbackToHash?})` reads or
creates `<profileDir>/run/profile-id`, publishing a fully written inode with a
no-replace hard link so concurrent launches never observe a partial ID;
`EEXIST` re-reads the winner. A read-only profile falls back to the canonical
`profileHash` (disable with `fallbackToHash: false`). `profileHash(path)` is
the SHA-256 hex of the path.

Workspace-based products can derive the ID instead of storing one:
`profileId: {derive: canonicalProfileDir => string | Promise<string>}`.
`createIdentity` awaits the hook with the `realpath`ed profile directory and
validates the result with the same `/^[a-f0-9]{32,64}$/` pattern (invalid →
`Invalid app-server profile ID`). Derive mode never reads or creates
`run/profile-id`, so the ID is stable across launches and machines for the same
canonical path and changes when the workspace moves. `derive` cannot be
combined with `file` or `validate`. OpenCode-style example (profile = workspace
directory name, ID = SHA-256 of product plus canonical workspace root):

```js
import { createHash } from 'node:crypto'
import { defineProduct } from '@whalerein/app-server-kit'

const product = defineProduct({
  product: 'opencode',
  displayName: 'OpenCode',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  profileId: {
    derive: dir => createHash('sha256').update(`opencode\0${dir}`).digest('hex'),
  },
})
```

Semver helpers: `parseVersion(version)`, `compareVersions(left, right)` and
`assertMinimumVersion(version, minimum, message?)` implement semver
precedence (release > prerelease, numeric identifier < alphanumeric) and never
hardcode a product minimum.

## Product spec

`defineProduct(spec)` validates, applies defaults and freezes the spec. It
throws `TypeError` for unknown fields or invalid values; passing an existing
normalized spec returns it unchanged. `toProduct(value)` accepts either form.

| Field | Type | Default | Notes |
|---|---|---|---|
| `product` | string | required | wire product token, e.g. `dsh` |
| `displayName` | string | required | human label for the handshake |
| `projection` | string | required | normalized projection ID, e.g. `whalerein/app-server/v1` |
| `serverVersion` | semver string | required | `server_version` in the handshake |
| `runDirName` | path segment | `product` | final runtime-directory segment |
| `runDirEnvs` | string[] | `[]` | product env overrides, checked after the generic one |
| `legacyRunDirs` | `{darwin?, linux?, win32?}` of templates | `{}` | discovery only |
| `profileId` | `{file?, validate?, fallbackToHash?}` or `{derive}` | `run/profile-id`, `/^[a-f0-9]{32,64}$/`, `true` | durable ID file or derived ID |
| `knownMethods` | string[] | `[]` | bound-but-unsupported vocabulary → `-32001` |
| `fencedMethods` | string[] | `[]` | unioned with `FENCED_METHODS` |
| `dedupedMethods` | string[] | `[]` | honor `client_request_id` |
| `bulkMethods` | string[] | `[]` | `bulk.*` allowlist |
| `watchChannel` | descriptor or descriptor[] | none | collapsible watch notifications |
| `activityChannel` | `{method?, channelOf?}` | none | connection-scope activity book |
| `errorExtensions` | `Record<NAME, negative int>` | `{}` | merged into `spec.errors` |
| `pipeBase` | string | `\\.\pipe\app-server-` | Windows named-pipe prefix |
| `pipeExecutable` | string or `({arch}) => string` | none | native pipe helper |

The frozen result also exposes `protocolVersion`, `watchChannels` (always an
array), `errors` (`ERROR` merged with `errorExtensions`) and
`isProductSpec(spec)` for marker detection.

### Watch channel descriptor

```js
{
  eventMethod: 'history.batch',            // required: the notification method
  gapMethod: 'session.gap',                // default
  channelOf: params => params.watch_id,    // default
  sessionOf: params => params.session_id,  // default
  seqOf: params => params.seq,             // default
  queuedLimit: 256,                        // per-channel queue cap
  gapParams: ({channel, session, latestSeq, reason}) => ({...}),
  eventParams: ({channel, session, seq, event}) => ({...}),
  eventSeq: event => number | undefined,   // advance the watch cursor
  snapshotSeq: snapshot => snapshot?.cursor,
  trimSnapshot: snapshot => ({...snapshot, records: [], hasMore: true}),
}
```

Declare several channels (for example `history.batch` and `live.delta`) by
passing an array; each collapses independently.

## Transport API

`startTransport({product, identity, methods, capabilities, features, listen,
directory, limits, dedupe})` → `{ endpoint, close, directory }`.

- `product` is required. `identity` must provide `profile`,
  `profile_id` (32–64 lowercase hex), `profile_dir`, `home_dir` and
  `incarnation_id` (16–64 lowercase hex); `started_at_unix_ms` defaults to now.
- `methods` maps method names to `(params, client) => result | Promise`.
- `capabilities` is an array of tokens; `rpc.bulk` is appended, never
  duplicated. `features` is passed through to the handshake.
- `limits`: `initTimeoutMs` (5000), `watchLimit` (channel default or 256),
  `maxConnections` (32), `maxPendingBytes` (16 MiB), `maxPendingRequests`
  (64), `maxQueuedFrames` (1024), `maxRequestIdBytes` (256).
- `directory` defaults to `runtimeDirectory({product})`.
- `dedupe` optionally supplies a pre-created dedupe book; otherwise one is
  created when `product.dedupedMethods` is non-empty and closed with the
  server.
- On Windows the function starts the product's named-pipe helper itself and
  refuses `listen`; on other platforms it creates a Unix socket, or loopback
  TCP with a generated bearer token.

`startWindowsPipe(options)` starts the helper directly
(`{product?, executable?, pipeBase?, directory, id, incarnation, accept,
startTimeoutMs?, stopTimeoutMs?, maxConnections?}`) and rejects off Windows;
`startTransport` normally calls it for you.

`encodeFrame(message)` serializes one `jsonrpc: '2.0'` frame;
`FrameDecoder` incrementally decodes NDJSON (`push(chunk) → {frames,
overflow}`) and is exported for embedding and unit tests.

## Approvals

`createApprovalArbiter({ttlMs, capture, maxPending, maxReceipts,
maxSubscriptions})` → `{requestApproval, hold, hasPending, close, methods:
{'approval.list', 'approval.subscribe', 'approval.unsubscribe',
'approval.decide'}}`.

`capture({session, request, hasItem})` is the product hook returning extra
approval item fields (for example `audit_id`); `hasItem(predicate)` scans
pending and settled items so a product can avoid assigning one audit ID twice.
Kit-owned `approval_id`, `guard`, `version`, `created_at_unix_ms` and
`expires_at_unix_ms` always win; default item fields are `session_id`,
`tool_name`, `call_id`, `reason` and `audit_id`. Exactly one of the local
waterfall answer, a remote decision, expiry or caller abort wins; receipts
keep `winner: local|remote|null`, `decision` and `settled_at_unix_ms`.
Subscribers receive `approval.changed` with
`{subscription_id, kind, approval, winner?, decision?, settled_at_unix_ms?}`.

### Held approvals (event-sourced products)

Products whose permission requests are discovered on a native event stream
rather than raised through an in-process hook (OpenCode's `permission.asked`,
for example) register them with
`hold({approval, request?, next, signal?}) → Promise<outcome>`. The `approval`
object supplies the product-visible fields — `approval_id` (required),
`session_id`, `tool_name`, `call_id`, `reason`, optional `audit_id`,
`expires_at_unix_ms` and the CAS pair `guard`/`version`. The kit generates
`guard` when absent, defaults `version` to `1` and defaults
`expires_at_unix_ms` to `now + ttlMs` (a supplied instant is used verbatim).
`next()` is the local answerer for that request.

Held entries use the same internal shape and arbitration as `requestApproval`:
`approval.list`/`approval.subscribe` include them under the supplied
`approval_id`, `approval.decide` races the local answer with `confirmed`/
`already_resolved`/`expired` outcomes and the same
`{winner, decision, settled_at_unix_ms}` receipt (local first → `winner:"local"`,
remote first → `winner:"remote"`, abort/expiry → `winner:null`), and the caller
`signal` (or `request.signal`) aborts the hold as `cancelled`. `request` is an
optional carrier whose `signal` is temporarily replaced with the combined
caller/broker signal for the duration of `next` and restored afterwards, exactly
like `requestApproval`. The promise resolves with the winning local outcome, the
remote `allowed-once`/`rejected`, `cancelled` for an abort, or `unavailable`
for expiry/`close`. Held approvals obey `maxPending`, and a reused
`approval_id` (still pending or retained as a receipt) throws. `requestApproval`
delegates to the same internal registration path, so DSH behavior is unchanged.

## Watches

`createWatchBook({maxPerClient, pageBudget, channel, onClose})` is the
client-scoped watch registry:

- `open(client, {session_id, from_seq, questions, onClose})` → entry; throws
  `-32013` at the per-client cap and registers its cleanup in
  `client.cleanups`. The entry owns an `AbortSignal` (`entry.signal`) and
  exposes `setSnapshot`, `publishSnapshot`, `publish(event, onWrite)`,
  `gap(reason)`, `questionChanged()`, `flushQuestionChange()` and `close()`.
- `questionChanged(method?)` / `flushQuestionChange(method?)` (and
  `book.questionChanged(sessionId, method?)`) default to the kit's generic
  `question.changed` notification name; a product passes its protocol name
  (DSH passes `questions.changed`).
- `publishSnapshot()` marks the watch ready, emits `resume_unavailable` when
  `from_seq` differs from the snapshot cursor, trims the snapshot through the
  channel descriptor, emits `snapshot_too_large` when it still exceeds the page
  budget, and flushes a buffered question change afterwards.
- `publish(event, onWrite)` advances the cursor through `channel.eventSeq` and
  emits `event_too_large` instead of a frame over `pageBudget`.
- `unwatch(client, id)`, `closeClient(client)`, `closeAll()`, `get`,
  `count`, `forSession`, `questionChanged(sessionId)` and `channel`.

Without a channel the book is a pure registry: publishing helpers throw, while
`questionChanged` still emits `{watch_id, session_id}` after the watch is
ready. Product logic (native follow iterators, settlement joins, projector
calls) stays in the product plugin.

`createActivityBook({maxPerClient, method, params, onActive, onIdle})` →
`{subscribe, unsubscribe, broadcast, close, count, size, method}`; it lazily
calls `onActive` for the first subscriber and `onIdle` after the last leaves,
and `broadcast(payload)` notifies every non-aborted subscriber as
`method` + `{watch_id, ...payload}`.

## Idempotency (`client_request_id`)

`createRequestDedupe({ttlMs = 600000, maxEntries = 1024, cacheable = () =>
true, now = Date.now})` → `{run, size, clear, close}`.

`run(key, digest, execute)` resolves `{result, replayed}`:

- same key + same digest inside the TTL → cached result with `replayed: true`
  (concurrent duplicates coalesce into one execution);
- same key + different digest → `RpcError(GUARD_MISMATCH)` with
  `data.reason: 'client_request_id_reused'`;
- thrown errors are never cached and reject every waiter;
- results rejected by `cacheable` are returned but not stored;
- the map is TTL-evicted on access and bounded to `maxEntries` (oldest
  evicted; replays refresh recency).

`startTransport` wires this automatically for `product.dedupedMethods`:
`client_request_id` must be a non-empty string of at most 128 UTF-8 bytes, the
digest is `SHA-256({method, params without client_request_id})`, and replays
return `{...result, replayed: true}` for object results. Fencing runs first, so
the replayed mutation still needs the current incarnation. A server instance
owns one dedupe book (IDs are meaningless across restarts).

## Bulk transfers

`bulkQuota({limit = 100 MiB})` → `{limit, reserve(size), release(size), used()}`
is the server-wide staging budget. `bulkMethods(client, quota, invoke, {methods,
chunkSize, leaseMs, maxTransfers, inlineLimit, maxSize})` builds the
`bulk.open/write/exec/read/close` handlers; `methods` is the product
allowlist. `startTransport` wires it with `product.bulkMethods` and routes
invocations through the same fencing/dedupe gate as direct calls. Chunks are
2 MiB base64, requests are 100 MiB-capped, leases expire after 60 s and a
disconnect releases staging.

## Values helpers

`PAGE_BUDGET`, `addressOf`, `fingerprint`, `isFingerprint`,
`requiredString`, `optionalNumber`, `sessionIdOf`, `cursorFor`, `readCursor`,
`callSignal`, `boundedItems`, `asRpcError` and `combineAndRestore` are the
generic helpers the kit and products share. Product semantics (native error
tables, selection normalization, page aggregation rules) stay in the product.

## Compatibility and testing

- `engines.node >= 20`; sources deliberately avoid Node 22+-only APIs. CI
  runs the suite on Node; Bun compatibility is limited to the stable `node:*`
  subset above.
- `npm test` runs `node --test` with the package coverage gate
  (lines 90, branches 85, functions 90 over `index.js` + `src/**`); `npm run
  lint` syntax-checks `index.js`, `src` and `test`.
- Tests use `mkdtemp` runtime directories and explicit `env` overrides; they
  never write outside the temporary directory or the caller's home.

## License

AGPL-3.0-only.
