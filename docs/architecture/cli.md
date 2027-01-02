# WhaleRein CLI Architecture

The CLI selects a named profile or explicit configuration path and SecretStore,
then opens Core and formats typed outcomes. The login command can initialize a
named profile with the shared typed config writer. `profile list` runs before
opening Core or the SecretStore to inspect managed profiles under
`~/.whalerein/profiles/`, the active selection, and any active legacy
`~/.whalerein/config.toml` (rejecting `--config` or `--profile`). The active
profile changes only on successful login or explicit profile selection. On Windows, Core
protects new secrets with current-user DPAPI and stores the encrypted values
under `%LOCALAPPDATA%\whalerein\secrets`. Existing Credential Manager entries
remain readable and credential deletion clears both stores. On Unix, the
system keyring is the default and `--secrets-dir` selects owner-only local
files for that invocation. Core owns
TOML validation, endpoint selection, authority binding, credential storage and
the client instance lifecycle.

| File | Responsibility |
| --- | --- |
| `cli.rs` | Grouped command grammar and argument validation |
| `app.rs` | Headless mobile client: drives `AppController`, prints `StoreSnapshot` JSON and `LiveDelta` NDJSON |
| `run.rs` | Dispatch, history/send recovery, attachment download, interactive prompts and cancellation |
| `output.rs` | Human and machine output, reasoning policy, download progress and shell-safe guidance |
| `main.rs` | Streams and process exit codes |
| `diagnostics.rs` | CLI diagnostic receiver, level filtering, and stderr formatting |

Core resolves one Host and Session before sending a request. The resolved key
travels with the request and its observation. A durable send record binds the
operation ID to the original target and intent before transmission. Recovery
uses that record's pinned Host identity. The CLI renders typed statuses and
includes the operation ID when an outcome is uncertain. Detached send reports
the receipt available at submission. Foreground send follows the durable
receipt, resolves the confirmed canonical message through Core's public history
read, and renders its typed blocks in the original command under one remaining
deadline.

`host list` reads the selected service's directory once. In Cloud mode the
human view shows presence and this installation's pairing independently.
Counts describe the Host's last signed summary. The human timestamp is
relative and records its stale status. JSON retains the Unix milliseconds and
the service directory metadata.

`host status` opens this client's Host connection, waits a bounded time, and
reports its authoritative connection `state`, terminal `code`, and
`since_unix_ms`. `host connect --json` reports `data.ws_ready`: `true` after the
WebSocket Host channels are ready, or `false` with `data.paired = true` when a
paired Host connection timed out. The retired transport's `mqtt_ready` key was
renamed without an alias in the hard cutover, so scripts must read `ws_ready`.

`host show --host HOST` reads the Host's live Agent catalog and connected-client
count. JSON under `host.show` includes `host_id`, `connected_clients`, and
`agents`.

`agent list --host HOST` displays Agent name, product, status, sessions, and
clients for one Host. Omit `--host` to use the default or sole eligible Host.
`agent show AGENT --host HOST` accepts a stable Agent ID or an exact name and
shows the current incarnation separately. JSON under `agent.list` includes
`host_id` and `agents`. JSON under `agent.show` includes `host_id` and `agent`.
Agent rows include `agent_id`, `name`, `product`, `profile`, `status`, `conflict`,
`sessions`, `clients`, `last_seen_unix_ms`, `current_instance_id`, `availability`,
`capabilities`, `checked`, and `store_scope`.

