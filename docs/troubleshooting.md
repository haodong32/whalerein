# Troubleshooting

Start with the CLI error code and Diagnostic ID. Search Access/plugin logs by
that ID as `trace_id`; masked request/device IDs differ between services.

Add `--verbose` to include client configuration, request, connection, history,
send-recovery and attachment-download stages on stderr. Add `--json` to capture
diagnostic events as individual JSON lines and one command result on stdout. For
configuration errors, use `configuration_failed` and its `code` to identify the
failing stage.

## Verbose history, send and download workflow

Keep the two streams separate: stdout is the machine result (or watch events),
stderr is diagnostics. Both carry the same `trace_id`.

```sh
whalerein --verbose --json session history <session-id> > page.json 2> history.log
whalerein --verbose --json session send <session-id> "Hello" > send.json 2> send.log
whalerein --verbose --json session download <reference> --host <host> --session <id> --to ./downloads > save.json 2> download.log
```

History stages are `history_page`, `history_projection` and
`history_continuation`. Send stages are `send_reply_confirmed`, `send_input` and
`send_reply_read`. Download stages are `download_open`, `download_admission`,
`download_part`, `download_verify`, `download_commit` and `download_cancel`. A
`snapshot_required` history stage means the cut, projection or continuation
changed: restart with `session history` and no continuation (or omit `--message`
for a fresh reference). For send, `send_reply_read` may
fail after `send_reply_confirmed`; the confirmation stands and the CLI prints the
exact `session history --message` retry. Never resubmit the message.

```sh
jq -c 'select(.stage | startswith("history_") or startswith("send_") or startswith("download_"))' history.log
jq '.data.source, .data.continuation' page.json
jq '.data.reply, .data.read_error' send.json
jq '.data.path, .data.sha256, .data.verified' save.json
```

Download progress is separate from diagnostics: in `--json` mode stderr carries
one `{"event":"download_progress",...}` object per bounded update, and stdout
stays one result envelope written after the verified commit. A failed download
also emits a bounded warning `attachment_transfer` event without `--verbose`.

Stage events carry only stage/outcome/stable code, counts and correlation IDs.
They never include message or reasoning bodies, tool parameters, attachment
contents or names, local paths, raw cursors or credentials. Diagnostic delivery
is bounded and best effort so a slow stderr cannot change the command result.

