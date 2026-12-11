# Host (`host`)

Project IDs: `hub`, `adapter-jsonrpc`, `hub-codex`, `dsh-app-server` (Node), `dsh-app-server-pipe`, `hub-dsh`, `hub-app` (`apps/desktop`). Read the [README](README.md) and the [DSH plugin architecture](../docs/architecture/dsh-plugin.md) first.

- DSH owns sessions; reach its APIs only through the plugin adapter.
- `hub-codex` tests need Unix sockets and are skipped on Windows; gate platform-specific tests with an explicit reason.
- Iterate: `./repo check hub`, `./repo test hub-dsh --only TEXT`. Finish once with `./repo test ID --coverage` for every project `./repo plan` lists.
- Use `./repo test chain --only TEXT` for CLI, relay or Rust Host journeys. Use `./repo test native-dsh --only TEXT` for native DSH or browser behavior.
- Never expose message contents, tool parameters or private keys in logs or tests.
