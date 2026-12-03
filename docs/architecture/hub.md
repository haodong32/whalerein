# WhaleRein Hub

WhaleRein Hub is a native tray application that shares several locally
running agent instances through one Host identity. It is a Rust workspace:
`apps/hub` owns the tray and utility windows, `host/hub` owns the Host
service, and `host/adapters/*` own the product connectors. The Svelte
windows consume the public `packages/ui` package.

## Boundaries

| Component | Owns |
|---|---|
| `apps/hub` | Native tray, on-demand settings and pairing windows, browser handoff, local owner view, and product UI extensions (`src/products.rs`). |
| `host/hub` | Authority-scoped checked set, instance registry, opaque session and approval identities, inventory reconciliation, durable command journal, per-instance isolation and dispatch. |
| `host/adapters/codex` | Codex App Server transport, thread/turn/item mapping, approvals and questions. |
| `host/adapters/dsh` | DSH App Server discovery, protocol client, Host operation mapping, and per-profile installation. |
| `packages/dsh-app-server` | Cordis bindings and the local DSH App Server protocol. |
| `host/hub/src/adapter.rs` | The only contract between the Host and a product. |

The Host never dispatches on a product key. Adapters receive one exact native
command, approval or question and return confirmed, rejected or unknown. They
cannot see grants, the journal, public identifiers or tray types.

## Identities

`AuthorityId` names one Cloud account/workspace or Standalone installation.
Grants, the checked set, store consent, session aliases, approval aliases and
the journal are namespaced by it; switching authority cannot carry state over.

The Host owns a logical Agent for each product and durable profile key in
the current authority. The SQLite `agents` table replaces `instances` and has
a primary key on `(authority_id, agent_id)` and unique constraints on
`(authority_id, product, agent_key)` and `(authority_id, name)`. It records
`product`, `agent_key`, `name`, `profile`, `locator`, `state`, `created_at`,
`started_at`, `last_seen_at`, and the current `current_instance_id` and
`current_endpoint`, plus visibility and adapter capabilities. The Host mints
a UUIDv7 for new Agents. The runtime incarnation is a verified, in-memory
connection and the row holds its current metadata only.

The `agents` row also keeps internal `registration`, `endpoint_fingerprint`,
`store_kind`, `store_id`, `store_opt_in`, `capabilities`, `checked`, and
`visibility_generation`. Those fields bind session ownership, adapter scope
and route fencing.

The one-time schema transaction backfills each legacy registration into
`agents`, assigns a collision-free name, preserves every grant's existing
permissions verbatim, and drops `instances`. Before migrating an existing
database, startup writes and checks a private SQLite backup beside the live
database. A failed backup, unsupported schema version, or failed backfill
aborts startup. The transaction leaves the prior schema intact if any
migration step fails.

The DSH App Server provides a profile-shared `profile_id` for the Agent key and
a fresh `incarnation_id` for each running process. The adapter discovers live
sockets or Windows named pipe pointers in the current user's DSH App Server runtime directory. The
`initialize` response identifies the exact profile and its DSH home, including
profiles running with a custom `DSH_HOME`. Codex derives its key from its
durable profile root. An unverified profile is reported locally as
`identity_unstable` and is ineligible for remote control.

Hub can install `@whalerein/dsh-app-server` into a profile through the DSH plugin
manager. An independent installation works when it offers protocol version 1.
When a profile has conflicting approval plugins, Hub withholds remote control
and offers repair. Repair removes the superseded approval plugin from that
profile. The owner then restarts DSH when prompted. Two running processes using
one profile require the owner to close one process.

When an existing profile switches from the previous approval plugin, the App
Server writes its own durable profile ID. Hub registers that ID as a new
logical Agent. The owner enables sharing for the new Agent where needed.