`session create --agent AGENT`, `session models --agent AGENT` and
`session model set --agent AGENT` resolve a stable Agent ID or exact unique
name. For create and model-catalog reads, an omitted selector uses the sole
eligible Agent and multiple eligible Agents produce `selection_required`
(exit 2); `session model set` binds a selection to the session's owning Agent
and uses `--agent` only to fence that owner.
`session create --cwd PATH` starts the session in a working directory, while
`--workspace ID` selects a shared workspace instead; the two flags are mutually
exclusive. A workspace is an Agent concept: the DSH adapter forwards it, and the
Codex adapter rejects the request as `unsupported` because `thread/start`
accepts only a `cwd`. `--preset NAME` selects an Agent preset, and
`--session-id ID` asks the Host to reuse that existing public session; an Agent
that cannot reuse it returns a new session instead.
`session list` aggregates the authorized Host inventory by default and
filters by Agent when requested. A complete filtered response replaces only
that Agent's cached summaries. Fallback applies the same filter. Mutually
exclusive `--active` (running or awaiting confirmation) and `--attention`
(awaiting confirmation) flags filter the aggregated rows locally before the
display cap is applied. `--cwd PATH` keeps one exact working directory before
that cap as well, so `--limit` counts matching sessions instead of truncating
first; both the filter and every row are compared after trimming a trailing
`/` or `\` separator, while roots (`/` and `C:\`/`C:/`) are preserved; path
whitespace is significant and only a blank filter means unfiltered. Human output defaults to the
20 most recent matches and marks incomplete or cached results. JSON is complete
by default and supports an explicit `--limit`.
Core assembles that complete inventory: it resolves the Agent ID or exact name
(falling back to the cached catalog when the Host is offline), drains every page
of the Host's opaque cursor, restarts a traversal whose cursor the Host
invalidated as `snapshot_required`, and refuses a repeated cursor. The CLI
forwards the Agent, search and archive filters to Core, applies the
`--active`/`--attention` state filters and `--cwd` to the aggregated inventory
locally, then renders the projected list. The inventory request has no
workspace selector, so `--cwd` is a client-side exact filter (with the trailing
separator normalization described above) rather than a Host-side one.

Every session command resolves its `<SESSION_ID>` positional once, through one
selector policy. `-` reads `WHALEREIN_SESSION`, an exact id already in the local
inventory or a canonical UUID resolves with no extra request, a unique
case-insensitive prefix expands against exactly one bounded recent page, and
`@latest` selects the newest non-archived session on that same page. The page
read asks for visible sessions only, so the selector's archived fallback
applies only when a Host answers with archived rows despite the archive filter.
`@latest` is a local selector: an empty or unreadable page is a local
`not_found` (exit 3), and the literal placeholder is never forwarded to the
Host. Prefix expansion skips the page when the command's own `--timeout` leaves
one second or less, so a short observation window is not spent on resolution;
`@latest` still reads within whatever budget remains, because it cannot be
forwarded.

`doctor` captures one immutable, redacted document. When an authorized Host
resolves, it consumes that Host's canonical `RuntimeSnapshot` through one
diagnostics query and renders its build, uptime, Cloud, source, channel, watch
and recent-error sections together with local unfinished-command counts. It does
not re-probe sources or infer them from the Host directory. A resolved Host that
cannot answer is an explicit `unavailable` failure with no capture or file
written. When no authorized, paired or unambiguous Host is available (before
pairing, after revocation or while Access is unreachable), doctor still captures
and renders the local facts and marks the runtime section unavailable instead of
failing. `--export` inspects its explicit destination first: a directory,
symbolic link, trailing-separator path or other unsafe target is
`invalid_argument` before any Host resolution, so a degraded Host cannot mask
it. `host list` and `host status` remain on `ConnectionSnapshot`; they never
substitute the runtime snapshot for connection truth.

The local-capture fallback is deliberately limited to resolving a *default*
Host. An explicit `--host` is caller intent: if that Host is unknown or not
authorized, doctor returns `not_found`/`unauthorized` and writes no capture or
file; if it is authorized but cannot answer (including Access being down), doctor
returns the explicit `unavailable` (exit 5) failure. An unsupported Host runtime
snapshot `schema_version` is `protocol_version_incompatible` (exit 9,
`upgrade`), not a partially decoded report. This keeps a typo or stale explicit
selector from silently producing a different Host's local diagnostics.

`session show` reads live metadata and labels the cached summary if a
transport failure requires fallback. `session history` is the
independent committed-history entry point. It performs one bounded Core page
read with no watch lease, WebSocket subscription or cache write, starts with the
latest page and walks older pages only through the opaque Core continuation.
The first visible page packs the largest in-order prefix that fits the encoded
WebSocket result packet; when the leading record alone does not fit, Core returns it
through the authorized ciphertext reference without changing the command. The
CLI renders the same page either way, and bulk history may carry a larger page
by reference.
`--cache` selects the eligible encrypted local view explicitly. `--message`
resolves one scoped committed-message reference through the same history module.
Pages identify their source, keep messages chronological within the page and
expose a usable continuation. A stale, expired or wrong-scope token is an
actionable `snapshot_required` failure that restarts traversal; it is never
silently retried. Raw cursors and continuations are user-facing output only and
never enter diagnostics.

Reasoning is a typed block, not answer text. A global `--show-reasoning` option
is off by default and applies to live observation, online and cached history,
and a confirmed send reply. Human output labels the block; JSON preserves the
`reasoning` type. Hidden reasoning is absent from default JSON and does not
satisfy `session watch --once`; Core reports answer and reasoning preview
prefixes separately, so a hidden prefix never offsets visible text. This is a
presentation policy only and never changes authorization.

`session watch --until-idle` turns the same stream into a bounded wait. It
subscribes to Core's conversation and question facets plus the bounded recent
history window (the default watch subscription stays conversation-only) and
exits `0` when a delivered normalized state reports pending approval
(`stop_reason: "awaiting_approval"`), an answerable question batch
(`"awaiting_question"`), or an idle run phase once both the initial approval
query (`approvals_loaded`) is ready and the question facet is authoritative
(`freshness` is `Current`, or `Unsupported` for a Host without question
capability). `Loading`, `Stale`, and `Unavailable` never establish idle, and a
question `Reset` clears both readiness flags so a reconnect must re-establish
them. Waiting for both initial reads keeps an in-flight
approval or question read from looking idle while still exiting immediately on a
fast task that finished before the watch started. An explicit `--timeout` still
wins and reports `"timeout"`. JSON keeps the streamed events and adds
`data.stop_reason` to the final envelope; human mode writes the stop vocabulary
to stderr. `--once` and `--until-idle` are mutually exclusive.

Human tool-result text is bounded (8 KiB per result) with an explicit hidden-byte
marker; a global `--full` disables the cap for human output. JSON always carries
complete values. An attachment without a Source name is shown and saved under a
media-derived default, unavailable rows explain why no save action exists, and
duplicate suggested names receive distinct `--name` arguments in printed save
commands.

Send renders one typed outcome. `Committed` reads the canonical message through
history and shows the reply. A later content-read failure preserves the
confirmation and prints the exact `session history --message` command;
`snapshot_required` additionally explains that the reference is stale and must
be refreshed. Pending input shows only the evidenced approval/question
inspection commands scoped to the original Host and session. Pending and
uncertain outcomes show neutral next steps. Guidance uses shell-safe quoting,
and content unavailability never resubmits a send. JSON keeps the typed reply,
input kinds, message and read error.

The Host adapter translates native attempt evidence into a scoped result.
Watch output contains normalized typed conversation events. Finite machine
commands write exactly one `whalerein/client/v1` JSON envelope on stdout.
Progress and diagnostics stay on stderr; in `--json` mode each diagnostic is one
structured JSON event. The CLI opens Core with an instance-local diagnostic
receiver whose bounded queue makes delivery best effort. `--verbose` enables
informational and debug events alongside warnings and errors, including the
Core history projection/page/continuation and send confirmation/input/read
stages. `session download` reads one authorized attachment reference from
history, requires the owning session and an explicit destination directory, and
delegates verification and the atomic local save to Core. Progress is throttled
on stderr (structured events in JSON mode); exactly one result envelope is
written after a verified commit. Failures state whether existing data was
preserved and how to start a fresh transfer. The CLI never reads bytes for an
unsupported, oversized or unauthorized read, and never displays success before
the save commits.

## Signals and cancellation

SIGINT and SIGTERM are equivalent. Once the signal handlers are registered,
the process does not die from the default disposition: a signal before a
journaled command submission is a local cancellation (exit 2, `cancelled`),
while a signal after submission is an unresolved outcome (exit 7, `unknown`,
retained command identities and recovery guidance). Commands whose remote or
local effect has no pending-command snapshot (`device revoke`, `device rotate`,
`device forget`, `account revoke-session`, `account revoke-all-sessions`,
`question cancel`, `operation recover`, `logout`) report `unknown` (exit 7)
instead of claiming nothing was sent. In particular, `question cancel` sends a
best-effort
cancellation query rather than a journaled command, so an interrupt after it
starts cannot prove that the Host did not receive the request. `operation
recover` may submit a pairing recovery FINISH or retire an earlier command
while creating no new pending-command identity; an interrupted recovery is
retried with `operation recover <id>` after inspecting `operation list`.
Mutating headless `app` actions report possible pending work (exit 7); read-only
`app` actions and scenarios cancel with exit 2.

The Host and Session target resolution reads that precede dispatch (the Host
directory listing and the single bounded recent-session page) are raced against
the same interrupt. They only read state, so a signal delivered while one is
waiting on Access or the Host drops the read and reports the same exit 2
`cancelled`, instead of buffering Ctrl-C until the read returns. The
after-submission `unknown` outcome starts only once dispatch begins.

`host connect` after a committed pairing is a special case of the same rule:
the pairing (and its Cloud receipt) may already be durable when the bounded
connection wait is interrupted, so the interrupt reports exit 7 `unknown` with
the confirmed pairing recorded (`paired=true`) and retry guidance, rather than
exit 2 `cancelled`.

Cloud `device revoke --host` exits 8 with `revocations_pending` (action
`retry`) while Cloud reports the revocation pending; only a confirmed
`revoked` response exits 0. Pending `account revoke-*` and `logout` remain
exit 0 with explicit pending notices in human and JSON output.

Revocation retains only opaque unconfirmed request identities. `operation
list` reports them in `data.unconfirmed_revoked_commands` and as
`unconfirmed_revoked` human rows, giving the unverified-retention review
guidance an actionable destination. Those rows carry no Host, command or
content data, and the identities are not recoverable through the profile; they
are review evidence and must not be reused for a new pairing.

The standalone failure codes added for self-hosted servers keep the existing
exit bands: `invitation_invalid` and `insecure_downgrade` are input fixes
(exit 2), `server_mismatch` needs re-authorization against the bound server
(exit 4), `tls_untrusted` and `local_network_denied` stay retryable
environment failures (exit 5), and `invitation_expired` is an expired request
(exit 7). `host_offline` and `timeout` keep their earlier mappings. The
`whalerein app --json` envelope serializes Core's `StoreSnapshot` directly, so
new Host projection fields such as `fingerprint` and `access_origin` reach the
CLI without a second mapping table.

Interactive confirmation prompts and `--stdin`/`--invite-stdin` reads poll raw
stdin in 100 ms slices under a temporary synchronous handler, so partial lines
and pipe EOF remain interruptible and a signal returns cancelled exit 2 without
submitting. Prompt lines are bounded at 1 MiB, `send --stdin` message input at
16 MiB and pairing invitations at 16 KiB. The outer async signal select cannot
observe a signal delivered to the tokio handler while dispatch is executing
synchronously before a prompt installs the temporary handler; that prompt-entry
window requires input or a second signal. Signals before handler registration
during early startup retain the default disposition. Non-Unix builds keep
blocking prompt reads, and terminal line editing remains canonical mode.

See the [CLI usage guide](../../apps/cli/README.md) and the [Core architecture](core.md).

## Headless mobile client

`whalerein app …` drives the same `whalerein_core::app_state::AppController` the
iOS app will render, so an agent can reproduce mobile state without a simulator.
`--scenario <id>` builds a deterministic controller with no profile, network or
secret store; omitting it drives the selected profile's Core through the live
backend.

| Command | Effect |
| --- | --- |
| `app scenarios` | List deterministic scenario ids and descriptions. |
| `app snapshot [--store SCOPE]` | Print one store snapshot (`all` by default). |
| `app refresh` | Reload the shell and print it. |
| `app sessions` | Load the switcher through the controller. |
| `app open SESSION_ID [--host HOST_ID]` | Open a conversation and wait for its first projection. |
| `app models` | Load the model catalog and effective-model badge for the open conversation (scenario-only; returns `NotOpen` live). |
| `app send TEXT [--delivery MODE]` | Send through the shared composer policy. |
| `app approve APPROVAL_ID` | Resolve one pending approval. |
| `app answer BATCH_ID --answer ID=LABEL` | Answer one question batch. |
| `app watch [--seconds N]` | Stream `AppEvent` values as NDJSON. |

Live (non-scenario) `app` invocations are one-shot: each starts a fresh
controller, so commands that act on an open conversation (`send`, `approve`,
`reject`, `answer`, `interrupt`, `queue`, `fork`, `older-history`, `models`,
and `select-model` without `--session`) return `NotOpen` live. `ack-alert` acts on
shell reminders and remains live-safe (an unknown id is a no-op). Use a
scenario for scripted multi-step state, or a command's `--session`/`--host`
targeting where provided.

`app select-model PROVIDER MODEL --session SESSION_ID` targets an explicit
session and works on a fresh live one-shot controller: the CLI loads that
session's model catalog before selecting, so the choice is validated against
the target session's catalog. If the catalog cannot be read (for example an
unknown session id), the command reports that read's typed error (such as
`not_found`, exit 3) instead of `stale_catalog`.

`--json` prints the stable envelope
`{"schema":"whalerein/app-state/v1","snapshot":<StoreSnapshot>}`; the `snapshot`
value is exactly the document the mobile projection exposes (store-tagged
records with per-store `revision`). `app watch` writes one JSON event per line
(`{"channel":"snapshot"|"delta",…}`) and finishes with the command envelope.

Live `app open` restores the persisted composer draft after the conversation
opens, mirroring the iOS shell's open-then-`LoadDraft` sequence: the returned
conversation snapshot carries the saved draft text plus its staged local
attachment and remote-reference chips. Draft restoration is best effort; an
unreadable or corrupt draft never fails an otherwise healthy open (the draft is
simply absent, and corrupt attachment metadata only drops the unreadable
chips). Scenario `app open` does not read a persisted draft store; it projects
only the fixture conversation that opening re-seeds.

Live `app open` waits up to 15 seconds for the conversation and its first live
history page to settle. If the first projection is still `loading` (or the
conversation never becomes live) when that bound expires, the command exits 7
with `error.code: "timeout"` and keeps the latest projection in `data.snapshot`,
so a script never mistakes an unsettled partial snapshot for an authoritative
empty conversation. Fast and failed opens return as soon as their state
settles.
