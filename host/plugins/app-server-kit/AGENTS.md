# app-server-kit (`@whalerein/app-server-kit`)

Product-neutral foundations for WhaleRein local app servers. See the
[package README](README.md) for the public API and the
[App Server Protocol v1 RFC](../../../docs/specs/app-server-protocol-v1.md)
for the wire contract.

## Rules

- **Zero dependencies.** `dependencies` stays empty; use stable `node:*` APIs
  only (Node >=20 **and** Bun): no `Promise.withResolvers`, no JSON import
  attributes, guard `process.getuid`, feature-detect `socket.destroySoon`.
- **No product-specific literals.** DSH/Codex names, method sets, error codes,
  run-dir paths, pipe names and version minima belong in the product spec and
  product plugin, never in `src/`.
- **Public surface is `index.js`.** Any export change is a public API change:
  update `README.md` and the protocol RFC together.
- **Wire compatibility is frozen.** Framing, error codes, handshake fields,
  fencing, backpressure ordering and bulk envelopes must stay byte-compatible;
  change them only through a contract/RFC revision.
- **Coverage gate.** `npm test` must keep lines >=90, branches >=85, functions
  >=90 over `index.js` and `src/**`; add a test with every behavior change.
  `npm run lint` must stay clean.
- **Hermetic tests.** Use `mkdtemp` runtime directories, explicit `env`/`home`
  inputs and injected clocks; never depend on the real home directory, network,
  Windows or a pre-existing profile.
- **Platform evidence.** Windows-pipe behavior is verified on Windows only;
  gate such tests with a platform skip and never emulate a skip as evidence.

## Layout

```
index.js          public entry point (only supported import)
src/constants.js  protocol version, limits, ERROR/RpcError, FENCED_METHODS
src/product.js    defineProduct/toProduct
src/run-dir.js    runtimeDirectory, private dir, dead-endpoint cleanup
src/identity.js   profile ID/hash, semver, createIdentity
src/transport.js  NDJSON JSON-RPC server, fencing, dedupe wiring, backpressure
src/windows-pipe.js  Windows owner-DACL named-pipe client wrapper
src/bulk.js       staged bulk transfers
src/arbiter.js    approval arbitration
src/watches.js    watch and activity bookkeeping
src/idempotency.js  client_request_id dedupe
src/combined-signal.js, src/values.js  generic helpers
test/             node:test suites
```
