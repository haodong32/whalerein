# `@whalerein/opencode-app-server`

Native **OpenCode v2** (`>= 2.0.0`, verified on `2.7.0`) plugin that exposes
each OpenCode workspace location over the
[WhaleRein App Server Protocol v1](../../../docs/specs/app-server-protocol-v1.md).

## Packaging & Installation

- Built with `esbuild` into one zero-dependency deterministic ESM bundle:
  `dist/whalerein-opencode-app-server.mjs`.
- Installed by WhaleRein Hub Desktop via `InstallStrategy::FileCopy` to:
  `<config>/opencode/plugins/whalerein-opencode-app-server.js`
  (OpenCode discovers `.js`/`.ts` plugin files; the first line carries the
  `// whalerein-plugin version=...` marker parsed by Rust without executing JS).
- Exports the OpenCode v2 plugin definition `{ id, setup(ctx) }` and returns a
  cleanup callback `() => server.close()` invoked on location teardown or
  plugin reload.

## Platform Support

- **macOS & Linux**: supported over private `0700` Unix domain sockets under
  `<runtime-root>/opencode/` (overridable via `WHALEREIN_APP_SERVER_RUN_DIR`).
  On macOS, Hub detects both `opencode` on `PATH` and
  `/Applications/OpenCode.app/Contents/Resources/opencode-cli` (plus
  `~/Applications/OpenCode.app`).
- **Windows**: explicitly `Unsupported` in this release until a
  product-neutral Windows Owner-DACL named-pipe helper is extracted from
  `dsh-app-server-pipe`.

## Capabilities

- **Sessions**: `session.list`, `session.create`, `session.history`,
  `session.state`, `session.wait_state`, `session.watch`, `session.unwatch`,
  `session.watch_activity`, `session.unwatch_activity`, `session.send`,
  `session.cancel`, `session.message_reply`.
- **Models**: `model.list`, `model.read`, `model.select` (persisted natively
  via `ctx.session.switchModel`).
- **Approvals**: `approval.list`, `approval.subscribe`, `approval.unsubscribe`,
  `approval.decide` (live `permission.asked`/`permission.replied` events plus
  on-demand `ctx.permission.list` hydration and single-winner arbitration via
  `@whalerein/app-server-kit`).
- **Attachments**: `attachment.open`, `attachment.pull`, `attachment.close` for
  verified local Markdown images promoted from assistant replies via
  `@whalerein/app-server-kit`.
- **Bulk transport**: `rpc.bulk` for `session.state`, `session.send`, and
  `session.history`.
- **Unadvertised** (`unsupported_capability`): `session.fork`, `session.wait`,
  `session.cancel_wait`, `queue.*`, `question.content`, `question.abort_answer`.

## Verification

```bash
pnpm --filter @whalerein/opencode-app-server run build
./repo check opencode-app-server
./repo test opencode-app-server --coverage
pnpm --filter @whalerein/opencode-app-server run e2e
```
