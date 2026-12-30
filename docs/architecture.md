# WhaleRein Architecture

WhaleRein remotely operates local coding-agent sessions (DSH, Codex and
OpenCode): session queries, live output, messages, tool approvals,
interruption, and recovery. Clients (CLI, iOS, Android) share Rust Core and
connect through Access's WebSocket data plane to a local WhaleRein Hub Host.

## Components

```mermaid
flowchart LR
    Clients["CLI / iOS / Android"] --> Core["Rust Core"]
    Core -->|HTTPS commands, recovery and objects| Access["Go Access"]
    Access --> DB[(Node-local SQLite)]
    Access <-->|WebSocket channels| Hub["Hub Host (host/hub)"]
    Access <-->|WebSocket queries, replies, control and device live| Core
    Hub -->|0600 UDS / Pipe, App Server Protocol v1| DSH["DSH + @whalerein/dsh-app-server"]
    Hub -->|0600 UDS, App Server Protocol v1| OpenCode["OpenCode + @whalerein/opencode-app-server"]
    Hub -->|owned stdio JSON-RPC / CODEX_HOME| Codex["Codex App Server"]
```

| Component | Code | Architecture |
|---|---|---|
| Hub | `host/desktop/`, `host/hub/`, `host/adapters/` | [Tray, Host, adapters](architecture/hub.md) |
| DSH App Server | `host/plugins/dsh-app-server/` | [Cordis plugin and App Server Protocol v1 normalization](architecture/dsh-plugin.md#dsh-app-server) |
| OpenCode App Server | `host/plugins/opencode-app-server/` | [Native OpenCode plugin and App Server Protocol v1 normalization](architecture/opencode-plugin.md#opencode-app-server) |
| App Server protocol | `host/plugins/app-server-kit/`, `host/adapters/app-server/` | [App Server Protocol v1](specs/app-server-protocol-v1.md), kit and generic Rust adapter |
| Shared UI | `ui/` | [Soft Glass Svelte 5 package](../ui/README.md) |
| Core | `crates/core/` | [Client protocol, cache, synchronization](architecture/core.md) |
| App state | `crates/core/src/app_state/` | [Cross-platform state machine and policy](architecture/app-state.md) |
| CLI | `apps/cli/` | [Arguments, dispatch, output](architecture/cli.md) |
| Mobile | `apps/ios/`, `apps/android/`, `crates/core/src/ffi/` | [iOS guide](ios.md) |
| StreamMarkdown | `crates/stream-markdown-core/`, `apps/ios/WhaleRein/StreamMarkdown/`, `apps/android/stream-markdown-compose/` | [Arena IR, rendering and performance](stream-markdown.md) |
| Access | `services/access/` | [Authorization, persistence, relay](architecture/access.md) |
| Benchmark observation | `contracts/latency/` | [Boundaries, outlets, joins](architecture/latency-observation.md) |

Core is self-contained Rust. Clients provide a `SecretStore` and can register
a `DiagnosticSink` to receive redacted events. Cross-platform client policy
(delivery choice, effective model/effort, catalog staleness, optimistic-send
reconciliation, approval/question transitions) lives in the `app_state` module
of `crates/core`. Shells render its `StoreSnapshot` values, apply `LiveDelta`
increments and dispatch `AppAction`; they never re-derive those rules. The CLI
drives the same controller headlessly.
All product APIs, credentials, projections, and subscriptions stay behind the
adapter boundary (`host/hub/src/adapter.rs`). Access is a Go monolith backed by
node-local SQLite and uses the same database for forwarding work. Deployment configuration
stays in `deploy/`.

`crates/cloud-account` is the one shared client crate for Cloud account
concerns: environment catalogue, HTTP calls, session validation, the
`SecretStore` boundary (memory, file and OS keyring) and the permit renewal
policy. Core re-exports its secret store and delegates renewal to it, and the
desktop uses the same store instead of a private keychain implementation, so
credential handling and renewal timing cannot drift between clients.

`crates/stream-markdown-core` is the one shared Markdown parse/highlight kernel.
It is a plain Rust library with no WhaleRein, UI, IO or network dependency; Core
exposes it to the mobile shells through a UniFFI projection and each shell
renders the same flat arena IR with its own native component
(`StreamMarkdown` on iOS, `:stream-markdown-compose` on Android). Colours,
fonts, spacing, localisation, clipboard and link navigation stay in the
components, so the kernel and both renderers can be extracted into independent
packages. See [StreamMarkdown](stream-markdown.md).

## Repository boundaries

Dependencies flow from verification and deployment to applications, then to
host runtimes and services, shared libraries, and cross-component contracts.

| Role | Directories |
| --- | --- |
| Verification, deployment and engineering | `tests/`, `deploy/`, `tools/` |
| Deliverable applications | `apps/` |
| Host runtimes, adapters and plugins | `host/` |
| Server processes and their shared Go packages | `services/` |
| Shared Rust libraries, FFI and UI | `crates/`, `ui/` |
| Wire schemas and cross-component contracts | `proto/`, `contracts/` |
| Maintained documentation and brand assets | `docs/`, `assets/` |

Keep protocol bindings independent of Access. Access and Cloud share the Go
identity and route-proof packages under `services/access/pkg/`. Access
implementation packages stay under `services/access/internal/`.

## State ownership

| Fact | Authority | Copies |
|---|---|---|
| Session content and actions | Agent (DSH / Codex / OpenCode) | Core caches session data. |
| Agent identity, command journal and dedup | Host (`agents`, journal) | Access stores status; Core stores a projection. |
| Source history view/cursor | Product adapter | Core stores an applied opaque cursor. |
| Transport grants and revocation | Access / Host | Host enforces local fence; Access enforces relay admission. |
| Directory summary counts | Host (signed `HostReady`) | Access and Central verify signature and track server freshness. |
| Local client presence | Hub (`OwnerSnapshot`) | Local-only; remote views receive counts only. |
| WebSocket connection | Access registry | Access derives presence and meters bytes. |
| Usage collection (per-node counters, report batches) | Access (`meter`) | Durable outbox in SQLite; Cloud dedupes by `(node, incarnation, seq)`. |
| Billing ledger, node cost and NIC reconciliation | Cloud (`limits`, `node_usage_daily`, `node_nic_daily`) | Access keeps no day/month rollups. |
| Device-facing command record (delivery queue, answer cache, notices, revocation fence) | Access `requests` (SQLite) | None: the Host journal holds execution truth, not the device-facing answer. |
| Command execution truth (admitted → finished, journal) | Host journal | Access stores only the returned outcome for device polls. |
| Workspace blocks and quota decisions | Cloud (`limits`); Access `blocks` only enforces | Access mirrors the durable block rows and kicks blocked Devices. |
| Usage and limit audit | Cloud (`limits_audit`, usage rows) | Access logs only; no local audit replica. |
| Client connection/channel | Core runtime | Memory only. |

## Metering and enforcement boundary

`services/access/internal/meter` counts bytes only: it turns transport
counters and relay bodies into attributed deltas, folds them into UTC-minute
windows and hands durable `usage_batch` events to the Cloud sync outbox. It owns
no billing period, no day/month rollup and no enforcement decision.
`services/access/internal/blocks` owns enforcement alone: it applies Cloud's
`workspace_block` command, keeps the blocked-principal set, pushes it to clients
and kicks Device connections. NIC counter IO lives in
`services/access/internal/hostnic`.

Cloud is the single accounting authority: `limits` compares the ledger against
the effective quota, records `usage_monthly`, `node_usage_daily`,
`node_nic_daily` and the audit log, and publishes blocks. Keeping the rollups
only in Cloud is what removes the duplication without dropping billing, audit
or blocking: Access remains an offline-capable collector whose batches are
deduplicated by node, incarnation and sequence.

### Why Access keeps the `requests` table

`requests` is not a duplicate of the Host journal. It holds the facts only the
device-facing gateway can own: the outbound queue and retry state for an offline
Device, the durable answer cache a poll/receipt/heartbeat reads when the Host or
Access just restarted, the notice delivery state, the idempotent create key, and
the grant/revocation generations plus client lease that make admission
fail-closed. The Host journal owns execution truth (admitted, running, finished)
and records no device-facing queue. Deleting `requests` would have to move those
four guarantees somewhere else and would change offline/recovery/revocation
semantics, so it stays as the single Access-side authority; the schema is not
split further because a split adds migration and dual-read risk with no
user-visible gain.

## Request and event paths

```text
Command: Core --HTTPS--> Access/SQLite --WS host request--> Host
Result:  Host --WS host result--> Access/SQLite --HTTPS result read--> Core
Query:   Core --WS device query--> Access --WS host request--> Host
Reply:   Host --WS host result--> Access --WS device reply--> Core
Event:   Host --WS host event--> Access --WS device event--> Core
Preview: Host --WS device/{id}/live (direct, best effort)--> Access --WS device/{id}/live--> Core
```

Previews are published directly by the Host on the granted Device's `/live`
channel and are never relayed on the retired Host `.../live` channel or the
control `event` lane; Access authorizes and delivers them best effort without a
durable copy (see [WIRE](../proto/v1/WIRE.md#live-delivery-class)).

After pairing, hybrid SIGMA-I handshakes and session queries use the WebSocket query lane;
durable commands use the device request channels (`command`, `heartbeat`,
`read`) and their server-origin replies. Session operations have no separate HTTP routes, and the retired
post-pairing HTTPS handshake/query path is not a fallback. The Host opens
outbound connections only and exposes no inbound listener.

[`whalerein.proto`](../proto/v1/whalerein.proto) is the entry point for the v1 message schemas. Messages use
proto3 JSON over HTTPS and binary protobuf over WebSocket. The
[wire contract](../proto/v1/WIRE.md) defines channels, framing, errors, and IDs.

| Field | Purpose |
|---|---|
| `request_id` | Request/result correlation. |
| `command_id` + `payload_digest` | Control idempotency; a changed digest is rejected. |
| `trace_id` | Diagnostic correlation only; never inspected for routing. |
| `EventEnvelope.catalog_changed` | Explicit Host-authored catalog-invalidation marker on Control events; additive, old readers ignore it. |
| History cursor | Opaque Source-owned committed position. |
| Attempt reference | Live epoch plus generation identity; separate from committed Messages. |

Catalog invalidation is classified by `DeliveryClass::Control` plus
`EventEnvelope.catalog_changed`, never by `trace_id`. Hosts keep the stable
diagnostic value `trace_id="catalog"` on those events for pre-marker clients
that still special-case it; a pre-marker Host omits the marker and a current
client tolerates its absence as ordinary Control, not catalog changed. See the
[wire contract](../proto/v1/WIRE.md#typed-conversations-watches-and-synchronization).

```text
received      -> host_offline | rejected | host_accepted | succeeded | failed | unknown
host_accepted -> succeeded | failed | unknown
unknown       -> succeeded | failed
```

`received` means Access accepted forwarding responsibility; `host_accepted` means
the Host accepted a control. Neither implies completion. `unknown` means an
unconfirmed outcome. `host_offline`, `rejected`, `succeeded`, and `failed` are final.

## Security and recovery

Core and Hub share `crates/crypto` for hybrid identities,
SIGMA-I, records, replay windows and attachment STREAM framing. Protocol v1
uses ephemeral X25519 and ML-KEM-768, with Ed25519 and ML-DSA-65
authentication. Pairing confirms the fingerprint of the authenticated hybrid
Host identity: an HTTPS invitation carries that fingerprint as an out-of-band
`fp` parameter, so Core verifies the Noise responder against the QR code without
a manual comparison, while plaintext invitations (whose QR could not protect the
value) keep the manual confirmation page. Access observes routing metadata only;
E2EE payloads stay opaque. Public HTTPS and WebSocket negotiate TLS 1.3 with `X25519MLKEM768`.

Access commits revocation before disconnecting the device and notifying hosts.
A reconnecting host waits for revocation replay before accepting new channels.
Core verifies token rejection with Access before clearing local pairing.

The Host durably deduplicates controls. Unconfirmed commands after a crash
become `unknown` and are not automatically re-executed. Core fills event gaps or
replaces the cache with a snapshot. Offline operation is read-only.

## Deployment

The [Compose stack](../deploy/README.md) runs one Access container with node-local
SQLite and its in-process WebSocket data plane on loopback development ports. Hub runs on the agent host. Production TLS must be configured separately; clients use advertised endpoints.

## Access operating modes

The same open-source Access binary supports two operating modes: Standalone mode
with local administration, invitation pairing and local Hub owner approval; and
External account mode using an official or operator-provided account service
through the [external account protocol](architecture/external-account-protocol.md).
Both can be self-hosted. See
[access-evolution](architecture/access-evolution.md) for the multi-region
evolution background.

See [security](security.md) for trust/credential rules and [testing](testing.md)
for validation requirements.
