# Core (`crates/core`)

Project ID: `core`. Read the [README](README.md) and [Core architecture](../../docs/architecture/core.md) first.

- Core stays self-contained Rust. Inject `SecretStore` for credentials and an optional `DiagnosticSink` for redacted events; add no other injected capability.
- Public surface is `api` and `conversation` only; keep implementation modules private.
- `sync` is the only session/event cache writer.
- Iterate: `./repo check core`, `./repo test core --only TEXT`. Finish once: `./repo test core --coverage` (≥90%).
- Dependents (`cli`, `mobile-bindings`, `hub*`) are selected by `./repo plan`; run it before the final validation.
- Never log message contents, tool parameters, private keys or pairing tokens.
