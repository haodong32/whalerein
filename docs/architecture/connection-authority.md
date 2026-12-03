# Connection, Device Policy, and Authority

This document is the implementation contract for the connection-state and
managed-Device refactor. Compatibility with the previous partial paths is
explicitly not a goal.

## Invariants

1. **One connection truth.** Every CLI output about a Host's live connection is
   derived from `core::api::ConnectionSnapshot`. There is no second
   directory-derived "online" claim.
2. **Access fails closed at startup.** External mode requires a Host client
   probe, a Host enforcer, a Device-session store, and a broker policy
   publisher. A missing dependency aborts startup; it must never become a
   runtime `host enforcement is unavailable` response.
3. **One managed-session policy path.** A managed Device session either
   produces a broker policy containing the current authorized Host grants, or
   returns an explicit `Denied`/`Unavailable` result. It never returns an
   empty policy that is indistinguishable from success.
4. **Authority delivery is observable.** Publishing authority to a Host has an
   explicit `pending` / `delivered` / `failed(reason)` state. A managed session
   is not advertised as usable until delivery succeeds.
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
- **Access**: durable Device session, broker policy, authority publisher,
  Host enforcement. Startup validates dependencies.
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
- Coupling broker policy writes and authority ACKs into one synchronous
  transaction.
