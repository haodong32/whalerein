# OpenCode App Server Plugin Architecture

## Overview

WhaleRein integrates with **OpenCode v2** (`>= 2.0.0`, verified on `2.7.0`)
through a native single-file plugin (`@whalerein/opencode-app-server`) that
speaks the [WhaleRein App Server Protocol v1](../specs/app-server-protocol-v1.md)
using the shared `@whalerein/app-server-kit` transport, identity, watch, bulk,
and approval-arbiter primitives.

On the Hub side, `host/adapters/opencode` (`whalerein-hub-opencode`) is a thin
product spec (`OPENCODE_SPEC`) over the product-agnostic
`whalerein-hub-app-server` engine. Core, iOS, Android, and CLI require zero
OpenCode-specific code.

## Plugin Packaging & Installation

- **Artifact**: `pnpm --filter @whalerein/opencode-app-server run build`
  bundles `src/` and `@whalerein/app-server-kit` via `esbuild` into one
  deterministic, zero-dependency ESM file:
  `host/plugins/opencode-app-server/dist/whalerein-opencode-app-server.mjs`.
- **Metadata header**: Line 1 carries
  `// whalerein-plugin version=<semver> protocol=1 projection=whalerein/app-server/v1 product=opencode`
  so Rust inspects installed versions without executing JS.
- **Install strategy**: Hub uses `InstallStrategy::FileCopy` to copy the
  artifact to `<config>/opencode/plugins/whalerein-opencode-app-server.js`
  (OpenCode discovers `.js`/`.ts` files under `<config>/opencode/plugins/`).
- **Binary detection**: On Unix, `OPENCODE_SPEC` probes `WHALEREIN_OPENCODE_BIN`
  (override), `opencode` on `PATH`, and on macOS
  `/Applications/OpenCode.app/Contents/Resources/opencode-cli` plus
  `~/Applications/OpenCode.app/Contents/Resources/opencode-cli`.
- **Platform gate**: macOS and Linux are supported; Windows is explicitly
  `Unsupported` until a product-neutral Owner-DACL named-pipe helper is
  extracted from `dsh-app-server-pipe`.

## OpenCode v2 Runtime Lifecycle

- **Entry point**: Default export is the OpenCode v2 plugin definition:
  `{ id: "whalerein-opencode-app-server", async setup(ctx) { ...; return () => server.close() } }`.
- **Multi-workspace aggregation**: OpenCode v2 invokes `setup(ctx)` once per
  opened workspace location (`ctx.location.directory`) inside the same
  `opencode-cli` process. The plugin shares one in-process App Server singleton
  (via a `globalThis` symbol slot, `profile: "Local"`,
  `profile_id = sha256("opencode\0" + canonical_config_dir)`) across all active
  workspaces, routing RPCs by `session_id` / `cwd` and deduplicating events by
  `event.id` and `location.directory`. Mobile clients group sessions by each
  session's `cwd`.
- **Non-blocking bootstrap**: OpenCode v2 enforces a 5-second plugin boot
  budget. `setup(ctx)` validates `ctx.app.version >= 2.0.0`, cleans dead
  sockets, starts the private `0700` Unix socket under `<runtime-root>/opencode/`,
  and starts the background `ctx.event.subscribe()` async-iterator pump.
- **Teardown**: The returned cleanup function stops the event iterator, closes
  active watches/approvals, and removes the Unix socket on location dispose or
  plugin reload.

## Protocol Mapping

- **Sessions**: `ctx.session.{list, get, context, create, prompt, interrupt, switchAgent}`
  map to `session.{list, state, wait_state, history, watch, unwatch, watch_activity, unwatch_activity, create, send, cancel, message_reply}`.
  Internal v2 plumbing records (`agent-switched`, `model-switched`,
  `location-switched`, `synthetic`, `system`, `skill`, `idle`) are filtered out
  of normalized conversation history.
- **Live streaming**: `ctx.event.subscribe()` maps `session.execution.started`,
  `session.text.{delta, ended}`, `session.reasoning.{delta, ended}`,
  `session.step.{started, ended, failed}`, `session.inbox.delivered`, and
  `session.execution.{succeeded, failed, interrupted}` / `session.idle` onto
  `run_phase`, `live.{started, delta, reset, ended}`, and `history.batch`.
- **Models**: `ctx.model.{list, default}`, `ctx.provider.list`,
  `ctx.session.get`, and `ctx.session.switchModel` back `model.{list, read, select}`
  with `effect_scope: "session"`. Catalog cache invalidates on `model.updated`
  and `provider.updated`.
- **Approvals**: `permission.asked` / `permission.replied` events plus
  on-demand `ctx.permission.list({ sessionID })` hydration feed the kit's
  single-winner arbiter (`approval.{list, subscribe, unsubscribe, decide}`),
  posting `once` / `always` / `reject` to `ctx.permission.reply`.
- **Unadvertised methods**: `session.fork`, `session.wait`, `session.cancel_wait`,
  `queue.*`, `question.*`, and `attachment.*` are intentionally unadvertised
  and return `unsupported_capability`.

## Verification

- **Unit tests (≥90% coverage)**: `./repo test opencode-app-server --coverage`
  and `./repo test hub-opencode --coverage`.
- **Real OpenCode v2 E2E**: `pnpm --filter @whalerein/opencode-app-server run e2e`
  boots the real local OpenCode v2 server (`opencode` or macOS `OpenCode.app`)
  across two workspaces and verifies handshake, session CRUD, native model
  persistence, history plumbing filtering, watch notifications, capability
  gating, and multi-workspace profile isolation.
