# WhaleRein Core Architecture

[Overview](../architecture.md) · [CLI](cli.md) · [Contract](harness-contract.md)

Core is the self-contained Rust client endpoint. Clients provide a `SecretStore`
and can register a `DiagnosticSink`. Harness adapters run on Hosts.

Consumers use `api`, the normalized `conversation` types, and the independent
`history` module. Transport, cache, security, pairing, command, synchronization
and runtime modules are private.
`api` re-exports the supported secret stores, diagnostic events, connection state
and metric types. Repository-only protocol
drivers opt into `protocol-testing` and use the explicit `testing` exports.

Client-facing values are Core-owned. Conversation messages, content blocks,
attempt references and watch state are Core types exported by `conversation`;
the versioned wire messages are decoded inside `access`, `cache` and `sync` and
converted at those boundaries, so consumers never construct protocol types. A
session operation takes an explicit `SessionKey(host_id, session_id)`; there is
no ambient Host scope on a `Core`.
Callers resolve a key once with `operation_session_key`, passing an explicit
Host where provided. Without one, Core uses the selected ready Host or a single
eligible Host from a complete listing. Callers pass the resolved key to each
session operation. An operation re-checks that the key's Host is still locally
authorized before any I/O, so a stale or substituted key fails closed rather
than routing a request to another Host. Delivery choices and question phases are
Core enums; the versioned wire enums are converted at the protocol boundary.

Wire decoding follows WIRE's reader policy. A wire enum value this build does
not know, or a response payload variant that is absent or not the requested
type, is a terminal `protocol_version_incompatible` error (exit 9, action
`upgrade`); it never falls back to the zero value or degrades to `internal`,
`uncertain` or `security_error`. Core applies this across wait and send-follow,
durable command submission/recovery/result reads (status, error codes,
lifecycle dispositions and question-receipt phases), session
inventory/routing/runtime details, paged and exact history and observation
history sync, watch/version/approval reads, queue/approval/question reads,
attachment open, the handshake completion body, and message-reply following. A
response of the expected type whose scope or identity contradicts the request
(a cross-session approval, question batch or pending queue, a session row
outside the explicitly requested Agent scope, an approval identity mismatch, a
history source or scope mismatch) is a `security_error`, not `internal`. A
known non-online `HistorySource` (`UNSPECIFIED`/`CACHE`) on an online read
remains a security error; an unknown source value is
`protocol_version_incompatible`. Presentation projections (for example
`get_approval`/`list_approvals` states and decisions)
keep the stable `UNKNOWN_ENUM_<n>` label for unknown values instead of failing
the read; this presentation policy is deliberate and pinned, distinct from the
reader rejection above. The observation's actionable approval state rejects
those unknown values with `protocol_version_incompatible`.

Known residual exceptions to this sweep: session-listing page-bound (1,000
pages) and repeated-cursor checks remain `internal` (owner decision; a repeated
cursor cycle is pinned as internal); a paged history, watch, sync or
observation-repair response missing its required `HistoryBatch` or
`HistoryMessage` still maps to `security_error` (existing behavior, pinned for
paged history; unifying it with the response-shape rule would change that pin
and watch fallback semantics); an unknown `OnlineStatus` on a handshake
receipt/result still folds to `internal("handshake did not complete")`;
malformed decrypted response payload bytes remain `internal` (no contract
assigns a different code to corruption that is not a shape or enum mismatch);
and `decode_command_result`'s empty or unknown oneof remains `invalid_argument`
per WIRE reader policy #3, distinct from the response-specific readers above.
Attachment metadata scope, key-material and policy checks remain deliberately
`security_error`; only the outer open response shape follows the response rule.
Presentation-only projections still fold unknown values to a non-claiming
display label or omit them (tool stage/outcome/state, notice category/state,
message role, approval review availability as `unavailable`, and
`conversation::Approval` state/decision); only the swept actionable and
response paths fail closed. The public `SendReply::Pending` variant is never
returned: a wire pending reply is polled until a terminal reply or the caller's
deadline.

| Module | Responsibility |
| --- | --- |
| `api` | Pairing, commands and the typed session-observation interface; one overall deadline. |
| `app_state` | Cross-platform client state machine and policy on top of `api`, exported as `whalerein_core::app_state`. |
| `app_config` | The authoritative versioned client-configuration document: instance entries, relative-path anchoring, atomic commit order and CA staging. |
| `ffi` | Unified `WhaleReinMobile` UniFFI export shell (`ffi` feature): `MobileAppController`, foreign `SecretStore`/`CoreDiagnosticSink`, `app_config_*`, stateless policy/provenance exports, and `FfiError`. Holds no policy. |
| `observation` | One private observation owner: profile lease, transport pump, independent Conversation and Questions reconciliation. |
| `runtime` | Channels, connection state and reconnect policy. |
| `security`, `pairing` | Persistent device identity, SIGMA-I handshakes and authenticated payloads. |
| `commands` | Idempotent submission/result recovery and command projection writes. |
| `sync` | Typed payload/scope validation and committed-view/cursor writes. |
| `conversation` | Bounded provisional Attempts, typed blocks, one tool activity per call, order, resets and final-message precedence. |
| `history` | Independent bounded committed-history pages, exact message references, source/cache selection and projection fencing. |
| `cache` | Encrypted Host-scoped messages, summaries, snapshot staging and command metadata. |
| `access` | HTTPS for the durable command lane, plus the single device WebSocket connection with the WebSocket query lane, the complete-message inline/reference control relay and direct best-effort live preview reception. |
| `diagnostics` | Redacted live events, bounded operation history and exports. |
| `account` | Cloud App sessions, verified account scope, regional permission renewal, and durable sign-out retries. |
| `api/instance.rs` | Explicit client TOML, instance manifests, scoped trust, and SecretStore namespaces. |

`api/core.rs` owns the client facade; its methods are split by domain across
`api/core/{sessions,models,messaging,pairing,account,lifecycle}.rs` (one
`impl Core` per file, same module path and public surface). Native account
orchestration and facade tests live in `api/core/`. The `observation/` module owns session observation,
including transport envelope validation. `api/watch.rs` provides shared key
and history helpers and the CLI-facing adapter. Observation tests live with the module and in `api/tail_tests.rs`. Facade tests are grouped by cache, command recovery, pairing,
diagnostics and approval/revocation behavior, with shared setup in `test_support.rs`.

## Client instance

CLI and mobile each select a configuration path and open Core with
`Core::open(path, secret_store)`. CLI defaults to
`~/.whalerein/config.toml`. A native mobile client can create or update
its sandbox file through `Core::write_config`. Core validates only the file
it receives. Both platforms use the same versioned TOML contract.

