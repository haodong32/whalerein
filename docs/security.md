# Security

This page summarizes WhaleRein's security boundaries across Standalone and
External-account modes (see [external account protocol](architecture/external-account-protocol.md)
and [Hub architecture](architecture/hub.md)).

## Trust and storage

| Boundary/material | Protection / authority |
|---|---|
| Core ↔ Host | Hybrid SIGMA-I authenticates both identities and derives application record keys. |
| Public HTTPS/WebSocket | TLS 1.3 with the `X25519MLKEM768` group. |
| Device ↔ Access | Transport token and live host grant. |
| Host ↔ Access | Per-enrollment transport credential (outbound-only, no inbound listener). |
| Hub ↔ `@whalerein/dsh-app-server` | Same-user `0700` non-symlink runtime dir, `0600` UDS + `peer_cred` UID check (Windows: Owner-DACL Named Pipe); opt-in loopback TCP requires `0600` bearer token and closes on auth failure. |
| Hub ↔ Codex App Server | Same-user `0600` UDS or parent-child `stdio://` pipe. |
| Local client presence (`OwnerSnapshot`) | Local Hub owner view only; remote snapshots, directory summaries and diagnostics expose counts only. |
| Client identity seed, token, cache key | Core SecretStore; OS keyring by default. |
| Host identity seed & SQLite store | Private Host state directory (`0600` files, `0600` pre-migration backup and logs). |
| Access device/invitation credentials | Hashes in PostgreSQL/SQLite. |
| Deployment secrets | Configuration outside Git. |

CLI account authentication uses the provider's OAuth device authorization
grant. The short-lived, audience-scoped access token and rotating refresh
token are bearer credentials kept in the profile's SecretStore. Possession
of a valid access token is sufficient to read the account's CLI directory
until that token expires. This account session does not grant regional
Access authority or replace the device proofs used for pairing.

Profile state is isolated by local directory and device identity; account
credentials, device keys, pins, cache and pending recovery do not cross
profiles. Staging selection is a local testing choice, not server access
control. Official staging is hidden from ordinary setup and must be explicitly
added with the testing flag; it never auto-activates or acts as a fallback, and
its active output stays labeled. A profile switch refuses while another client
can still send traffic. Older binaries ignore the profile registry, so managed
selections are not rollback-compatible without stopping those clients.

Access sees routing IDs, timing and sizes, not session plaintext or channel
keys. Endpoint/OS compromise is outside this protection. Cached client payloads
are encrypted; memory/file secret backends are test tools. Compose plaintext
loopback listeners require separate production TLS configuration.

## Configuration and trust

The client-environment file is non-secret. It contains environment names,
public origins, native registration ids and CA references. Managed route fields
(`access_url`, `ws_url`, relay/region keys) and credential-shaped fields are
rejected as `unknown_field` rather than stored. Secrets stay in Core
`SecretStore` and in Host native credential records under their existing names;
configuration never reads, copies, moves or rekeys them.

TLS trust is scoped to the selected environment: the platform store, the fixed
per-user mkcert root for built-in `local`, or an explicit public CA file. The
configuration path never installs a CA, copies a CA private key, runs a shell
helper, or changes a process-global TLS store. A missing or wrong CA fails with
`invalid_tls` and does not change the selected environment. Existing Standalone
`WHALEREIN_CA_FILE` and `WHALEREIN_WS_URL` transport overrides are separate
and outside this contract.

Legacy import is read-only until confirmation. Preview reports literal secrets
only as a conflict or secure-handoff requirement and never prints their values;
it retains identity and state by path, profile id and credential namespace, and
never moves, copies or rekeys a profile or credential. The import journal and
the `<config>.lock.sqlite` sidecar are non-secret coordination state: they
record revisions, paths, names and step timestamps, never tokens or private
keys, and a normal configuration open never reads them.

## Pairing and revocation

