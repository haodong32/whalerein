# Host (`host`)

Project IDs: `hub`, `adapter-jsonrpc`, `hub-codex`, `app-server-kit` (Node), `hub-app-server`, `dsh-app-server` (Node), `dsh-app-server-pipe`, `hub-dsh`, `opencode-app-server` (Node), `hub-opencode`, `hub-app` (`host/desktop`). Read the [README](README.md), the [App Server Protocol v1](../docs/specs/app-server-protocol-v1.md), the [DSH plugin architecture](../docs/architecture/dsh-plugin.md) and the [OpenCode plugin architecture](../docs/architecture/opencode-plugin.md) first.

- Each product owns its sessions; reach product APIs only through its App Server plugin adapter.
- `hub-codex` tests need Unix sockets and are skipped on Windows; gate platform-specific tests with an explicit reason.
- Iterate: `./repo check hub`, `./repo test hub-dsh --only TEXT`. Finish once with `./repo test ID --coverage` for every project `./repo plan` lists.
- Use `./repo test chain --only TEXT` for CLI, relay or Rust Host journeys. Use `./repo test native-dsh --only TEXT` for native DSH or browser behavior.
- Hub UI (`host/desktop/ui`) screen, modal, or component changes require golden snapshots in `test/snapshots/index.test.mjs` (`./repo test hub-snapshot [--record] [--only TEXT]`) and visual review via `./repo report snapshots --serve`. See [docs/testing.md](../docs/testing.md).
- Never expose message contents, tool parameters or private keys in logs or tests.