```toml
version = 1
service = "whalerein_cloud"
data_dir = "./cloud"

# Optional; omitted means the packaged "default" profile.
[transport]
profile = "default" # default | compact | roomy
# Local overrides are validated with the same relations as Access/Host.
# [transport.overrides]
# envelope_bytes = 16777216
```

The Cloud service defaults to official production. Developers can select
`cloud_environment = "local"` or `"staging"`. Cloud API and issuer
origins use the baked-in service catalog. The local environment targets
`*.local.whalerein.com` and uses the platform trust store by default; a
developer with a local mkcert CA can opt into it with
`ca_provider = "mkcert"`. Standalone uses `service = "standalone"` and learns
the regional endpoint and Host identity during invitation pairing. A
Standalone configuration can select a PEM CA through
`standalone_ca_certificate`. Core resolves relative data and CA paths against
the selected configuration file's directory.

An open validates the file and any existing instance manifest without creating
state. Login and connection initialize a fresh data directory when needed.
The manifest binds a random instance ID to the service authority. The runtime
stores regional configuration, Host pins, cached data and operations in the
instance's `state/` directory. Device identity, transport credentials, cache
keys, native account tokens and sensitive handshake material use
instance-scoped SecretStore keys. Different directories create independent
instances. A directory containing pre-cutover state or incompatible authority
requires a fresh `data_dir`. Settle outstanding operations with the preceding
client before switching.

## Cloud account and pairing

Cloud owns native App sessions and the provider device authorization exchange.
Core starts the exchange at the configured Cloud API, verifies that the browser
URL belongs to the configured issuer, and polls with a separate attempt
credential. The account response identifies the issuer, subject and workspace.
Core checks this binding against the instance manifest whenever it uses the
account. Opaque credentials stay in SecretStore, with local mutations serialized
through an OS-released instance lock.

Core uses the live Cloud session to obtain a renewable signed regional permit.
It proves possession of the existing Device key for issuance, and the returned
permit is the bearer credential Access verifies locally. HTTP and WebSocket present
that permit alongside the existing Host grant and pin. A regional outage may interrupt an
eligible connection while the Cloud login stays valid. Cached permission works
through its current deadline. Route changes require the selected authority to
confirm a matching Host grant and fingerprint.

Cloud scoped-authority rejections distinguish their scope: `scope_revoked` with
`scope: "session"` requires re-authentication without revoking the Device,
`scope: "host"` rejects only that Host grant, and `device_revoked` or an
unscoped `scope_revoked` remains a global Device revocation for compatibility
with older Cloud. Older Cloud may omit `scope` on a global revocation.

Core persists sign-out and its session-scoped retry credential in shared
instance state before contacting Cloud. Running processes check the current
session before sending requests or delivering live observation events.
A later login can use the existing Noise identity and eligible Host grants with
its new regional credential. Standalone continues to use its invitation-created
Device credential and local authorization.

A pending remote sign-out retires only on a definitive answer: 200 or 202 with
`state: "revoked"`, a 404 whose problem code is `session_not_found`, or 401/410.
An unlabelled 404, `pending` or empty 202, a 5xx, and a transport failure keep
the entry and its revocation credential for a later retry. The pending journal
is bounded at 32 entries: queueing beyond the bound retires the oldest entry so
the newest sign-out is kept, and a session already queued is not added twice.

Invitation pairing is Standalone-only. `AppStateController::pairing_start`
checks the configured instance service at the app-state backend boundary and
rejects a Cloud instance with `invalid_argument` before validating the
invitation, arming the prompt supervisor or spawning the backend attempt, so a
Cloud shell never observes a pairing transition. Core's pairing facade keeps
the same guard as the second line of defense.

`pairing::parse_pairing_uri` accepts an optional `fp` parameter: the Hub's
hybrid fingerprint delivered out-of-band by the QR code. Over HTTPS (and a
`wss`/derived WebSocket) Core confirms the Noise responder directly from that
value, which is the same comparison the shell's confirmation page would make,
so no `PairingPrompt` is emitted and the shell sees only the terminal outcome.
A plaintext `http`/`ws` invitation ignores `fp` and keeps the manual page, and
a malformed or duplicated `fp` fails closed as `invalid_uri` instead of
silently degrading to a prompt. `PairingDecision::expect` still re-checks the
pin inside the initiator, so a mismatched responder fails with
`FingerprintMismatch` before message 3.

Cloud pairing records a recoverable operation per Host before requesting a
signed authorization. The Noise peer must match the authorized Host key, and
Core saves the pinned Host only after Access confirms activation. Sensitive
material stays in SecretStore so recovery can reconstruct the original HELLO
or repeat the exact FINISH. An operation begun under an earlier Cloud session
is reconciled through Access using current authorization. Connecting to
another Host remains available while an earlier operation is unresolved.

The iOS and Android authorization-code attempts generate an App-session
proof key before contacting Cloud. Core keeps the private key in SecretStore
through callback completion or lost-response recovery. Cloud binds the public
key at session creation. A legacy session without a proof key needs fresh
sign-in and keeps its existing device identity and Host grants.

## Device push and session activity

Cloud push registration and the focused Live Activity binding live in the same
`cloud-app-session` secret document as pending remote sign-outs, under the
profile lock. Core persists the desired state before any Cloud request and
reconciles it through a durable outbox: each mutation re-reads and saves the
whole account state under `account.lock`, the Cloud round trip runs outside the
lock, and a result applies only when the journal revision it was computed from
is still current. A superseded round trip never settles the newer intent, but
it may have landed on Cloud after the newer request; settling it re-arms the
current alert or Live Activity leg and re-sends the newest desired state before
returning. A timeout, unavailable/5xx or 401/expiry keeps the leg pending for
retry. A `404` is split by its problem code and the push method:
`device_revoked` is a definitive rejection that drops the desired state. For a
`PUT` registration write, `device_not_found` and `client_not_found` are the
retryable registration race (the push write can arrive before pairing commits
the client row), so they keep the leg pending and record
`device_not_registered` until a later retry converges. For a `DELETE` clearing
intent, those same codes mean the installation is already absent: the delete is
idempotent success and settles the pending clearing intent. Invalid-input
rejections also drop the desired state; a protocol error records
`last_error_code` and stops retrying until a new intent. Retries run on
foreground resume, connectivity recovery and after sign-in or revocation
reconciliation, never as a network wait inside the platform callback. Invalid
input (a missing or non-hex device token, malformed bundle id, route key or
activity token) is rejected before anything is stored.

Every push write entry point is strictly idempotent: the comparison against the
journal and the write share the `account.lock` critical section, so re-asserting
an intent the journal already records writes nothing and opens no round trip,
and concurrent identical projections of the same retained token coalesce onto
one in-flight flush per journal revision. A newer intent is never queued behind
an older round trip, so a foreground re-entry that projects the same token many
times pays no duplicate `PUT`/`DELETE`. The retries triggered by resume,
connectivity recovery and the authoritative shell read run in the background;
that shell snapshot's push projection may therefore lag one apply behind a
settling journal, and the next read publishes the converged state.

