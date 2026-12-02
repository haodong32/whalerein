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

## Relay transport

`host/hub/src/transport/` implements the Host half of the relay:

- one outbound MQTT 5 connection (no listener), `HostReady`, request and
  self-status subscriptions, and `HostResult` replies;
- Noise XX handshakes with a pinned device key, Split-key channels, request
  and event AAD, and the authenticated replay window;
- encrypted query/command dispatch into the Hub for ping, capabilities, the
  source catalog, the canonical runtime diagnostics snapshot, scoped session
  lists, session info, model catalogs and selected model state, typed history
  pages, pending approvals and question batches, and the command family
  including question answers with settled receipts; ListModels returns source
  groups and CreateSession a ready lifecycle receipt; a confirmed fork registers the child alias and returns a
  fork lifecycle receipt; GetCommandResult recovers a durable command outcome
  without re-dispatch.
- watch baselines, sealed history/reset events on the Host event topic,
  version checks and unwatch; question readiness with a complete empty
  inventory; revocation closes channels and watches;
- referenced request bodies fetched from the Access relay directory with a
  Host signature and verified for length and digest before decryption;
- oversized results reserved, uploaded and finished as RESULT relay objects
  and fetched by the device through Access; an inline fallback remains for a
  refused reservation;
- pairing claims: Noise hello, fingerprint confirmation, device-key proof and
  the Host-owned grant at finish;
- HostReady with the Ed25519 authorization key Access registers for
  Host-origin HTTP signatures.

The tray starts the transport only when `WHALEREIN_HUB_HOST_ID` and
`WHALEREIN_HUB_MQTT=host:port` are provisioned, with optional
`WHALEREIN_HUB_MQTT_USER` and `WHALEREIN_HUB_MQTT_PASSWORD`; set
`WHALEREIN_HUB_MQTT_CA` to a PEM bundle to enable TLS. Setting
`WHALEREIN_HUB_ACCESS` makes the tray request a signed Access invitation
instead of minting a local Standalone one.

## Current limits

- The transport has no Access enrollment or pairing flow, no TLS
  configuration, no reference-object transfer, and no watch/event
  publication yet. Command replies currently carry an accepted receipt rather
  than the full typed result.
- Codex App Server 0.130.0 has no authoritative pending-queue verbs. The
  0.172.0 schema was also checked: it stores queued items and emits a
  `ThreadQueueChangedNotification` but exposes no queue request methods, so an
  upgrade alone does not unblock AC-32. Its approval auto-review payloads are
  explicitly unstable and are not a review contract.
- Windows packaging and process-lifetime behavior are not verified.