Core confirms the authenticated Host hybrid fingerprint before FINISH. Invitations are
host-bound, short-lived, single-use and failure-limited. The Host writes the
grant at COMMIT and acknowledges its exact opaque grant ID; Access admits the
Device only after that acknowledgement and keeps the ID on the durable outcome.
Core generates the transport credential before FINISH and binds its hash into
the encrypted payload. Access stores only hashes and a token-free operation
receipt. A confirmed pending FINISH is retained in SecretStore and can be
resumed after restart within its validity window; changed keys, changed requests
and revoked generations fail.

The Device and Host each persist one 32-byte identity seed. HKDF derives
separate Ed25519 and ML-DSA-65 signing seeds and a Host local-sealing key.
Pairing pins SHA-256 over `whalerein/fingerprint/v1` followed by the two
authenticated Host public keys. Core verifies the pin before sending Msg 3.
The Host reuses those same signing identities for route readiness, invitations,
grant revocation and relay object authorization.

`ChannelHello.grant_id` is mandatory. At Msg 1 the Host snapshots the active
grant and the Device's hybrid public key. At Msg 3 it verifies possession of
both keys and checks that the same grant remains active. An empty or different
grant fails at Msg 1. Resume of a committed pairing uses its durable grant ID.
A pending pairing keeps the initiator's 32-byte ephemeral seed in SecretStore
so it can reconstruct its original Msg 1.

Each fresh handshake combines ephemeral X25519 and ML-KEM-768. Channels rotate
at 24 hours or 1,048,576 records in either direction. Core establishes a
replacement channel before reuse. Durable command outcomes can be recovered
with the original command ID over the replacement channel.

Global revocation affects all device grants and deletes all its credential hashes.
Host settings revokes one grant; credentials remain usable for other live grants,
and are removed when the last grant is revoked. Later re-enrollment cannot revive
those deleted credentials.
Access commits first, disconnects the device and delivers applicable notices.
Hosts wait for replay completion before new channels. Reconnect uses fresh keys.
In Standalone mode, a verified hybrid `FINISH` creates a local `pending_approval`
request; no grant is issued until the local Hub owner approves, and local
revocation persists the tombstone before closing channels and notifies Access
with a `(grant_id, grant_generation)`-signed `HostGrantRevocation` so delayed
retries never revoke a re-paired grant.

Three lifetimes are deliberately distinct. Losing an observation connection or
replacing its secure channel does not by itself revoke authorization or cancel a
separately live HTTP answer. Exact request-lease expiry closes renewal and
forwarding for that one request and schedules its exact Host cancellation, but it
is not proof that no native action occurred: a confirmed receipt or conservative
`unknown` outcome remains recoverable, and no path retries the answer
automatically. Applicable grant/device revocation fences every affected
observation and execution regardless of a fresh heartbeat. Cancellation notices
carry bounded host/device/request/command/digest/deadline metadata and no question
or answer content.

The quota block set is populated by the enforcer's first reconcile at startup;
a connection admitted before that reconcile only misses a quota block until it
is refreshed, and the admission write precedes the blocked re-check on REAUTH
(so a blocked session can leave exactly one admission record before the close).

The node revocation channel carries session, device, and host revocations plus
explicit rotation clears (`session_revoked`, `device_revoked`, `host_removed`,
`device_cleared`). When a device revocation arrives for a Host that is not
currently enrolled on the node, Access persists a `generation = 0` foreign
revocation tombstone so any later enrollment of that Host still rejects the
revoked Device. Client-key rotation emits `device_cleared` for each listed
Host, removing that Host-scoped Device tombstone across all generations so the
rotated installation can re-pair; a Host enrolled under another workspace is
left untouched. Older Access nodes skip unknown kinds and retain the tombstone,
so Access must be upgraded before relying on rotation re-pair. Access pulls a
bounded overlap behind its durable cursor so a sequence assigned by a slow
transaction cannot be skipped when a later sequence commits first.
Session-revocation fences and kicks are idempotent, but `host_removed`,
`device_revoked` and `device_cleared` change durable target state and are not
safe to replay after a Host re-add or re-pair: Access records each applied
command sequence in a durable ledger after its mutation succeeds and before the
cursor advances. Overlap re-reads skip recorded command sequences, while an
unrecorded late-committing lower sequence is still applied once; entries below
the overlap floor (`cursor - 100`) are pruned because the cursor only moves
forward. A crash between a command's mutation and its ledger write replays the
command rather than skipping it, and same-state replay remains idempotent. A
compaction gap below the durable cursor still fails closed and advances neither
the cursor nor the ledger floor. Freshness is seeded from the durable cursor at
startup, which means a restart inside the freshness window admits new managed
sessions until the first (immediate) poll completes. An unknown revocation kind
is logged and skipped rather than wedging the cursor and expiring freshness
fleet-wide.

