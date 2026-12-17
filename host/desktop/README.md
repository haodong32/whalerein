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
`?pairing=expired|paired|error`.

## Standalone pairing

Standalone pairing needs both halves of the Access provisioning:

- `WHALEREIN_HUB_ACCESS` must name the Access base URL (`http://` is allowed
  only for loopback) when the Hub starts.
- A relay address must be configured in the Advanced window.

`begin_standalone_pairing` refuses to mint an invitation when either is
missing; the retired local `whalerein://pair?invitation=…` invitation is never
produced, so the Pairing window cannot display a QR code that current devices
cannot redeem.

The window renders the Rust `pairing_status` state machine
(`idle|waiting|paired|expired`) and polls the owner snapshot only for the
request list. The terminal `paired` outcome is recorded by the backend when an
owner approval commits (from the tray, Settings or the window itself) and
cleared by a new invitation or a cancel; the window never infers it from
paired-device diffs. (F44 residual)
