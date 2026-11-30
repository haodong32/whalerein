# WhaleRein Hub

WhaleRein Hub is a native tray application that shares several locally
running agent instances through one Host identity. It is a Rust workspace:
`apps/hub` owns the tray and utility windows, `host/hub` owns the Host
service, and `host/adapters/*` own the product connectors. The Svelte
windows consume the public `packages/ui` package.

## Boundaries

| Component | Owns |
|---|---|
| `apps/hub` | Native tray, on-demand settings and pairing windows, browser handoff and the local owner view. |
| `host/hub` | Authority-scoped checked set, instance registry, opaque session and approval identities, inventory reconciliation, durable command journal, per-instance isolation and dispatch. |
| `host/adapters/codex` | Codex App Server transport, thread/turn/item mapping, approvals and questions. |
| `host/adapters/dsh` | DSH Web HTTP/WebSocket mapping and the thin per-profile bridge bundle. |
| `host/hub/src/adapter.rs` | The only contract between the Host and a product. |

The Host never dispatches on a product key. Adapters receive one exact native
command, approval or question and return confirmed, rejected or unknown. They
cannot see grants, the journal, public identifiers or tray types.

## Identities

`AuthorityId` names one Cloud account/workspace or Standalone installation.
Grants, the checked set, store consent, session aliases, approval aliases and
the journal are namespaced by it; switching authority cannot carry state over.

A durable instance registration is separate from its runtime incarnation.
Public session, approval and question ids are opaque 128-bit values generated
by the Host. Public ids never encode a path, label or endpoint.

## Admission order

For a routed operation, the Host checks:

1. protocol and routing version;
2. the device grant and the operation's classified right;
3. the checked instance and its visibility generation;
4. the adapter's advertised capability;
5. the session alias, scope proof and incarnation.

Only then does it durably admit the operation, re-check the incarnation fence
and invoke the adapter once. A transport loss after invocation is recorded as
unknown and is never retried. Reconciling an admitted row after a restart
returns unknown.

Approvals are bound to one instance, incarnation, public session and native
request. Devices verify the `whalerein/v2/approval` digest over public ids and
reviewed facts; the adapter keeps and rechecks its private native guard.

## Tray lifetime

Closing a window destroys its WebView. Quitting Hub stops remote admission,
detaches watches and releases the Host state lock. Independently owned agent
processes keep running; Hub never stops or restarts them on exit.

## Current limits

- The crate exposes the Host service but does not implement the deployed
  MQTT 5 query lane, HTTPS durable command lane, Noise channels or Cloud
  enrollment client. Device journeys are not wired yet.
- Routed session creation is not implemented in the Host dispatcher even
  though the wire schema and clients carry a selector.
- Codex App Server 0.130.0 has no authoritative pending-queue verbs.
- Windows packaging and process-lifetime behavior are not verified.