Known cross-repo limitation on client-key rotation: `device_cleared` carries
only workspace, Host and Device ids. An old-key pairing intent whose HELLO
captured its revocation generations before the clear can still commit its
FINISH after the clear and write a stale-key grant when the authorizing Cloud
session remains active; Access has no key-generation or fingerprint signal to
distinguish the old key from the intended replacement. Rotation is therefore
not a complete key-revocation fence until Cloud binds the pairing authorization
or clear payload to key generation/fingerprint and Access persists a
cleared-key fence that rejects the old key while admitting the new one. Overlap
replay no longer accidentally revokes such a stale grant, so this Cloud-side
signal is required for a complete rotation boundary.

Object transport is fixed per deployment to `access-http` or `s3`, with no
client selector and no runtime fallback. In `access-http` mode Access streams
ciphertext in one authorized request after checking the current
grant/session/channel/purpose scope. In `s3` mode Access issues short-lived
signed part-upload and read URLs; a URL signature grants access to that exact
ciphertext object only, carries no WhaleRein credential, and cannot disclose
plaintext keys or business content. Access still owns authorization, object
lifecycle, Complete/Abort and quota, and SQLite remains authoritative in both
modes. Revocation fences new authorization and future plan issuance, but it
cannot retract a signed URL already issued: that URL remains usable only for
ciphertext until its bounded `presign_ttl` expires. Supported receivers reject a
late result whose authorization was revoked and never retry through the other
backend.

Revocation clears client pairing/cache but retains key identity; explicit `forget`
requires no active pairing. Local file deletion does not revoke remote grants.
For lost credentials, revoke the confirmed old device ID through host/admin
access. Automatic host-key rotation has no documented procedure.

## Diagnostics

Logs/exports exclude message bodies, tool parameters, drafts, private keys,
invitation URIs/tokens, device tokens, full ciphertext, Host/device identities
and directory names. Operator-facing session output is separate.

Core captures one allowlisted, redacted report per explicit capture. Preview,
the saved file and a platform share action consume those same UTF-8 bytes; the
preview only reads local state and never writes a file or uploads. A failed
capture returns an error and exposes no file or stale share action. Only an
explicit refresh creates a new capture.

A new local CLI export path is created exclusively with owner-only (0600)
permissions in one action, including noninteractive use without `--yes`.
Replacing an existing regular file needs affirmative overwrite consent (`--yes`
or an explicit interactive answer); refusal, missing noninteractive consent, a
symbolic link, a directory or another unsafe target leaves the existing content
untouched. A file that appears after the new-target check is preserved unless
replacement was explicitly authorized, and a confirmed replacement is staged so
a failed write keeps the prior contents. The CLI never follows a link. On
mobile, the explicit Share action opens one system destination picker for the
inspected bytes and cleans up its private temporary copy afterwards. Neither
local save nor preview sends a network report.

Security changes need failure tests for affected keys, pairing/grants, AEAD,
approvals, ACLs and replay rules. Transport hashes do not replace AEAD. Exact
algorithms/framing belong in the [wire contract](../proto/v1/WIRE.md). Keep
verification records under `.local-docs/acceptance/`.
