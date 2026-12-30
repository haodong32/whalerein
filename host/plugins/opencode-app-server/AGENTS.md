# OpenCode app server — package rules

This package is the native OpenCode plugin implementation of the WhaleRein App
Server Protocol v1. Read the package [README](README.md) and the
[RFC](../../../docs/specs/app-server-protocol-v1.md) before changing it.

## Invariants

- **One default export.** OpenCode invokes *every exported function* of a plugin
  module and fails the module if it also exports a non-function value. `src/index.js`
  exports exactly one default async function returning `{event, config, dispose}`;
  helpers stay in sibling modules and nothing else is exported from the entry.
  The built bundle must keep exactly one default export.
- **Zero runtime dependencies and no third-party imports.** `src/**` imports only
  `node:*` and `@whalerein/app-server-kit`. `@opencode-ai/plugin`/`@opencode-ai/sdk`
  are pinned devDependencies/types references only. The kit is bundled into the
  artifact; the installed `.js` file is self-contained.
- **Install name is `whalerein-opencode-app-server.js`.** OpenCode 1.19.6
  discovers `.ts`/`.js` plugin files only (a `.mjs` file is silently ignored).
  The built artifact keeps `dist/whalerein-opencode-app-server.mjs` and the Hub
  copies it to `<config>/opencode/plugins/whalerein-opencode-app-server.js`.
  Never change the metadata banner's field order or values:
  `// whalerein-plugin version=<pkg.version> protocol=1 projection=whalerein/app-server/v1 product=opencode`.
- **No instance-scoped native call during bootstrap.** `server()` runs inside
  OpenCode directory-instance creation; calling `client.path.get()`,
  `session.*`, `config.providers()` etc. from it deadlocks (verified on 1.19.6).
  `server()` may only use `/global/health`; everything else runs from RPC/event
  handling after initialization.
- **Never log or export content.** Message text, reasoning, tool arguments,
  approval metadata, prompts, file paths and tokens never enter logs, errors,
  fixtures or commit messages. Error messages are fixed strings; the retry notice
  drops the provider error body; approval items carry only display-safe fields.
- **Normalize at the source.** Native OpenCode event names, payload JSON and
  sequence arithmetic must not leak onto the wire; map them in `normalize.js` /
  `history.js` / `live.js` and keep the RFC v1 shape. Unknown events and part
  types are ignored, never guessed at.
- **The kit is not edited from here.** Transport, identity, arbiter, watches,
  dedupe and bulk staging belong to `host/plugins/app-server-kit`; changes there
  need their own contract/tests.
- **Platform gate.** macOS/Linux only. `createAppServer` refuses to start on
  Windows; tests that need the product surface must gate explicitly.

## Commands

```bash
pnpm --filter @whalerein/opencode-app-server build   # deterministic dist bundle
pnpm --filter @whalerein/opencode-app-server lint    # node --check for src/test/scripts
pnpm --filter @whalerein/opencode-app-server test    # unit tests + coverage gate
OPENCODE_BIN=/path/to/opencode-1.19.6 node scripts/e2e.mjs
```

- Coverage gate (enforced by the `test` script over `src/**`): lines ≥ 90,
  branches ≥ 85, functions ≥ 90. Keep it passing; new branches need tests.
- `test/build.test.js` builds the artifact itself, so tests must not depend on a
  prebuilt `dist/` (it is gitignored) and the build script must stay
  working-directory independent.
- `scripts/e2e.mjs` needs real OpenCode 1.19.6 (`OPENCODE_BIN` or `opencode` on
  PATH) and runs fully offline against the in-process stub provider. Do not
  weaken its assertions; record the PASS summary as acceptance evidence.
- Do not commit `dist/` or OpenCode/HOME runtime state.