Hub checks the server's advertised capabilities and multiplexes RPCs,
watches and approval notifications on one connection. If the connection
closes or its heartbeat fails, the incarnation goes offline as a unit. The
settings window refreshes Agent inventory and owner device presence while open
and when it regains focus. See [DSH App Server](dsh-plugin.md#dsh-app-server)
for the local transport and installation contract.

Agent names are `DSH · <profile>` or `Codex · <display label>`. The Host
removes control characters, collapses whitespace, limits each display segment
to 64 characters, and uses `default` for an empty segment. Existing names keep
their collision suffix when another Agent is disabled or explicitly forgotten.
Disabling or restarting retains the Agent ID and established name. An
explicit owner forget removes the mapping after sharing is disabled.

When a different incarnation attaches for the same Agent key, the Host probes
the prior connection before replacing it. More than one confirmed-live
incarnation produces `conflict`, suspends selection and routing, and closes
remote watches for that Agent. One confirmed-live survivor restores `ready`
with the original Agent ID. Each session records its owning Agent. Public
session, approval, and question IDs remain opaque Host-generated aliases.

The remote catalog projects `agent_id`, `name`, `product`, `profile`,
`status`, `conflict`, `sessions`, `clients`, `last_seen_unix_ms`, and the
optional `current_instance_id`. The conflict flag is derived from the Agent
state. The local owner can see the current incarnation's endpoint kind and
observation start time. The application supervisor refreshes session inventory
for checked, connected Agents after attachment and every 15 seconds. Each
refresh is scoped to an Agent and its visibility generation, with bounded
concurrency and retention of the last complete inventory on read failure.

Clients send `agent_id` on `CreateSession`, `ListModels`, and
`GetHostCapabilities`. An empty Agent ID returns `invalid_argument`, an
unknown one returns `not_found`, a conflicted Agent returns `conflict`, and
an offline Agent returns `unavailable`. Queries and creation stay scoped to
the named Agent. The transport wire rules are in
[Wire contract](../../proto/v1/WIRE.md).

## Admission order

For a routed operation, the Host checks:

1. protocol and routing version;
2. the device grant and the operation's classified right;
3. the checked instance and its visibility generation;
4. the adapter's advertised capability;
5. the session alias, scope proof and incarnation.

Only then does it durably admit the operation, re-check the incarnation fence
and invoke the adapter once. A transport loss after invocation is recorded as
unknown and is never retried. Reconciling an admitted row after a restart
returns unknown.

Approvals are bound to one instance, incarnation, public session and native
request. Devices verify the `whalerein/v2/approval` digest over public ids and
reviewed facts; the adapter keeps and rechecks its private native guard.

## Tray lifetime

Closing a window destroys its WebView. Quitting Hub stops remote admission,
detaches watches and releases the Host state lock. Independently owned agent
processes keep running; Hub never stops or restarts them on exit.

Hub discovers and connects to existing Agent endpoints. Enabling sharing
does not launch Agent instances. The selected DSH profile owns its lifecycle,
including loading the App Server at startup.

### Shared local Codex App Server

Hub discovers the current Codex profile's private Unix socket without checking
which client is installed or running. By default it checks
`~/.codex/app-server-control/app-server-control.sock` (or the equivalent
under `CODEX_HOME`). `WHALEREIN_CODEX_SOCKET` selects an absolute custom
socket for Hub. The previous `WHALEREIN_CODEX_DESKTOP_SOCKET` setting remains
a fallback. App Server must report the same local Codex profile on
initialization. Existing Agent IDs and display names remain durable.

In Hub Settings, **Connect Codex** checks the socket and shares the source
if it is already available. For the standard socket on macOS, the confirmation
dialog offers an owner-triggered Desktop restart or a new Codex CLI terminal.
The confirmed action prepares the daemon with Codex's idempotent native
command. Desktop receives a normal quit request before reopening with the
shared endpoint. An existing terminal CLI must be closed by the owner.
Hub connects and shares only after the requested socket is available.
For custom sockets, the dialog provides manual commands.

Start App Server independently of Hub, then open whichever Codex client you
normally use. Both clients can use the same private socket:

- **Codex CLI:** point the terminal client at the profile's socket.

  ```sh
  socket="${CODEX_HOME:-$HOME/.codex}/app-server-control/app-server-control.sock"
  codex --remote "unix://$socket"
  ```
- **Codex Desktop on macOS:** after quitting all existing Desktop processes,
  use the experimental socket override:

  ```sh
  socket="$HOME/.codex/app-server-control/app-server-control.sock"
  open --env "CODEX_APP_SERVER_WS_URL=ws+unix://${socket}:/rpc" '/Applications/ChatGPT.app'
  ```

Background discovery never launches the server or either client. A missing
or unreachable socket leaves the source offline. Owner sharing grants paired devices access to
history and live observation. Turn submission, control, and approvals remain
with the native clients.

## Relay transport

`host/hub/src/transport/` implements the Host half of the relay:

- one outbound MQTT 5 connection (no listener), `HostReady`, request and
  self-status subscriptions, and `HostResult` replies;
- Noise XX handshakes with a pinned device key, Split-key channels, request
  and event AAD, and the authenticated replay window;
- encrypted query/command dispatch into the Hub for ping, capabilities, the
  source catalog, the canonical runtime diagnostics snapshot, scoped session
  lists, session info, model catalogs and selected model state, typed history
  pages, pending approvals and question batches, and the command family
  including question answers with settled receipts; ListModels returns source
  groups and CreateSession a ready lifecycle receipt; a confirmed fork registers the child alias and returns a
  fork lifecycle receipt; GetCommandResult recovers a durable command outcome
  without re-dispatch.
- watch baselines, sealed history/reset events on the Host event topic,
  version checks and unwatch; question readiness with a complete empty
  inventory; revocation closes channels and watches;
- referenced request bodies fetched from the Access relay directory with a
  Host signature and verified for length and digest before decryption;
- oversized results reserved, uploaded and finished as RESULT relay objects
  and fetched by the device through Access; an inline fallback remains for a
  refused reservation;
- pairing claims: Noise hello, fingerprint confirmation, device-key proof and
  local approval after FINISH, followed by Access activation;
- HostReady with the Ed25519 authorization key and signed aggregate directory
  summary.

The tray starts the transport only when `WHALEREIN_HUB_HOST_ID` and
`WHALEREIN_HUB_MQTT=host:port` are provisioned, with optional
`WHALEREIN_HUB_MQTT_USER` and `WHALEREIN_HUB_MQTT_PASSWORD`; set
`WHALEREIN_HUB_MQTT_CA` to a PEM bundle to enable TLS. Setting
`WHALEREIN_HUB_ACCESS` makes the tray request a signed Access invitation
instead of minting a local Standalone one.

### Owner controls in the tray

The Hub summary counts enabled Agents and connected devices in the current
authority. Each Agent row shows its name, profile, state, and number of
clients. Open Agent details to copy its stable Agent ID or current incarnation
ID, or to see the active endpoint type and process start time. When two
processes use the same profile, the row indicates a conflict and remote use
pauses until one exits.

The Connections panel shows device-reported display names, platforms,
connection duration, last activity, Agents, and session and watch counts.
Disconnect closes the device's current connections and watches while keeping
its grant. Standalone owners can revoke device access, after which the device
needs a new pairing to reconnect. The paired-device list includes offline and
revoked devices.

After the device confirms the Host fingerprint and sends Noise FINISH, the
pairing request shows its reported name and OS alongside its device key
fingerprint. Approve grants access after commit is confirmed. Reject closes the
claim. Both the settings and pairing windows can show pending requests. These
owner controls are local to the Hub.

## Presence and Standalone owner actions

The native owner view groups live channels by device. It shows each
device-reported display name and platform, earliest open channel, latest
activity, Agents, distinct sessions, and watch count. The grant stores
`display_name`, `platform`, and last activity. The paired-device list also
covers offline grants. An authority change clears live channels and watches.
Disconnect closes the current channels and watches. The active grant remains
available for a later connection.

The Host persists `agent_count`, `connected_clients`, `summary_at_unix_ms`
and `route_generation` under the current authority in `host_ready_summary`.
The durable timestamp keeps readiness monotonic through a Host restart or
local clock adjustment. Access and Central evaluate directory freshness with
their own observation clocks.

Standalone invitations are minted by the local owner. Only a verified Noise
FINISH creates a pending request. The owner reviews the device-reported name
and platform and the key fingerprint before approving or rejecting. Approval
records the exact claim and reserved grant ID as `approved_pending_commit`.
The Device polls within the original deadline and Access replays the commit
after a temporary transport loss. The same grant ID survives Host restart.
Rejection and expiry are terminal.

The `standalone_claims` row contains the scoped claim and device IDs,
public key, credential hash, FINISH hash, invitation token hash, device name,
platform, expiry, state, grant ID and generation. Existing grants retain
their permissions through migration. The owner view reads pairing and client
details through the local application command.

Revocation commits a local tombstone and generation fence before closing
channels and clearing attachment handles. A durable retry sends Access the
fenced revocation for the exact grant ID and generation. An old retry leaves
a newly paired grant active. A fresh invitation on the same Access origin
can start re-pairing while Access still lists the old grant. The Host refuses
a new pairing for a Device whose current local grant is active. There is no
account recovery for Standalone.
Resetting Host state requires every device to pair again.

Remote runtime queries and the Access and Central directory carry counts.
Owner-local identity and fingerprints never appear in diagnostics or remote
directory summaries. Access receives only ciphertext digests for relayed
attachments. Active and rotated Hub logs are owner-only. SQLite and its
pre-migration backup live in the private Host state directory. Treat the
backup as sensitive Host operational state and apply the same filesystem
protection and retention as the active database.

## Current limits

- Codex App Server 0.130.0 has no authoritative pending-queue verbs. The
  0.172.0 schema was also checked: it stores queued items and emits a
  `ThreadQueueChangedNotification` but exposes no queue request methods, so an
  upgrade alone does not unblock AC-32. Its approval auto-review payloads are
  explicitly unstable and are not a review contract.
- Windows packaging and process-lifetime behavior are not verified.
