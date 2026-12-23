# Connection, Device Policy, and Authority

This document is the implementation contract for the connection-state and
managed-Device refactor. Compatibility with the previous partial paths is
explicitly not a goal.

## Invariants

1. **One connection truth.** Every CLI output about a Host's live connection is
   derived from `core::api::ConnectionSnapshot`. There is no second
   directory-derived "online" claim.
2. **Access fails closed at startup.** External mode requires a Host client
   probe, a Host enforcer, and a Device-session store. A missing dependency
   aborts startup; it must never become a runtime
   `host enforcement is unavailable` response.
3. **One managed-session policy path.** A managed Device session is authorized
   from the verified App-session permit plus the durable grants on each frame;
   it either resolves the exact scope or returns an explicit
   `Denied`/`Unavailable` result. There is no separate relay policy document to
   publish, and no empty-policy ambiguity.
4. **Authority is client-delivered, staged with the handshake and stateless at
   Access.** Core fetches the signed `ScopedAuthority` from Central. A fresh
   managed channel carries it in `ChannelHello.scoped_authority` on SIGMA-I
   message 1; the Host verifies the signature, scope and expiry, stages it with
   that pending handshake, and installs the channel only after the
   `ChannelFinish.session_proof` of message 3 proves the App-session key over
   the pre-finish transcript. Access keeps no `pending` / `delivered` / `failed`
   state. An established channel renews its short-lived permit through the
   stateless Access relay (`POST /v1/hosts/{host_id}/authority` ->
   `RequestKind::AUTHORITY`), and the Host refuses `proof_expected` dispatches
   until it has staged and verified a permit.
5. **Watch lifecycle has one owner per Device session.** A channel close, a
   process disconnect, or a replacement watch releases the watch permit. A new
   watch for the same Device replaces the superseded watch.
6. **Reset is atomic.** A local Cloud reset removes each stack's own volumes,
   resets the Central node directory for that stack, rotates the Access node
   incarnation, starts the stack, and verifies health. A partial reset is a
   failure, not a usable state.

## Layer boundaries

- **Core**: connection snapshots and Host views. It never infers connectivity
  from Cloud directory presence.
- **Access**: durable Device session, per-frame authorization, stateless
  authority renewal relay, Host enforcement. Startup validates dependencies.
- **Host**: authenticated Host channel, watch registry, receive generation.
  It does not own Device authorization policy.
- **CLI**: presentation only. `host list` shows directory, route, device
  access, and the last/live `ConnectionSnapshot`; `host status` refreshes the
  same snapshot.
- **Dev tooling**: stack lifecycle and reset. It uses per-stack volume names and
  an incarnation file; no manual SQL or volume surgery.

## Non-goals

- Compatibility with the legacy directory-only Host list.
- Merging Cloud and Standalone policy implementations.
- A new global watch registry abstraction.
- Reintroducing an Access-side authority publisher or delivery state machine.
