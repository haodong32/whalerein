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

## Self-hosted (Standalone) enrollment

A self-hosted server is connected from Settings with a one-time enrollment code:

1. On the server, run `whalerein-access enroll-host`. It prints exactly one
   `whalerein://enroll?v=1&access=...&token=...` line.
2. In Hub Settings, choose **Connect self-hosted server**, paste the code and a
   display name. For a self-signed HTTPS deployment, expand the certificate
   field and import the server CA (PEM, 256 KiB limit).
3. The window shows the three diagnostics: reachability and TLS of the server
   origin, redemption of the enrollment token with the signed Host proof, and a
   real WebSocket handshake on the relay.

Only a full pass persists the profile: `service.json` then holds the Access
origin, the advertised `/v1/ws` endpoint, the Host id, the display name, the
opaque authority id, the one-time relay credential and the CA path. The file is
owner-only (`0600`) and the relay credential never appears in a projection, log
or diagnostic export. The enrollment code itself is single-use and never
persisted; if the WebSocket step fails, mint a new code after fixing the proxy
or certificate.

Display names are clamped to the wire budget: a Standalone owner name may be up
to 120 characters locally, but the enrollment request and the HostReady
directory summary send at most 64 bytes, and the directory summary is truncated
to 64 bytes. A Cloud Hub clamps its OS machine name to 64 bytes at the source,
so Cloud enrollment, the Host directory and Hub settings agree. See
[Hub current limits](../../docs/architecture/hub.md#current-limits).

A `service.json` from an older build (a `host:port` relay, possibly fed by
`WHALEREIN_HUB_ACCESS`) is shown as a re-enrollment hint. No environment variable
configures the standalone relay any more.

`begin_standalone_pairing` mints an Access-issued invitation from the persisted
server profile and its CA. It refuses while no server is bound or the relay has
not been composed by the runtime, instead of displaying a QR code that cannot
be redeemed at all. A composed-but-disconnected relay can still mint an
invitation; the pairing window waits for the link to recover or the invitation
to expire. Switching to Cloud keeps the enrollment dormant (the code is a
one-time server-issued secret); switching back reuses it. Disconnecting clears
the binding, stops the relay and removes the imported CA.

The window renders the Rust `pairing_status` state machine
(`idle|waiting|paired|expired`) and polls the owner snapshot only for the
request list. The terminal `paired` outcome is recorded by the backend when an
owner approval commits (from the tray, Settings or the window itself) and
cleared by a new invitation or a cancel; the window never infers it from
paired-device diffs. (F44 residual)