`whalerein doctor` reads the selected Host's canonical runtime snapshot plus local
unfinished-command counts; without an available paired Host it still captures the
local facts and marks the runtime section unavailable. An explicit `--host` is
authoritative: an unknown or unauthorized selector is `not_found`/`unauthorized`,
and an authorized Host that cannot answer (including when Access is down) is
`unavailable` with exit 5; neither case degrades to local capture or writes a
file. `whalerein host list` checks authorization and WebSocket-registry presence, and
`host status` stays on the local connection snapshot. Export with
`whalerein doctor --export <file>` after review/confirmation. Follow the
[diagnostic privacy rules](security.md#diagnostics).

## Symptoms

| Symptom | Check / action |
|---|---|
| Access unreachable | Verify advertised URL, listener and TLS/CA trust; probe `/healthz` and `/readyz`. |
| Liveness passes, readiness fails | Inspect node-local SQLite storage and Access WebSocket connection/subscription. |
| Host offline | Check Hub host ID, WebSocket credentials, subscription and HostReady; directory presence is derived from the Access WebSocket registry and recovers on reconnect after an Access restart. A self-hosted Host is rejected while it is not enrolled or after `whalerein-access hosts revoke`; re-enroll it with a new code. |
| `protocol_version_incompatible` / upgrade prompt | The peer uses a retired relay epoch (3, 4 or 5) or retired frame, or returns a wire enum value or response payload this build does not know (or omits a required response payload). Deploy the matching epoch-6 Access, plugin, Host, Core and client set; there is no mixed-epoch or fallback path. |
| Retired HTTP handshake/query path fails | Post-pairing hybrid SIGMA-I and session queries now use the WebSocket query lane. Upgrade the client; do not retry the old HTTPS route. |
| Query reply times out | Check that the Device is subscribed to its own `host/{host_id}/device/{device_id}/reply`, the reply channel and correlation id match, the connection reference is current, and the original deadline has not elapsed. Access restart drops transient waiters; retry a safe read within the caller deadline. |
| Live previews stop while control continues | Previews are best-effort (`/live`) and may drop. Check the direct `.../d/{device_id}/live` subscription and the Device grant. A lost preview is repaired by the committed control message or an authoritative history read; it is not a control failure. |
| Watch appears stale | The five-second `CheckVersions` read is read-only and repairs a lost final notification. Check Host readiness and source availability; reconnect creates a new connection generation and observation. |
| Channel rejected | Core retries read-only queries on a fresh channel; verify token rejection before re-pairing. |
| Device revoked | Confirm Access rejected the stored token, then pair again. |
| Command timeout/`unknown` | Reconcile the original command result; do not blindly repeat it with a new ID. |
| Tail gap/stall | Check channel/cursor recovery; run `whalerein session watch <id>`. |
| History continuation rejected | Restart with `session history <id>` and no `--continuation`; re-read `--cache` only when the cached view is known current. |
| Send confirmation but no content | Keep the confirmation; run the printed `session history <id> --message <ref>`. Never resend the message. |
| Attachment download fails | Keep existing destination files. Re-read the attachment row with `session history <id>` and retry a fresh download; add `--force` only to replace a colliding file and `--name` when the suggested name is unsafe. |
| Reasoning missing | Pass `--show-reasoning`; the default hides reasoning without changing authorization. |
| Approval rejected | Refresh pending approval state, digest, version and expiry. |
| Large snapshot fails | Check peer capability, channel authorization, the direct live/query subscriptions and [transport/HTTP limits](../proto/v1/WIRE.md#transport-budgets-and-configuration). |
| Duplicate device names | Identify the obsolete device ID before revoking it. |

A disconnect alone proves neither revocation nor packet overflow. Preserve
pairing files during network/server diagnosis. Transport receipts and HTTP 200
do not prove command execution.

## Local stack

Use `docker compose --env-file deploy/.env -f deploy/compose/stack.yaml ps` for development services.
Default Access probes are `http://127.0.0.1:8080/healthz` and `/readyz`; see
[deployment](../deploy/README.md). Integration uses independent container-owned
services without published ports. Inspect its saved run report under `.data/runs/`
or the selected output directory; see [integration](../tests/integration/README.md).

`doctor --clear-diagnostics` removes diagnostic history, not pairing.

## Self-hosted Standalone enrollment and recovery

A self-hosted Hub is connected from Settings with the one-time code printed by
`whalerein-access enroll-host`. The Hub runs three diagnostics and only persists
the server profile when all three pass, so a failure names its cause:

| Step | Code | Meaning / action |
|---|---|---|
| transport | `tls_untrusted` | The server certificate is not trusted. Import the server CA (or its PEM bundle) in the enrollment dialog, or use a publicly trusted HTTPS certificate. |
| transport | `lan_timeout` | A local-network address did not answer. Check that this computer and the server share the network, then retry. |
| transport | `connect_timeout` | The server did not answer or is unreachable. Check the advertised URL, the listener and DNS. |
| token | `token_invalid` / `token_expired` / `token_used` | Mint a new code with `whalerein-access enroll-host`. |
| token | `rate_limited` | Wait for the Retry-After interval, then retry. |
| token | `server_mismatch` / `insecure_downgrade` | The server answered with a different identity, or an HTTPS binding was replaced with plaintext for the same authority. Re-check the code; never bypass the refusal. |
| ws | `ws_upgrade_failed` | The server answered HTTP but the WebSocket handshake failed, or an HTTPS origin advertised a plaintext relay. Make the reverse proxy forward `Upgrade` and `Connection`, keep `/v1/ws` on the same TLS listener, then mint a new code. |

A token step consumes the enrollment code even when the WebSocket step then
fails. The Host may already be registered server-side; mint a new code after
fixing the proxy or certificate. The Hub never stores the code.

Authority identity is DNS-aware: one trailing dot is only the RFC 1034 absolute
spelling of the name, so `https://host` and `https://host.` are the same
authority for `server_mismatch`, `insecure_downgrade`, pairing preflight and
route identity; a different scheme, host or effective port remains a mismatch.
Known gap: the shared endpoint fixture `proto/v1/endpoint_url_vectors.json` is
parse-only (accepted and rejected spellings, no equality vectors), so equality
is covered by the Rust endpoint tests, not by cross-language vectors.

Open the Hub pairing window and scan the QR code from the Device. The
invitation carries the Host fingerprint, so scanning it over HTTPS completes
pairing without a second confirmation on the Device or an Approve click in Hub:
a Noise FINISH whose invitation token matches the displayed one is admitted
immediately. Closing the window, creating another invitation, or letting it
expire invalidates the displayed code, and a scan of a stale code is fenced with
`pairing_fenced`. Plaintext HTTP invitations and legacy links without the
fingerprint parameter still show the Device's fingerprint page before pairing; a
Host composed without a Pairing window (for example the integration harness)
keeps the manual owner-approval queue.

A temporary relay disconnect after admission leaves the claim pending commit.
Reconnect the relay and let the Device continue the same claim until its
deadline. A fenced or expired claim needs a new invitation.

The backend owns the terminal outcome: the admitted claim records the `paired`
status reported by `pairing_status`
until a new invitation or a cancel clears it, so every surface observes the
same result without inferring it from the paired-device list. (F44 residual)

Disconnect a device to close its active connections while keeping its grant.
Revoke a lost device to stop future connections. The Host applies that change
locally and retries generation-fenced delivery to Access; the retry runs while
the standalone relay is connected. Standalone has no account recovery. If you
reset or lose the Host data, pair every device again.

A pre-redesign `service.json` with a `host:port` relay is surfaced as a
re-enrollment hint; that configuration is no longer supported. Switching to
Cloud keeps the standalone enrollment dormant, and switching back reuses it.
Disconnecting removes the binding and the imported CA.