`ShellSnapshot.push` is the content-free projection: platform, bundle id, APNs
environment, token presence booleans, a truncated token fingerprint, per-event
preferences, `sync_pending`, `last_error_code`, `registration_ready` and the
focused Live Activity binding. Tokens never leave the secret document through a
projection. `registration_ready` is decided only by the alert-registration leg:
a pending or failed Live Activity leg keeps it true so shells keep suppressing
the local fallback, while a pending or failed alert leg clears it.
`SetLiveActivityRegistration` binds or unbinds the focused activity; Host
removal and identity cleanup clear a binding that belonged to that Host.

A 401-detected session loss (expiry or external sign-out) retains the durable
journal instead of dropping it. Sign-in reconciles the journal: a foreign-scope
journal is dropped, and a retained same-scope journal has its legs marked
pending and re-synced, so readiness is re-confirmed rather than inherited from
the previous session. Sign-out, device revocation, forget, Host removal and
account switch attempt the matching Cloud DELETE while a usable bearer remains
and then drop the local journal; a transport failure never blocks the identity
transition.

Session activity is derived by Core's activity tracker from the conversation
store: actionable approvals, then answerable question batches, then a running
turn, then the last terminal outcome. It projects `ConversationSnapshot.activity`
(phase, `started_at`, `updated_at`, `pending_count`, route key, labels) and
emits one discrete `ShellSnapshot.session_alerts` event per phase transition,
kept until the shell acknowledges it through `AppAction::AckSessionAlert`
(bounded to 32 entries, oldest trimmed). The route key is
`hex(SHA-256("whalerein/push-route/v1\n" + host_identity + "\n" + session_id))[0..32]`,
where `host_identity` is the Host row's `fingerprint` when non-empty and the
Host id otherwise. `pending_count` counts pending approvals or answerable
question batches and is zero outside attention phases.

Known limits: Hub requires a non-empty Host fingerprint and has no host-id
fallback, so a cached Host row without a fingerprint can derive a different
route key on the two sides (real paired Hosts carry a fingerprint). A failed
update or clear of an already-confirmed registration clears
`registration_ready` while Cloud can still hold the old row, so a shell posts
the local fallback and a remote alert can duplicate until an explicit
last-confirmed marker is designed (product decision). Push-to-start tokens are
validated, stored and forwarded with the device registration; Cloud currently
stores them without a consumer. A sign-out whose best-effort push-token DELETE
fails leaves the installation's registration in Cloud; Core drops the local
journal and sends no retry, so later alerts can still reach the signed-out
installation until the token is rejected or the installation is revoked. A
durable sign-out cleanup or registration retention bound is an owner decision
(Cloud has no complete session-to-installation link to purge from a failed
DELETE).

## Standalone transport policy and invitation preflight

Cloud and Standalone do not share one URL grammar. `endpoint::TransportSecurityPolicy`
makes the difference explicit: `StrictHttps` keeps Cloud at 100% HTTPS with a
loopback-only plaintext exception, while `StandaloneFlexible` accepts any
`http://`/`https://` origin for a self-hosted server. The policy travels with the
instance service, so persistence, invitation connection and WebSocket URL
derivation all validate under the same rule. A profile bound to `https://host`
refuses a later `http://host` submission with `insecure_downgrade`; the scheme is
never rewritten silently.

An invitation `ws=` endpoint must name the invitation's own Access host (one
trailing dot is equivalent) and keep the effective port, except that loopback
endpoints may use a distinct port and a default-port `http://host` origin may
upgrade to a default-port `wss://host` endpoint. The guard treats
`https`/`wss` to `http`/`ws` on the same authority as a downgrade, including
when both name the same explicit port.

Same-authority comparisons are DNS-aware: one trailing dot is only the RFC 1034
absolute spelling of a DNS name, so `https://host` and `https://host.` are the
same authority for the downgrade refusal, the preflight
`conflicts_with_bound_origin` decision and route identity; a different host,
scheme or effective port remains a mismatch. Known gap: the shared fixture
`proto/v1/endpoint_url_vectors.json` is parse-only (accepted and rejected
spellings, no equality vectors), so this equivalence is pinned by the Rust
endpoint tests rather than by cross-language vectors. Similarly, the
explicit-port cross-family invitation downgrade
(`access=https://host:8443&ws=ws://host:8443/v1/ws`) is pinned by the endpoint
unit tests and was probed at the CLI boundary during its fix, but
`crates/core/src/pairing` has no direct regression for that spelling yet; the
guard itself is complete.

`Core::pairing_preflight(uri)` parses a `whalerein://pair` invitation without
mutating instance state and reports the normalized `access_origin`, `host_id`,
`is_insecure_http`, `is_local_network` and `conflicts_with_bound_origin`. Shells
call it before starting a pairing attempt so the confirmation page can show the
server identity and the plaintext warning, and so a second self-hosted server is
refused before any connection is dialed. It is exported over UniFFI as
`MobileAppController::pairing_preflight`.

Local-network classification is a diagnostic fact, not a transport policy:
`endpoint::is_local_network_host` accepts loopback, RFC 1918 private IPv4,
link-local IPv4, the `100.64.0.0/10` shared/CGNAT range, IPv6 unique-local and
link-local, the `.local` mDNS suffix and the `localhost`/`[::1]` aliases,
including one trailing dot as the RFC 1034 absolute spelling. It never widens
the plaintext-transport `is_loopback_host` alias set, which stays literal:
`localhost.` and IPv4-mapped IPv6 spellings are classified local for timeout
guidance but are still refused for plaintext.
`proto/v1/endpoint_url_vectors.json` carries an `access_origin` corpus driven by
both the desktop Host validator and the UI projection; `origin`/`hub_origin`
vectors remain Rust-only, and the shared corpus remains parse-only (accepted,
normalized and rejected spellings; no equality vectors).

Known gap: invitation links currently have two grammars. The shell-facing
pre-gate (`app_state::policy::parse_invitation`) is more permissive (accepts
`http`/`https` web links, an unversioned `whalerein://pair` and shorter tokens)
than the strict wire parser (`pairing::parse_pairing_uri`). Traced divergent
inputs start an attempt and then fail with the same typed `Malformed` result
and no extra side effects, so no user-visible difference was proven; keeping
one parser would remove the recurrence risk.

`AppAction::RemoveStandaloneHost { host_id }` removes exactly one paired Host: its
pin and grant, its live observation, and the host-scoped cache rows for sessions,
drafts, model catalogs, conversations, history receipts and commands. Another
remaining Host is promoted into the primary slot; removing the last Host deletes
the paired profile document so the instance stays installed but unpaired.

