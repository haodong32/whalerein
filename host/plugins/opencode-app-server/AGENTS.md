# OpenCode App Server Plugin (`@whalerein/opencode-app-server`)

A native OpenCode v2 plugin (`>= 2.0.0`, verified on `2.7.0`) implementing the
WhaleRein App Server Protocol v1 over `@whalerein/app-server-kit`.

## Invariants

- **OpenCode v2 only.** Default export is `{ id, setup(ctx) }` returning a
  cleanup function `() => server.close()`. Do not add OpenCode v1 SDK shims.
- **Zero runtime dependencies.** `esbuild` bundles `@whalerein/app-server-kit`
  into one deterministic ESM file (`dist/whalerein-opencode-app-server.mjs`)
  whose only imports are `node:*` builtins.
- **Install name is `whalerein-opencode-app-server.js`.** OpenCode discovers
  `.ts`/`.js` plugin files under `<config>/opencode/plugins/`.
- **Keep `setup(ctx)` fast and non-blocking.** OpenCode v2 enforces a 5-second
  plugin boot timeout; `setup(ctx)` only validates identity (`ctx.app.version`),
  starts the Unix socket, and launches the background `ctx.event.subscribe()`
  pump. Never call `ctx.session.prompt()` during `setup(ctx)`.
- **Unix only (for now).** macOS and Linux are supported; Windows is gated off
  until a product-neutral Windows named-pipe helper is bundled.

## Commands

```bash
pnpm --filter @whalerein/opencode-app-server run build
./repo check opencode-app-server
./repo test opencode-app-server --coverage
pnpm --filter @whalerein/opencode-app-server run e2e
```
