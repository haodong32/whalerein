# Access (`services/access`)

Project ID: `access` (Go module rooted at the repository `go.mod`). Read the [README](README.md) and [Access architecture](../../docs/architecture/access.md) first.

- Access uses one node-local SQLite database. Review any additional infrastructure before introducing it; keep PostgreSQL migration fixtures independent.
- Access never parses encrypted payloads and never executes DSH business logic.
- The wire contract is `proto/v1/WIRE.md` and `proto/v1/whalerein.proto`; regenerate bindings only with `./repo proto`.
- Iterate: `./repo check access`, `./repo test access --only TEXT`. Finish once: `./repo test access --coverage` (≥90% per Go package).
- Storage changes: `./repo test storage`. Broker or transport changes: `./repo test transport`. See [testing](../../docs/testing.md#choose-checks-for-a-change).
- Never open the node SQLite file while Access is running.