Standalone CA bundles are validated before they are written (non-empty, at most
256 KiB, at least one parseable X.509 certificate) and are consumed only by the
`standalone` instance. Cloud never reads the Standalone trust root.

## Routed source instances

A Host may share several source instances through one authority. Core advertises
`routing_version = 1` in `ChannelHello` and stores the version the Host echoes in
`ChannelReady`. A Host that echoes zero predates routed sources: base session
operations do not need the contract, while every routed operation and every
approval decision fails with `protocol_version_incompatible` before dispatch.
There is no compatible mode. A Host advertising a newer version than this Core
understands is refused at the handshake.

`list_sources` requires the routed contract and the device read right, and
returns the authority-scoped `SourceCatalog` (visibility generation, routing
version, and the checked instance list with product, label, availability,
checked state, store scope and capabilities). Core caches the newest catalog per
Host; a delayed response from an older visibility generation never rolls the
cached view back. The catalog is presentation and routing data only: fetching it
grants no mutation, approval or history right.

Agent-scoped model catalogs are cached per `(host_id, agent_id)` in the sealed
local cache and hydrated before a live read. A terminal catalog read failure
keeps the last cached catalog and picker available while setting
`catalog_status` to Failed and populating `catalog_error`; a later successful
read clears the failure. This is an accepted offline-display tradeoff: cached
models remain visible/selectable without the network, but shells must surface
the error alongside the picker rather than treating a present picker as a
successful refresh. A scope with no cached catalog keeps an empty picker and a
Failed status.

Cache-first session→Agent lookup is explicit: `Found` is an authoritative local
mapping, `Absent` is an authoritative miss that lets a stale in-memory memo be
pruned after the details fallback, and `Unsupported` retains memo fallback for
scenario/read-only backends. A catalog load binds its active/inspection target
and fence at dispatch, resolves the Agent only for hydration/persistence, and
explicitly validates the captured target, generation and Agent before applying
a live catalog; it does not depend on incidental resolver invalidation to reject
a late result after reassignment.

Core's create, list, model-catalog and model-selection entry points accept an
optional Agent selector, but they no longer share one pre-dispatch resolution
step. On the wire, `CreateSession.agent_id` and `ListModels.agent_id` are
required resolved stable Agent ids, while `ListSessions.instance_id` and
`SelectSessionModel.instance_id` remain optional selectors:

| Operation | Empty selector | Named selector |
| --- | --- | --- |
| `ListModels` | zero: `instance_unavailable`; one: used; several: `selection_required` | resolved and checked eligible before dispatch |
| `SelectSessionModel` | sent without a selector; the Host binds it to the session's owning Agent | resolved and checked eligible before dispatch |
| `CreateSession` | zero: `instance_unavailable`; one: used; several: `selection_required` | resolved and checked eligible before dispatch (a cached stable Agent ID skips the catalog read) |
| `ListSessions` | aggregates every checked readable Agent | resolved from the catalog for full-inventory assembly, or forwarded by a direct page; requires the routed contract |

`SelectSessionModel` and `ListSessions` never synthesize `selection_required`;
the Host owns the selected Agent or aggregate scope. An unchecked, offline,
stale or unknown named instance is `instance_unavailable` when Core resolves it.
A selector against a peer with no routed contract is
`protocol_version_incompatible`. Per-Agent capabilities (`model_catalog`,
`model_read`, `model_selection`, `session_create`, `session_fork`) are enforced
by the Host at admission and surface as `unsupported_capability`; Core only
pre-checks the routed contract, Agent eligibility and request shape, not a
per-Agent capability. Creation discovery is separate: `session_create_agents`
reads `SourceCapabilities.session_create` as a one-read fast path and confirms a
false or absent flag per eligible Agent with `GetHostCapabilities`, so a
pre-#185 Host that omits the additive flag still reports create support. An
unclassified request payload is denied before any I/O.

`SessionSummary.instance_id` and `Approval.instance_id` are origin metadata.
Session rows and cached messages stay keyed by `(host_id, public_session_id)`;
Core never receives or caches a native session id, so colliding native ids in
two instances remain distinct public rows. Catalog capabilities never confer a
right.

For routed approvals Core submits `ResolveApproval` directly with the reviewed
version and the public `whalerein/v2/approval` digest over the Hub-issued
approval and session ids and the displayed facts; it does not re-read the
approval or recompute the digest first. The Host Hub checks approval existence,
Agent eligibility, the expected version and the public digest before admitting
the decision, returning `approval_version_mismatch` (and never forwarding the
decision to the adapter or DSH) when the version or digest differs. Core maps a
Host command-payload digest mismatch (`payload_digest_mismatch`) to
`ApprovalDigestMismatch`. The Host keeps the native guard separate and checks it
at native resolution; Core never treats the public digest as that guard.

## Session keys

A SessionKey is `(host_id, session_id)`. Resolve an unqualified session ID
against the current authorized Host set. With multiple Hosts, every source
session list must be available and complete; multiple matches are ambiguous,
and an unavailable list cannot prove uniqueness. An explicit Host is checked
against current authorization. Each independently paired Host has its own
confirmed fingerprint; discovery cannot replace a pinned identity.
Source history cursors are opaque strings;
Core checks continuity and never interprets DSH sequence numbers or native JSON.
Committed changes and cursors update atomically. Snapshot pages stage separately
and replace a complete view only on successful completion. Source branch/reset
failures request a new snapshot without deleting pairing or the previous cache.

Session listings have one order for remote and cache-only views: most recently
updated first, then session identity, so an offline list does not jump when the
Host reconnects. Cached membership is replaced only by a single complete,
unfiltered remote page that covers the whole inventory: all cached rows for the
Host disappear when that page omits them, or only the scoped Agent's rows when
the page is Agent-scoped. The final page of a multi-page listing, and any
filtered or search page (`query`/`cwd`), merges into the cache because it
cannot prove that rows outside its scope were deleted, so a deleted session in
a multi-page inventory can linger offline until a later single-page complete
listing. An archive-hidden complete page replaces live membership while
preserving cached archived rows for the offline archived view. Archived sessions
keep their row and the source's `archived` flag, so an archived view stays
available offline; clients hide those rows by default. An
explicit `sessions --host` accepts only a locally authorized Host identity; an
unknown or unpinned Host is `not_found`, never a reason to pair again. That Host
argument describes the listing; it is not an ambient scope that changes other
operations, which take the key resolved for them.

`Core::list_all_sessions` owns the client listing policy: it resolves a stable
Agent id or exact unique display name (using the cached catalog when the Host is
offline), requests the largest Host page, drains the opaque cursor, restarts a
traversal whose cursor the Host invalidated as `snapshot_required`, and refuses
a repeated cursor or an unbounded page stream. `sessions_page` remains the
one-page entry point for paged UI stores, which own their incremental cursor.

