# Client environment contract

The official environment catalog is embedded in Rust Core. CLI and mobile
select the client instance TOML described in the [Core architecture
guide](../../docs/architecture/core.md#client-instance) and the [CLI
guide](../../apps/cli/README.md). The corpus also retains the retired version 1
environment document and its stable validation results as a historical record.

| File | Meaning |
| --- | --- |
| `catalog.json` | Built-in official environments: service identity, mode, API/issuer origins, native registration, trust defaults and the environment token the service metadata must report. |
| `cases.json` | Historical golden corpus for the retired version-1 environment document: per fixture, the normalized document, the stable error code and expected resolution results. No current code or test reads it. |
| `fixtures/valid/*.toml` | Historical valid version-1 environment documents; no current code or test reads them. |
| `fixtures/invalid/*.toml` | Historical documents that had to be rejected without rewriting; no current code or test reads them. |

## Current usage

`catalog.json` is the only file in this directory consumed by current code.
Rust Core embeds it with `include_str!`
(`crates/core/src/configuration/document.rs`), revalidates its schema,
built-in set and origins on every open, and resolves the built-in `local`,
`staging` and `production` environments from it. The iOS binding fingerprint
includes `catalog.json`, and the Linux integration builder reads this contract
directory from its frozen public source.

`cases.json` and `fixtures/` are not read by current code or tests. The
`[environments.<name>]` environment-document parser, import and patch support
that defined the version 1 environment document are no longer part of Core.
Current clients use the explicit client instance TOML (`version = 1`,
`service`, `data_dir`, optional `cloud_environment`, CA and transport fields)
documented in [Core architecture](../../docs/architecture/core.md#client-instance).
The retired schema, rules, error codes and normalized shapes below are kept
only as historical reference; reintroducing custom environment documents would
also require restoring a parser and a test that drives this corpus.

## Historical version-1 environment document

The sections below describe the retired format and are not current
client-configuration behavior.

### Document schema (version 1)

```toml
version = 1                              # required, integer, exactly 1
environment = "production"               # optional; validated identifier

[environments.<name>]
label = "Display label"                  # optional
mode = "account" | "standalone"          # required for custom entries
api_origin = "https://cloud.example.com" # account only, https
issuer = "https://auth.example.com/oidc" # account only, https, distinct origin
native_client_id = "whalerein-cli"       # account only
environment = "..."                      # never accepted from users

[environments.<name>.tls]
ca_provider = "system" | "mkcert" | "file"
ca_file = "/absolute/path.pem"          # required iff provider is "file"
```

Version 1 document rules:

- Only one file loads. `--config` / `config_file` beats `WHALEREIN_CONFIG`,
  which beats `~/.whalerein/config.toml`. No merge, no current-directory
  discovery.
- Built-in names (`local`, `staging`, `production`) may only be specialized
  with `label` and `tls`. Any authority or mode field is
  `authority_override`.
- Custom names are `[a-z0-9][a-z0-9-]{0,63}` and may not equal a built-in
  name.
- Account mode requires all three account fields; standalone mode forbids
  them. A hostname never implies a mode.
- Managed Access/WebSocket routes are not schema fields. `ws_url`,
  `access_url`, `region`, relay keys and similar fail as `unknown_field`.
- `ca_provider` defaults to `system` (including built-in `local`, which uses a
  publicly trusted `*.local.whalerein.com` certificate by default). `mkcert` is
  still accepted for built-in `local` when a developer uses a local mkcert CA.
  `ca_file` is required for provider `file` and resolves relative to the
  configuration file's parent directory; `~` is expanded once.
- Unknown fields, duplicate declarations, missing/non-integer/future versions
  are rejected. Absolute paths and URLs are validated without inferring
  anything from a hostname.
- Values are literal strings. No shell, JavaScript, environment-variable
  interpolation, includes, `extends` or remote synchronization.

### Stable error codes

`invalid_syntax`, `duplicate_key`, `unsupported_version`, `unknown_field`,
`invalid_identifier`, `invalid_url`, `invalid_tls`, `invalid_mode`,
`invalid_mode_fields`, `authority_override`, `unknown_environment`,
`missing_config`, `unreadable_config`, `revision_conflict`, `import_conflict`,
`import_unsupported`, `import_storage_unavailable`.

The version 1 validation order defines the first reported error:

1. read → `missing_config` / `unreadable_config`
2. parse → `invalid_syntax` / `duplicate_key`
3. version → `unsupported_version`
4. top-level shape and selection identifier → `unknown_field` /
   `invalid_identifier`
5. environments table shape → `unknown_field` / `invalid_identifier`
6. each environment in ascending name order: unknown fields, built-in
   specialization, mode fields, URLs, trust
7. selection resolution → `unknown_environment`

Errors carry a stable code plus a short non-secret message and optional
environment name. They never echo file bytes or URL credentials.

### Normalized shapes

`cases.json` `document`:

```json
{
  "version": 1,
  "environment": null,
  "environments": {
    "company": {
      "id": "company",
      "mode": "account",
      "label": "Company Cloud",
      "api_origin": "https://cloud.example.com",
      "issuer": "https://auth.example.com/oidc",
      "native_client_id": "whalerein-cli",
      "environment": null,
      "tls": {"ca_provider": "system", "ca_file": null}
    }
  }
}
```

- `environment` is `null` when the file did not declare a default.
- `id` in a normalized *document* entry is the key the file declared (for
  built-ins that is the reserved name, for example `production`). A resolved
  `definition.id` is the service identity from the catalog (`official-*`) for
  built-ins and the custom environment name otherwise.
- `environment` inside an entry is the service environment token expected from
  live metadata; it is `null` for custom entries until metadata is observed.
- Every field is present; absent values are `null`. Entries serialize in
  ascending name order.
- `tls` is `null` when the file did not declare trust; resolution applies
  defaults.

`cases.json` `resolution.expect`:

```json
{
  "environment": "company",
  "selection_source": "file",
  "definition_source": "file",
  "definition": { "...effective merged definition, same fields as above..." }
}
```

`selection_source` is `invocation`, `file` or `default`.
`definition_source` is `builtin` (catalog authority with optional label/trust
specialization) or `file` (custom entry). Resolution never falls back to
production when the selected name is unknown.

## Packaging

- Rust embeds `catalog.json` with `include_str!` from this canonical directory,
  so Core resolves built-ins outside the source tree.
- The Linux integration builder reads `contracts/client-environment` from its
  frozen public source. The resulting Core artifacts retain the embedded
  contract and can execute independently of the Cloud checkout.
