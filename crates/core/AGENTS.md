# Core (`crates/core`)

Project ID: `core`. Read the [README](README.md) and [Core architecture](../../docs/architecture/core.md) first.

- Core stays self-contained Rust. Inject `SecretStore` for credentials and an optional `DiagnosticSink` for redacted events; add no other injected capability.
- Public client surface is `api`, `conversation`, `history` and `app_state`; keep implementation modules private.
- `app_state` owns all cross-platform client business logic and policy (`whalerein_core::app_state`); its `ffi` feature exports the unified `WhaleReinMobile` UniFFI component directly from `crates/core/src/ffi`.
- `sync` is the only session/event cache writer.
- Iterate: `./repo check core`, `./repo test core --only TEXT` (use `--only app_state` for the moved app-state suites). Finish once: `./repo test core --coverage` (≥90%).
- Dependents (`cli`, `hub*`) are selected by `./repo plan`; run it before the final validation.
- Never log message contents, tool parameters, private keys or pairing tokens.