One `observe_session` call selects Conversation, Questions or both on the same
device transport owner and delivers producer-scoped `SessionEvent`s. Conversation
covers committed history, live Attempts, runtime and Approvals. Questions is an
independent facet: a questions-only observation does not read history, require a
history head, or fail Conversation when its read is unsupported. A question
descriptor carries a source observation epoch and monotonic revision; Core reads
authoritative pages only when that stamp changes and installs a collection only
when every page certifies the same complete stamp. Stale, Unavailable,
Unsupported, Loading and Current-empty remain distinct, and observing or listing
never acquires a native answer claim.
Watching subscribes WebSocket before registering a source Watch and synchronizing its
fixed history cut. A bounded background pump continues processing control and
query traffic while HTTPS object reads run. Channel/watch replacement rejects
old updates. A paged Conversation observer requests a bounded recent window
at the registered Watch head. The Source validates and echoes that opaque cut
using the existing `HistoryRead` fields. An observation publishes the typed
history snapshot with its provenance and continuity disposition. Its forward
position belongs to the observation, while the older-page continuation belongs
to the reader. Recent cache coverage is persisted separately from the full
history synchronization position.

The observation is bound to the authenticated WebSocket connection
reference and observation generation, not to a renewable lease. Every five
seconds Core issues one read-only `CheckVersions{session_id}` query per actively
observed Host, with at most one check in flight; Host coalesces overlapping
checks by session and facet and returns `VersionChecks`. A lost final
notification is therefore repaired from authoritative markers without
subsequent event traffic, and the check never extends the observation. A managed
observation also reads its Access authority every five seconds with a
three-second request budget. A terminal grant, App session, or Host enrollment
decision ends the observation even if a version query is still in flight.
For the comprehensive CLI observation, a cold-cache snapshot is committed
locally without being reported as new output.
Changes after the synchronized cut and later live updates are delivered.
A one-shot `session watch` forces a fresh snapshot and reports the complete
committed count even when the cursor is current.
A reconnect or a `BatchOutcome::Gap` recovers the missed committed messages and
delivers each unseen message identity exactly once, deduplicated against what
this viewer already printed. The same dedupe prevents a replayed batch or a
snapshot that overlaps live output from printing a message twice.
One client instance owns one active observation. The observation is bound to
one authenticated connection generation. A competing watch fails with
`conflict` while send and wait remain available. CLI processes using the same
Device can hold independent Host channels, so a send and a live watch can
coexist on the same connection owner.
Closing or replacing an observation stops its recovery,
staging and scoped delivery while a separate answer command can continue.

## Independent history reads

`history_page` reads one latest-first bounded page through the same `HistoryRead`
request and validation used by synchronization. It creates no watch lease, WebSocket
subscription, `SyncService` state or cache write. The first response fixes a
Source cut; Core binds the validated Host/session scope, projection, cut, next
position and origin into an opaque continuation. Later pages keep that scope and
cut, and an expired, changed or unavailable history returns `snapshot_required`
instead of restarting silently. Messages are chronological within the page and
`complete` means the oldest authorized message was reached. `HistoryMode::Cache`
reads the eligible encrypted local view explicitly under the same projection and
visibility fence; replacement or eviction invalidates its continuation.

`history_message` resolves one scoped `MessageReference` through an exact
selection and validates its session, projection and canonical message identity.
A stale reference, changed projection or unavailable message is an explicit
failure. The same module owns both paths so live commits, pages and exact reads
share authorization, identity checks and canonical decoding.
Opaque reference and continuation tokens round-trip every value accepted at the
WIRE field bounds (a 4096-byte source locator or two 4096-byte cursors, plus
JSON escaping; the shared decoder allows a 24 KiB decoded payload / 32 KiB
encoded token) while per-field and scope checks remain at the WIRE limits.
Forward history synchronization requests at most 100 messages and rejects an
over-bound Host page with `payload_too_large` before any projection reset,
staging or cache/cursor write, matching the paged read path.

## Confirmed send follow-up

`follow_send_operation` keeps the durable operation association, deadline and
polling while returning only proof-backed state: `Committed` with a canonical
`MessageReference`, `InputRequired` with evidenced `InputKind` values, or
`Uncertain`; the public `Pending` variant is currently never returned because a
wire pending state is polled until the next reply or the caller's deadline.
Message bodies remain in history. The DSH connector proves that a settled reply
belongs to the original submission and derives the reference from the same
committed projection used for live and paged history; ambiguous, missing or late
unrelated evidence stays pending or uncertain. Pending input is reported only
for the owning active operation and reuses wait-state classification. An unknown
reply state or pending-input value, or a missing/unexpected reply payload, is
`protocol_version_incompatible` (exit 9, `upgrade`); a reply whose session or
submitted-message identity differs from the request is a security error.

`follow_send_operation_with_content` additionally reads the confirmed reference
through `history_message` inside the remaining deadline. A failed read keeps the
`Committed` reply intact and returns a stable redacted `read_error`; callers
must not resubmit because content was unavailable. Core records distinct
`send_reply_confirmed`, `send_input` and `send_reply_read` stages with no message
bodies.

