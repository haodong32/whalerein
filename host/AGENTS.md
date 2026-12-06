# Host (`host`)

Project IDs: `hub`, `adapter-jsonrpc`, `hub-codex`, `dsh-app-server` (Node), `dsh-app-server-pipe`, `hub-dsh`, `hub-app` (`apps/hub`). Read the [README](README.md) and the [DSH plugin architecture](../docs/architecture/dsh-plugin.md) first.

- DSH owns sessions; reach its APIs only through the plugin adapter.
- `hub-codex` tests need Unix sockets and are skipped on Windows; gate platform-specific tests with an explicit reason.
- Iterate: `./repo check hub`, `./repo test hub-dsh --only TEXT`. Finish once with `./repo test ID --coverage` for every project `./repo plan` lists.
- Real DSH or browser behavior: `./repo test native-dsh` (highest cost). Prefer FakeDSH with `./repo test chain --only TEXT`.
- Never expose message contents, tool parameters or private keys in logs or tests.
