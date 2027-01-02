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
  `/readyz` answers `503 not_ready` until the selected service has a composed,
  ready relay: a fresh or signed-out Cloud Hub and a Standalone profile whose
  transport failed to compose are not ready. The JSON check shape is unchanged.

Existing values are respected. Logs append to
`$WHALEREIN_HUB_STATE_DIR/host/logs/hub.jsonl.<date>`:

```bash
curl -s 127.0.0.1:9464/readyz
curl -s 127.0.0.1:9464/debug/state | jq
```

The UI is embedded in the binary, so re-run `pnpm hub` after changing Svelte
sources. Extra arguments are forwarded to the binary: `pnpm hub -- --autostart`
starts the tray without opening a window.

Debug (`dev`) builds do not offer **Launch at login** and do not register the
autostart plugin, so a `pnpm hub` run can never replace the installed Hub's
login item or be started later without the isolated state directory. `preview`
keeps its own `WhaleRein Hub Preview` login item and `prod` keeps
`WhaleRein Hub`; both still launch with `--autostart` (which stays in the tray,
including when a second instance receives the forwarded arguments).

`pnpm hub:ui` runs Vite in development mode, where the bridge falls back to the
mock fixtures. Useful query parameters: `?debug=1` (dev environment switch),
`?channel=preview` (preview environment switch),
`?scenario=ready|codex-local|dsh-app-server-conflict|...`, `?owner=devices` and
`?pairing=expired|paired|error`.

## Build channels

Hub uses the same three-channel axis as iOS (`dev`, `preview`, `prod`):

| Channel | Build switch | Bundle / Keyring ID | Display name | Cloud environment switch |
| --- | --- | --- | --- | --- |
| `dev` | `debug_assertions` (`pnpm hub`) | `com.whalerein.hub` | `WhaleRein Hub` | on (`DEBUG`) |
| `preview` | `--features preview --config tauri.preview.conf.json` | `com.whalerein.hub.preview` | `WhaleRein Hub Preview` | on (`PREVIEW`) |
| `prod` | release default (no `preview` feature) | `com.whalerein.hub` | `WhaleRein Hub` | off (fail-closed `Production`) |

`preview` uses the brand lime-on-dark icon set under `host/desktop/icons/preview/`
and isolates app data, OS Keychain/Credential Manager entries, single-instance
locks, and autostart registration from `prod`, so both installs can run
side-by-side on macOS and Windows. Ad Hoc packaging scripts
(`scripts/export-macos.sh`, `scripts/export-windows.ps1`) default to `preview`
and accept `--channel prod` / `-Channel prod` for production packages.

## Snapshot fixtures

