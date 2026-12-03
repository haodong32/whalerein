# WhaleRein Architecture

WhaleRein remotely operates local coding-agent sessions (DSH and Codex): session
queries, live output, messages, tool approvals, interruption, and recovery.
Clients (CLI, iOS, Android) share Rust Core and connect through Access and
Mosquitto to a local Host (WhaleRein Hub or the direct DSH Host connector).

## Components

```mermaid
flowchart LR
    Clients["CLI / iOS / Android"] --> Core["Rust Core"]
    Core -->|HTTPS commands, recovery and objects| Access["Go Access"]
    Access --> DB[(PostgreSQL)]
    Access <-->|MQTT 5| Broker["Mosquitto + plugin"]
    Broker <-->|MQTT 5| Hub["Hub Host (host/hub)"]
    Broker <-->|MQTT queries, replies, control and previews| Core
    Hub -->|0600 UDS / Pipe JSON-RPC| DSH["DSH + @whalerein/dsh-app-server"]
    Hub -->|0600 UDS / stdio JSON-RPC| Codex["Codex App Server"]
```

| Component | Code | Architecture |
|---|---|---|
| Hub | `apps/hub/`, `host/hub/`, `host/adapters/` | [Tray, Host, adapters](architecture/hub.md) |
| DSH App Server | `packages/dsh-app-server/` | [Local Cordis protocol](architecture/dsh-plugin.md#dsh-app-server) |
| Shared UI | `packages/ui/` | [Soft Glass Svelte 5 package](../packages/ui/README.md) |
| Core | `core/` | [Client protocol, cache, synchronization](architecture/core.md) |
| CLI | `apps/cli/` | [Arguments, dispatch, output](architecture/cli.md) |
| Mobile | `apps/ios/`, `apps/android/`, `apps/mobile-bindings/` | [iOS guide](ios.md) |
| Access | `access/` | [Authorization, persistence, relay](architecture/access.md) |
| Direct DSH Host | `host/dsh/`, `host/runtime/` | [Direct DSH connector](architecture/dsh-plugin.md#direct-dsh-host-connector) |
| Benchmark observation | `contracts/latency/` | [Boundaries, outlets, joins](architecture/latency-observation.md) |

Core is self-contained Rust. Clients provide a `SecretStore` and can register
a `DiagnosticSink` to receive redacted events.
All product APIs, credentials, projections, and subscriptions stay behind the
adapter boundary (`host/hub/src/adapter.rs`). Access is a Go monolith backed by
PostgreSQL; forwarding work uses the same database. Deployment configuration
stays in `deploy/`.

## State ownership

| Fact | Authority | Copies |
|---|---|---|
| Session content and actions | Agent (DSH / Codex) | Core caches session data. |
| Agent identity, command journal and dedup | Host (`agents`, journal) | Access stores status; Core stores a projection. |
| Source history view/cursor | Product adapter | Core stores an applied opaque cursor. |
| Transport grants and revocation | Access / Host | Host enforces local fence; Access enforces relay admission. |
| Directory summary counts | Host (signed `HostReady`) | Access and Central verify signature and track server freshness. |
| Local client presence | Hub (`OwnerSnapshot`) | Local-only; remote views receive counts only. |
| MQTT connection | Broker | Access derives presence. |
| Client connection/channel | Core runtime | Memory only. |

## Request and event paths

```text
Command: Core --HTTPS--> Access/PostgreSQL --MQTT--> Host
Result:  Host --MQTT--> Access/PostgreSQL --HTTPS result read--> Core
Query:   Core --MQTT query lane--> Access --MQTT request--> Host
Reply:   Host --MQTT result--> Access --MQTT reply--> Core
Event:   Host --MQTT--> Access --MQTT device topic--> Core
Preview: Host --MQTT QoS 0 device live topic--> Core
```

After pairing, Noise handshakes and session queries use the MQTT 5 query lane;
durable commands still use `POST /v1/hosts/{host_id}/requests` with the exact
`POST /v1/requests/{request_id}/heartbeat` and an authoritative result read by
`request_id`. Session operations have no separate HTTP routes, and the retired
post-pairing HTTPS handshake/query path is not a fallback. The Host opens
outbound connections only and exposes no inbound listener.

[`whalerein.proto`](../proto/v1/whalerein.proto) is the only message schema:
proto3 JSON over HTTPS, binary protobuf over MQTT. The
[wire contract](../proto/v1/WIRE.md) defines topics, framing, errors, and IDs.

| Field | Purpose |
|---|---|
| `request_id` | Request/result correlation. |
| `command_id` + `payload_digest` | Control idempotency; a changed digest is rejected. |
| `trace_id` | Diagnostic correlation only. |
| History cursor | Opaque Source-owned committed position. |
| Attempt reference | Live epoch plus generation identity; separate from committed Messages. |

```text
received      -> host_offline | rejected | host_accepted | succeeded | failed | unknown
host_accepted -> succeeded | failed | unknown
unknown       -> succeeded | failed
```

`received` means Access accepted forwarding responsibility; `host_accepted` means
the Host accepted a control. Neither implies completion. `unknown` means an
unconfirmed outcome. `host_offline`, `rejected`, `succeeded`, and `failed` are final.

## Security and recovery

Core and the Host use Noise XX with X25519, ChaCha20-Poly1305, and SHA-256.
Pairing confirms the host fingerprint from the Noise key. Each reconnect creates
a fresh channel. Access and the broker see routing metadata, not application plaintext.
Public HTTPS and MQTT require TLS.

Access commits revocation before disconnecting the device and notifying hosts.
A reconnecting host waits for revocation replay before accepting new channels.
Core verifies token rejection with Access before clearing local pairing.

The Host durably deduplicates controls. Unconfirmed commands after a crash
become `unknown` and are not automatically re-executed. Core fills event gaps or
replaces the cache with a snapshot. Offline operation is read-only.

## Deployment

The [Compose stack](../deploy/README.md) runs Access, PostgreSQL 18, and Mosquitto 2.1.4
with loopback plaintext development ports. Hub (or the direct DSH Host) runs on
the agent host. Production TLS must be configured separately; clients use advertised endpoints.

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