Interrupt follows an accepted stop to its terminal receipt, as send does. An
accepted stop without terminal confirmation is reported as unknown, and a
terminal failure as an error; neither claims that the Agent stopped. An
interrupted Attempt end is visible to a one-shot session watcher. A stop
requested while a turn-starting send is still in flight waits for that send to
be proven; the app-state controller claims the deferred stop once and sends the
interrupt to the conversation that requested it, carrying the arming across a
conversation switch so it cannot retarget the newly open session. Reopening the
submitting conversation reconciles the committed history/cached baseline and
any session-scoped live-commit proof observed while another conversation was
current (or when the live event was lost), so the carried stop dispatches as
soon as its conversation is current and later recovery or command-lane failure
converges with that proof instead of discarding it (see
[app-state](app-state.md#policies)). Fork reports
the confirmed child working directory from the inline
`LifecycleReceipt.session` summary (caching that summary locally), or falls back
to one `get_session` read when the receipt omits it (including a recovered
receipt, which has no inline summary). A missing inline `cwd` or a failed
fallback read keeps the successful fork identity and reports
`working_directory_error` instead of hiding the directory.

Core delivers typed ViewUpdates to consumers. Only committed changes enter the
cache; provisional text never advances a history cursor. The conversation reducer
owns sequence filtering, bounded completed-Attempt tracking, final precedence,
checked block kinds and separate answer/reasoning preview prefixes. Clients do
not implement protocol sequencing again. `ViewUpdate::ToolActivity` carries the
single reducer activity per call, and committed tool occurrences absorb through
the same reducer for pages and live views. Terminal Attempt outcomes settle
preview admission before any preview is opened: an unknown `AttemptOutcome` or
live-frame `BlockKind` is `protocol_version_incompatible` (exit 9, `upgrade`);
a committed end blocks late frames while briefly retaining its preview for a
commit that arrives after its end; an unspecified end settles the preview
without writing a terminal phase; and a later authoritative non-committed end,
even for the attempt id that already committed a step, overrides the earlier
success once so the turn reports `failed` (duplicate and repeated failure ends
stay stale). See [Conversation streaming](../streaming.md#live-versus-committed-data).
Known residual (CORE6-4, formerly CORE5-3; design-only, not fixed): the store
ignores a non-committed `AttemptEnded` whose attempt id differs from the attempt
currently holding the preview (for example preview chunks under `a1`, then an
`a2` start lost on the best-effort live lane and an authoritative
turn-end `Ended{a2, Abandoned}` dropped because the preview still names `a1`);
such a failure can still be derived as `completed` from `State(Idle)`. The
additive cross-slice direction is for the turn-end boundary to carry
`AttemptRef.turn`/`step` plus `AttemptEnded.turn_end` and an optional
`superseded_attempt_id`, with the DSH/Hub adapters emitting them and Core
settling a turn-end End for all active attempts of that turn while keeping the
attempt-id guard for per-step Ends; a Core-only guess across attempt identities
is not safe. The related Hub best-effort `Ended` loss is under
[Hub current limits](hub.md#current-limits).

Core also owns verified, cancellable attachment download from a scoped
occurrence reference once the Source provides it. The CLI download command
surface is reserved for that path; in this build it reports the capability as
unavailable and reads no bytes.

On mobile, Core also owns the persistent attachment cache so a relaunch does not
re-download visible images. The shell passes one absolute, purgeable directory
(iOS: `Library/Caches/WhaleRein/<instance>/attachments`) at open time; Core
creates it privately, derives every filename from the Host's stable
`cache_key` plus a media-whitelisted extension, and never writes a display name
or Host path anywhere. A plaintext `attachment_cache` SQLite table in the
instance cache database indexes those files by `(host, session, cache_key)` with
the plaintext digest, size, media type, extension and access timestamps; the
bytes themselves are outside the database in the purgeable directory. The
budget is 200 MiB: each verified commit evicts the least recently used rows and
deletes their files, and opening the cache drops rows whose file the system
already reclaimed (self-heal), which is what makes a reclaimed image render as
"not downloaded" instead of a broken path. Core hydrates the verified local path
into the committed attachment blocks before the shell sees a snapshot.

Automatic fetching is one Core policy. The shell reports a network tier
(`unconstrained` = Wi-Fi/unmetered, `constrained` = cellular/low-data/expensive)
and Core decides from the declared size whether a viewport prefetch starts
(≤10 MiB and ≤2 MiB respectively), whether an occurrence needs an explicit
download capsule, or whether an already verified copy is reused. An explicit
request bypasses the tier budget but never the Host policy. Queued prefetches
are dispatched LIFO so the content the reader stopped on wins over everything
scrolled past, capped at four concurrent downloads, and leaving the viewport
cancels only a not-yet-started automatic request. Every dispatch re-reads the
freshest occurrence reference, so a re-issued capability from a history refresh
is never wasted on a stale handle.

The client `[transport]` profile is loaded from the packaged generated Rust
artifact and validated before any connection use: the complete WebSocket packet
budget, logical envelope, aggregate reservations, timeout ordering and the
minimum control message must all fit. Invalid relations fail `Core::open`.
Changes take effect on restart. The relay uses one coordinated epoch
(`relay_version = 6`): every received `EventEnvelope`, direct live preview,
query reply and `RequestStateNotice` must advertise it, and a peer with any
other epoch is rejected with `protocol_version_incompatible`. Core subscribes to
its control event and notice channels (reliable/ACKed) and to its own Device live channel
`.../d/{device_id}/live` (best-effort). A live preview must carry inline ciphertext
at epoch 6; a reference, missing nonce or foreign epoch is rejected. Live
frames feed the same observation pipeline and sequence/duplicate path as control
events, with no acknowledgement, retransmission or control blocking: a gap or
loss marks only the preview incomplete, and the committed message or an
authoritative HTTPS read repairs the view. An inline ciphertext or sealed body
is used directly. A control `*_reference` is fetched with the Device bearer from
the Access HTTPS directory and its exact reserved length and SHA-256 are
verified before AEAD or business handling; a failed, truncated, longer or
corrupt fetch is terminal for that message and never a completed result.
`ChannelHello` advertises the device
receive budget with its own monotonic channel generation, and Core does not
republish it on a separate receive-advertisement channel. `ChannelReady` must
name a known packaged profile and carry a relation-valid budget; a valid
override of that profile is accepted without clamping, and the profile remains
the base label. Outbound requests use the lower of the local and peer envelope
budgets; a sealed command body above the
effective inline request budget is reserved, uploaded and finished on Access
before the same request identity is submitted with `body_reference` and a
matching `payload_digest`. `result_max_bytes` is bound to the request and every
stored result is read under that exact bound. No content is written to transport
diagnostics.

Within one Core instance there is exactly one WebSocket connection owner per Host. It
carries command notices, control events, direct previews and query replies for
every consumer of that Host, including a foreground command wait; it no longer
opens an auxiliary foreground receiver. The owner subscribes to
`.../d/{device_id}/reply` before publishing a query and keeps a waiter registry
keyed by request id and connection generation. A reply for another request,
device, Host or generation never completes a waiter. Reconnect fails pending
waiters with a retryable transport error, and a safe read is reissued within the
remaining caller deadline. Post-pairing Noise now runs on this query lane rather
than an HTTPS handshake. The command lane keeps HTTPS submission, exact
heartbeat and authoritative result read, and its notice handling stays on the
same owner. A fresh managed Cloud channel carries the Cloud-signed
`ScopedAuthority` in `ChannelHello.scoped_authority` on message 1 and the
App-session `SessionProof` in the `ChannelFinish` payload of message 3, signed
over the pre-finish transcript hash (`msg1 || msg2`). The Host verifies and
installs the channel atomically, so a fresh connect performs no separate
authority or session-proof POST; an established channel renews its short-lived
permit through the Access authority relay instead of re-handshaking.

The WebSocket client pings every 15 seconds and ends a connection that receives
nothing for 30 seconds (a 45-second idle budget at the default ping cadence).
Reconnect backoff is capped at 30 seconds. A Host whose transport becomes
usable again wakes a sleeping backoff without resetting its counter, so a
flapping Host keeps escalating; only a proven handshake or an explicit
connectivity reset (a platform `NetworkRestored` signal or the cold-start and
foreground reset for that Host) resets it.

The connection owner keeps two facts apart and projects them onto the existing
public `ConnectionState` without adding an FFI state: whether the relay
(device WebSocket) is subscribed, and whether Access reports the Hub online on
`presence/{host_id}`. A subscribed relay with an offline Hub projects a
non-terminal `Offline` with no code, and the socket, ping and reauth loops stay
alive until presence recovers, so a Hub outage no longer looks like a forever
`connecting` relay or triggers a self-sustaining recycle/reconnect loop. A
readiness wait fails at once as `host_offline` instead of waiting out its
deadline, while a subscription alone never counts as Host reachability. An
Access node that predates the presence feed reports nothing, so a subscribed
relay keeps projecting `connected` and relay reachability remains the only
signal. The data plane never waits for the control plane: a profile with a
persisted Access route dials its WebSocket immediately, and the
`/api/v1/client/hosts` directory read reconciles a migrated route in the
background (retire the stale handle, reset backoff, dial the new node).

A query deadline covers connection readiness, publication and receipt. Dropping
the operation releases its correlation entry. A WebSocket credential refusal is
checked against Access before it is treated as a grant decision. Device-scoped
event channels may carry ciphertext for a sibling connection. An observer opens
only envelopes addressed to its own Host, Device and Noise channel.

Session wait uses read-only Host observations with one monotonic caller
deadline. Each slice has a bounded reply window so a lost transient waiter can
be recovered before the overall deadline. Only a verified Host timeout
observation near the end of that deadline is returned as a business timeout.
A late or missing reply is a transport error. Cancellation addresses the same
session, wait ID and Noise channel as the native wait.

The initial device transport has one active watch per Core instance. Competing
calls fail explicitly rather than opening clients with the same WebSocket identity.
Timeout/callback cancellation releases admission and aborts the pump; normal
completion attempts bounded Unwatch cleanup, and connection close, ordered
disconnect or snapshot reconciliation bounds abandoned observations.
Multi-session WebSocket multiplexing is deferred until required by a real consumer.

A client installation identity is the per-instance id plus its Noise static
keypair. It is created lazily on first pairing and persisted before any network
request; grants, transport tokens and reconnects do not change it. Revocation
clears authorization while preserving the identity; explicit forget removes it.
One self-heal exception: when the signed-in directory request is refused with a
global `device_revoked`, `Core::account_hosts` forgets the dead local Device
identity and stale pairing material and retries the directory without a device
id, so the next pairing mints a fresh identity. A refused pairing attempt
(`connect_cloud`) still preserves the local identity until explicit forget.
There is no silent key rotation. An explicit client rotation revokes every
Host grant and ends every linked App session except the initiating one
through one atomic, idempotent account-service rotation. That operation
replaces the key while preserving the client id; Core stores the new key
locally afterwards. Ordinary client revocation ends every linked App session
and never uses a retention mode. The client must re-pair every Host. Cloud
emits `device_cleared` revocation-log entries for the Hosts whose old Device
revocations the rotation cleared so upgraded Access nodes admit re-pairing;
older nodes skip the unknown kind and retain the Host fence until upgraded.
Resetting without rotation creates a new client id and keypair. The account
service registers the installation on first pairing and can revoke every Host
grant it owns without changing any Host
identity.
A per-Host Cloud Device removal (`revoke_cloud`) is idempotent within one
installation key generation: its operation id and local revocation status are
scoped by the device id, Host id and the current installation public key. A
true retry before rotation reuses the same id; rotation or re-pair starts a
fresh generation with a fresh id and clean local state. If a persisted id
receives `intent_conflict` (for example another profile rotated the shared
installation, or an identity reset superseded the id), Core retires that stale
id and retries exactly once with a fresh id; a fresh-id conflict still
surfaces. A successful 200/202 still adopts Cloud's recorded durable id (for
example an operator-created row) so later retries send the same key.

Queries may retry after channel loss. Controls keep their original command IDs
and use result recovery instead of blind execution retries. Confirmed revocation
clears authorization/cache material but preserves device identity (the directory
`device_revoked` self-heal above is the only automatic exception). Explicit
forget removes identity. A successful `revoke()` returns `RevocationOutcome` with the
device ID and an explicit `Recorded` or `Unverified` status for retained
unconfirmed command or pairing identities. A confirmed passive revocation with unverified
retention returns `RevokedRetentionUnverified` (wire code `revoked`). A missing
cache can mean either no cache was ever created or its identities were lost;
Core does not infer which. The snapshot uses the same initialized SQLite
connection only after checking profile provenance; an unavailable or unproven
connection is not read. Token and cache-key entries are removed from SecretStore
before waiting for transient database contention; an already-live Cache may keep
its in-memory key copy until its references are released. Transport, source and
decoding errors are not grant revocation.

Windows cleanup must not initialize a missing cache to infer retention. A cold
existing cache is opened read-only without migration before remote revocation;
its SQLite native handle, the pinned profile and the singly linked database
entry must match their volume and 128-bit file identifiers. Missing or unproven
data retains an unverified marker. Reparse points and unexpected SQLite sidecars
are rejected. Cache reads on Windows check the same confirmed revocation fence
as Unix. An obsolete connection releases its handle without discarding the
durable journal; authoritative cleanup closes the database before unlinking it.
Failure to retain a pending pairing identity cannot be reported as a saved
snapshot merely because the command snapshot succeeded.

Confirmed global revocation removes any retained pairing FINISH credential after
saving only its redacted identity. The instance retains an opaque revocation
epoch after transient cleanup markers are removed. Pairing captures this epoch
before HELLO and checks it under admission both before retaining FINISH and before
installing credentials; a late result from a prior epoch cannot overwrite a newer
pairing.
Before sending pairing FINISH, Core stores the exact confirmed request and Host
pin in SecretStore. Its locally generated random transport credential is bound by
hash into the Noise payload. `operation recover` reuses the original request after
response loss or restart, checks the endpoint, Host pin and Device key, and
commits the verified regional credentials. Core removes the pending material
after the receipt and selected Host are durable. Explicit forget also removes
the pending material.

Pairing persists the Noise-authenticated Host fingerprint. Fresh channels check
that pin after Noise message 2 and before sending the device's message 3. A key
mismatch keeps pairing, credentials and recovery metadata intact; it never implies
revocation. Missing or changed pins require verification before Core opens a
channel.

Before the first control HTTP submission, Core durably records its Access URL,
Host/device, confirmed Host fingerprint, request ID and command ID as an uncertain
intent, without plaintext command content. Retries reuse the same encrypted request
and IDs. Only a failure proven
to precede every HTTP send removes that intent; lost receipts, cancellation and
process restart retain it. `pending_commands()` exposes recovery identities and
`recover_pending_command(request_id)` reads the outcome over a fresh authenticated
channel without submitting another control. Recovery refuses a different device
or Access endpoint/Host fingerprint and rejects mismatched request identities.

Pairing creates the cache encryption key under the instance identity lock
before publishing regional state. SQLite schema inspection and updates run in
one write transaction so concurrent Core processes serialize initialization.

A foreground send attaches its scoped WebSocket receiver before submission, then
waits for state changes instead of polling status. It reconciles the original
request once on attach and on reconnect, reads the complete result over HTTPS
only on a matching notice, and reserves one final authoritative lookup before an
authorized wait would end unconfirmed; no repeating status loop runs while the
receiver stays connected. An exact-request heartbeat renews only that request
while the wait is live, stops on completion, cancellation or a terminal
response, and never treats a result read as renewal. An accepted receipt is not
confirmed execution.

Derived development cache schemas can be rebuilt; credentials and command outcome
metadata are retained. OS keyring, TLS and real-source behavior require their own
release acceptance; isolated fixture evidence is not a deployment claim.

Cache schema version 3 adds projection identity to conversation views, staged
views, committed messages, staged messages and history receipts, plus a
per-cache install ID, a monotonic cache generation and per-view generation.
The migration is additive: existing version-2 rows stay in place with an empty
projection identity and command recovery, session summaries, hosts and pairing
stay untouched. An empty or changed projection is fenced on every read,
including offline reads, until a complete replacement installs the active
projection. A cache with no installation for a session returns a finite empty
cache page; a continuation that refers to a replaced or evicted installation
fails with `snapshot_required`.

Cache schema version 4 adds the additive `model_catalogs` table, storing one
sealed model catalog per `(host_id, agent_id)` with associated data binding the
Host and Agent identities. Schema version 5 adds the readable
`sessions.agent_id` index beside the sealed summary. The index is derived and
unauthenticated; the sealed `instance_id` remains the authenticated attribution.
Read paths never rewrite attribution from the index: `read_sessions` and
`get_session` return the decrypted summary attribution and repair a divergent
index from the ciphertext. When the sealed summary names no Agent the row stays
unmapped for attribution, though a non-empty index may still serve cache-first
resolution only. Conditional catalog writes honor the same authority: a sealed
Agent mismatch rejects the write and repairs the index, corrupt ciphertext is
rejected rather than read through the index, and only an Agent-less summary
leaves the index as a cache-first resolution hint. Scoping, replacement and
retention likewise follow the sealed summary, not the index.

Upgrading from schema 4 is additive: existing session rows stay in place, then
a one-time crash-safe backfill copies the index from each readable summary in
the same Immediate transaction as the `session_agents_backfilled` marker.
Corrupt legacy summaries are skipped rather than bricking the cache, and
post-marker rows with an empty or divergent index are repaired lazily from the
ciphertext. Partial upserts preserve only an authenticated mapping from the
existing sealed summary and never promote the index into attribution. Schema 5
is one-way: older binaries cannot open an upgraded cache.

Conversation message/staging payloads have a 128 MiB logical cache budget. Cache
writes evict the oldest stored complete views with their cursors and receipts,
never individual messages beneath a retained cursor. Replacement and eviction
bump the cache generation so an old continuation cannot walk a new namespace. The view being written is
protected; an oversized replacement rolls back, discards its staging and reports
`payload_too_large`, retaining the previous committed view. Opening a cache also
trims old views. This is a retained-payload budget, not a physical SQLite file-size
limit; freed pages are reused. Session summaries and durable command recovery
metadata are separate and are not discarded by history eviction. Offline cached
messages may therefore be unavailable for an evicted view; online access reloads
an authoritative snapshot.

Conversation drafts are an additive cache table scoped by explicit
`(host_id, session_id)`. Draft text is sealed with the profile cache key and
AEAD associated data binding the schema and both identities before it reaches
SQLite; the database and `SecretStore` never hold draft plaintext. Empty text
deletes the row, the accepted size is bounded at 256 KiB, and the profile must
be paired. Confirmed revocation and explicit forget delete the cache file, so
they remove drafts and their key with the rest of the local conversation store.

`Core::open_with_diagnostic_sink` registers a receiver for one client instance.
Callers can reserve the trace ID for initialization events with `DiagnosticContext`
and pass that context to `Core::open_with_diagnostics`.
`Diagnostics::record` assigns the time, trace ID and severity. The same event
feeds the sink and, for operation stages, the bounded failure history. The
sink receives an immutable event on the producing thread and may be called
concurrently. The caller controls delivery and formatting.

`diagnostics_snapshot()` owns one immutable redacted capture. Core serializes
the document once from allowlisted facts: schema/version, capture time and a
safe capture ID, the Access address already exposed by doctor, command counts,
ordinal Host labels with in-process connection state, aggregate metrics, the
retained failure's trace ID and bounded stages, and the field/redaction
manifest. `text` is exactly those bytes decoded and `summary` is a bounded
view rendered from the same bytes. `diagnostics_snapshot_for_host()` is keyed by
Host: it queries the Host's canonical runtime document once, and a local-only
capture or a capture for another Host is replaced rather than reused. Repeating
the same Host returns its captured bytes. `refresh_diagnostics()` is the only
other way to replace the capture; a failed refresh drops the previous snapshot
so no stale preview or save action remains. `diagnostics_preview()` reads local
state only and never writes a file or opens a channel. `export_diagnostics()`
writes the same bytes through a staged, private local write. The manifest names
the `report.runtime.*` sections as well as the local fields. Message content,
tool parameters, drafts, credentials, invitation and device tokens, PEM
private-key blocks, directory names and Host/device identities are excluded.
The snapshot also carries a local-only label-to-Host mapping for authorized
directory decoration; those Host references are never serialized into `bytes`,
`text` or `summary` and must not be logged or shared.

A Host runtime document that Core cannot decode against the diagnostics schema
is `protocol_version_incompatible` (exit 9, action `upgrade`), the same terminal
classification as any other unsupported peer contract; it is never reported as
an internal or retryable failure.


Use a fresh instance for the cutover. Its identity, pins and operation history
belong to that instance. Preserve the previous data directory and credentials
for the preceding release, and recover uncertain operations with the release
that submitted them.

A cache is rebuildable local state; pairing lives in configuration and the
`SecretStore`. A missing or replaced cache key and a non-SQLite cache file are
quarantined and rebuilt automatically without changing the paired identity. A
busy cache or a cache written by a newer schema is refused with `cache_error`
instead of being destroyed, so a downgrade cannot silently discard newer
storage. The last recovery reason is recorded in `cache-recovery.json` and is
readable through `Core::cache_recovery_reason` without opening the cache.
