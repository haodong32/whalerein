# Core (`crates/core`)

Project ID: `core`. Owns all cross-platform client business logic, state machines, policies, persistence, and the unified `WhaleReinMobile` UniFFI export (`--features ffi`).

- **Self-contained Rust:** Inject only `SecretStore` and an optional `DiagnosticSink`.
- **Public surface:** Expose `api`, `app_config`, `app_state`, `conversation`, `history`, and `route`; keep transport, cache, security, pairing, and runtime modules private.
- **Single source of truth:** Put all client rules and projections in `app_state` (`AppController`, `AppAction`, `StoreSnapshot`, `LiveDelta`) and keep `ffi/` strictly a thin translation shell.
- **Cache authority:** `sync` is the sole session/event cache writer.
- **Privacy:** Keep message contents, tool parameters, private keys, and pairing tokens out of logs and tests.
- **Validate:** Iterate with `./repo check core` and `./repo test core --only TEXT`; finish with `./repo test core --coverage` (≥90%) and dependents from `./repo plan`.

Pointer: [crates/core/README.md](README.md) · [Core architecture](../../docs/architecture/core.md) · [AppState architecture](../../docs/architecture/app-state.md).