`./repo test hub-snapshot [--record] [--only TEXT]` drives the UI fixtures
through Playwright against Vite. The harness freezes the page clock and
suppresses `setInterval` callbacks scheduled at ≥1 s
(`host/desktop/ui/test/snapshots/harness.mjs`), so timer-driven states (polling
refresh, delayed retry, ≥1 s debounce) are not exercised by Hub goldens; cover
those in unit or browser tests. See
[testing](../../docs/testing.md#platform-specific-tests) and
[repository tasks](../../tools/repo/README.md).

## Tray behavior

- **Keep awake while sharing.** The tray item is opt-in and holds an
  idle-system sleep assertion only while the selected service is ready (Cloud
  signed in or Standalone server enrolled) and at least one Agent is checked and
  shared. On macOS it is `PreventUserIdleSystemSleep` with reason "WhaleRein Hub
  keeping host awake while sharing"; on Windows it is a process-scoped
  `PowerRequestSystemRequired` request. Display sleep and manual sleep are
  unaffected. Toggling the item off, signing out, unsharing or unenrolling,
  quitting, or dropping the last shared Agent releases it; the tooltip only
  claims `awake` while the assertion is held. A failed acquire stays inactive
  and a later active sync retries it. The preference is saved before it is
  applied and serialized with other config mutations, so a failed save changes
  neither memory nor OS state.
- **Owner notifications.** Pairing has no approval queue: an open Pairing
  window admits the scanned invitation itself, so only shared-Agent faults
  notify. A fault (`conflict` or `identityUnstable`) must persist for 2.5 s
  before one notification is posted per episode; it re-arms after recovery or
  unshare, and a change of fault class restarts the debounce. When macOS
  notification permission is denied or unsupported, the answer is cached for
  the run and no banner appears.
- **Reopen routing.** Reopening the app opens Settings.
- **Persistent Refresh agents.** The Agent section of the tray menu always ends
  with an enabled **Refresh agents** row, in both the inline list (up to four
  Agents) and the submenu form. It reuses the `refresh` menu event, so the
  empty and populated menus share one discovery action.
- **Menu-bar status indicator & logs shortcut.** On macOS, the menu-bar title
  stays empty while healthy or unconfigured (signed-out Cloud or unbound
  Standalone); it shows `!` when a configured Cloud relay is degraded/offline
  or a shared Agent reports `conflict` or `identityUnstable`. The tray menu also
  exposes **Open Logs Folder** (reusing the `open_logs_folder` diagnostic
  command).

## Damaged state and startup errors

Hub preserves owner-local state on damage instead of silently regenerating it:

- `installation-id` is written atomically. An unreadable, empty or non-UTF-8
  file is reported rather than replaced: the startup error names the file and
  offers the two recovery choices, restore it from backup or remove it to start
  with a new Host identity (existing Cloud sign-in and pairings do not carry
  over).
- `host-identity-seed-v1` is likewise preserved; restore it from backup before
  retrying. Removing it changes the Host identity.
- An older `service.json` remains a re-enrollment hint; a corrupt Cloud
  route-generation counter fails closed and is not overwritten.

Startup failures that can be represented without aborting Tauri setup (a damaged
identity file, an unusable state directory, an unbound authority, or an initial
Hub bind/save failure) are published through `ServiceSettings.error` and the
runtime's startup error. An interactive launch opens Settings on that error;
`--autostart` keeps the tray available so the owner can open Settings. The
persisted service selection stays visible instead of falling back to the Cloud
sign-in screen.

**Sign-out ordering.** Sign-out deletes the stored Cloud credential before
clearing the in-memory account/session, stopping transport or requesting remote
Host disable. If the OS credential store refuses deletion, sign-out returns the
Keychain error with account, transport, pairing and remote enrollment untouched,
so the owner stays signed in and can retry after unlocking the store. A failed
remote disable after a successful local clear still shows a native warning.

## URL and origin validation

Standalone server addresses and sign-in URLs use the shared Rust endpoint
grammar; the desktop UI projections mirror the same raw-input rules so the UI
cannot display or submit a value the backend rejects.
`proto/v1/endpoint_url_vectors.json` is the shared accepted/rejected corpus for
its `origin`, `hub_origin`, `access_origin`, `openable` and `relay` sections.
The desktop Host drives `validate_access_origin` from the `access_origin`
section and the desktop UI drives `safeOrigin` from the same entries, so the
two sides cannot drift silently.

- `validate_access_origin` (`host/desktop/src/service.rs`) accepts one absolute
  `http(s)` origin. After Rust `str::trim` it rejects an empty value, a trimmed
  raw value longer than 2048 UTF-8 bytes, non-http(s) schemes, credentials, a
  missing or backslash-ambiguous authority, an empty port (`host:`), port 0 or
  out-of-range ports, any embedded control (C0/DEL/C1) or Unicode White_Space, a
  path other than `/`, and any query or fragment including a bare `?` or `#`.
  Plain HTTP is accepted for Standalone; the default port is stripped and the
  normalized `scheme://host[:port]` is returned.
- `safeHttpUrl` (sign-in/opener in
  `host/desktop/ui/src/lib/bridge.project.ts`) trims Rust whitespace, rejects
  embedded controls/whitespace, credentials and empty ports, bounds the trimmed
  value to 2048 UTF-8 bytes, requires HTTPS except for `http://127.0.0.1`, and
  allows paths/queries/fragments.
- `safeOrigin` (Standalone `accessOrigin`) applies the same trim and predicate,
  bounds the trimmed raw value to 2048 UTF-8 bytes (not UTF-16 code units),
  rejects credentials, empty ports, port 0 and non-service ports, requires path
  `/`, and rejects any query/fragment including present-but-empty `?`/`#`
  (WHATWG `search`/`hash` are empty for those), matching
  `validate_access_origin`.
- `isRelayAddress` rejects controls/whitespace across the whole value (not only
  the authority), empty ports and credentials; plaintext `ws://` is accepted
  only for loopback addresses. Its bare `host:port` branch is a display helper
  with no Rust counterpart: the persisted legacy relay field is display-only
  and `set_standalone_relay` is refused, and the browser mock's
  `setStandaloneRelay` mirrors that refusal.
- `is_local_network_host` (`crates/endpoint`) treats a single trailing dot as
  the RFC 1034 absolute spelling of the same DNS name, so `localhost.` and
  `macbook.local.` get the local-network timeout guidance like their dotless
  spellings. That is a diagnostic classification only; `is_loopback_host` stays
  the literal alias set, so plaintext transport to `localhost.` remains refused.

Known parity limits: `origin` and `hub_origin` vectors are Rust-only because
Cloud/Hub origin policy differs from Standalone `safeOrigin`; the shared corpus
is parse-only (no equality vectors); and pairing-invitation parsing lives in
`crates/core/src/pairing`, outside this endpoint corpus.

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

Display names are bounded to the wire budget. The Settings UI enforces the
canonical 64-byte UTF-8 limit (`DISPLAY_NAME_MAX_BYTES`; rejecting empty,
control-character and over-64-byte input), and the backend
whitespace-normalizes, clamps on a UTF-8 character boundary to the 64-byte
`ENROLL_DISPLAY_NAME_LIMIT`, and strips any whitespace left at that boundary. The same canonical value is persisted in
`service.json`, shown in the Hub windows, sent in the enrollment request and
reported on `HostReady`; `HostReady`/Access apply the same trim, so local
settings and the peer directory agree (legacy over-budget profiles are clamped
on load and the next save persists the canonical value). A Cloud Hub clamps its
OS machine name to 64 bytes at the source, so Cloud enrollment, the Host
directory and Hub settings agree. See
[Hub current limits](../../docs/architecture/hub.md#current-limits).

When a self-signed HTTPS deployment supplies a CA bundle, the bundle is stored
in the private state directory as a generation file
`standalone-ca-<hex>.pem`; `service.json`'s absolute `caPemPath` references it
(profiles from older builds may still reference the legacy fixed
`standalone-ca.pem`). Back up or restore the whole Host state directory (or
resolve the `caPemPath` named in `service.json`), not just a fixed CA filename:
the random generation name is referenced only from `service.json`. An older
Hub binary reads `caPemPath` generically and still loads a generation-backed
profile; only a rebind performed by that older binary reintroduces its old
ordering behavior.

A `service.json` from an older build (a `host:port` relay, possibly fed by
`WHALEREIN_HUB_ACCESS`) is shown as a re-enrollment hint. No environment variable
configures the standalone relay any more.

`begin_standalone_pairing` mints an Access-issued invitation from the persisted
server profile and its CA, appends the Host fingerprint as `fp`, and registers
the invitation token hash with the router. Over HTTPS the Device verifies that
out-of-band fingerprint and completes pairing without a second confirmation;
the router admits the matching `FINISH` immediately and tells the window which
device paired. Closing or canceling the window, or minting a new invitation,
clears the registered hash so a stale code is fenced with `pairing_fenced`.
Plaintext invitations and legacy links without `fp` keep the Device's
fingerprint page. The command refuses while no server is bound or the relay has
not been composed by the runtime, instead of displaying a QR code that cannot
be redeemed at all. A composed-but-disconnected relay can still mint an
invitation; the pairing window waits for the link to recover or the invitation
to expire. Switching to Cloud keeps the enrollment dormant (the code is a
one-time server-issued secret); switching back reuses it. Disconnecting clears
the binding, stops the relay and removes the imported CA.

The window renders the Rust `pairing_status` state machine
(`idle|waiting|paired|expired`) and closes itself shortly after reporting the
terminal `paired` outcome, which the backend records when the router admits the
claim. A new invitation or a cancel clears it, and the window never infers it
from paired-device diffs. (F44 residual)
