# WhaleRein Hub application

The native tray application. It owns the Hub service process, Cloud and
Standalone selection, pairing, owner views and the utility windows. The Host
protocol and adapter boundaries are covered by the
[Hub architecture](../../docs/architecture/hub.md); the shared Svelte
components come from [`ui`](../../ui/README.md).

## Local development

Run from the repository root:

```bash
pnpm hub      # build the UI bundle, then start the tray application
pnpm hub:ui   # browser-only UI on http://127.0.0.1:5175
```

`pnpm hub` installs workspace dependencies when `node_modules` is missing,
builds `host/desktop/ui`, then runs `cargo run -p whalerein-hub-app`. It isolates
the run:

- `WHALEREIN_HUB_STATE_DIR` defaults to `.data/hub-dev`, so SQLite state, logs
  and the single-instance lock never touch an installed Hub.
- `WHALEREIN_HUB_METRICS_ADDR` defaults to `127.0.0.1:9464`, which serves the
  read-only `/healthz`, `/readyz`, `/debug/state` and `/metrics` routes.

Existing values are respected. Logs append to
`$WHALEREIN_HUB_STATE_DIR/host/logs/hub.jsonl.<date>`:

```bash
curl -s 127.0.0.1:9464/readyz
curl -s 127.0.0.1:9464/debug/state | jq
```

The UI is embedded in the binary, so re-run `pnpm hub` after changing Svelte
sources. Extra arguments are forwarded to the binary: `pnpm hub -- --autostart`
starts the tray without opening a window.

`pnpm hub:ui` runs Vite in development mode, where the bridge falls back to the
mock fixtures. Useful query parameters: `?debug=1` (environment switch),
`?scenario=ready|codex-setup|dsh-app-server-conflict|...`, `?owner=devices` and
`?pairing=expired|paired|error|link`.