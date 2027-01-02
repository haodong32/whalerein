# WhaleRein CLI

Run `whalerein login` to set up a production profile and sign in. For local
Cloud or staging, use `whalerein login --environment local` or
`whalerein login --environment staging`. Local Cloud requires the trusted
development CA.

Use `login --profile NAME --environment ENV` to set up another named profile.
Successful sign-in selects it for subsequent commands. Inspect managed profiles
with `whalerein profile list`, switch with `whalerein profile use NAME`, or add
`--profile NAME` to run a single command against that profile. Each profile has
its own configuration, device identity and data under `~/.whalerein/profiles/`.

For Standalone or explicit configuration, use `--config FILE`. A relative
`data_dir` resolves beside the selected TOML file.

### Optional local credential storage

On macOS and other Unix platforms, pass `--secrets-dir PATH` to store CLI
credentials in a local directory and avoid system keyring prompts. The
directory is created on the first secret write with mode `0700`. Credential
files use mode `0600` and are unencrypted on disk. Choose a private location
under your home directory outside the instance's `data_dir`.

Use a separate TOML file with a fresh `data_dir`, then sign in and connect
again. System keyring entries are not migrated. Pass the same absolute
secrets path on each invocation for that instance.

```sh
whalerein --config ~/.whalerein/staging-local.toml --secrets-dir ~/.whalerein/staging-secrets login
whalerein --config ~/.whalerein/staging-local.toml --secrets-dir ~/.whalerein/staging-secrets host connect <host-id>
```

### Cloud commands

```sh
whalerein status
whalerein login
whalerein host list
whalerein host connect           # when one Cloud Host is connectable
whalerein host show               # Agents and client total for the selected Host
whalerein agent list              # names and stable IDs of shared Agents
whalerein agent show <agent-id>    # stable identity and current incarnation
whalerein session list            # recent sessions across the selected Host
whalerein session list --active   # running or awaiting-confirmation sessions
whalerein session list --attention # sessions awaiting approval or a question
whalerein session list --agent "Agent name" --search release --limit 10
whalerein session list --cwd /work/project  # one exact working directory
whalerein session list --all      # include archived sessions
whalerein session create --agent <agent-id>   # when several are eligible
whalerein session create --workspace <workspace-id>  # shared workspace (DSH Agents)
whalerein session watch @latest --until-idle  # wait for the newest session to settle
whalerein session history <session-id>
whalerein session send <session-id> "Hello"
whalerein session send <session-id> --file prompt.txt
```

Open the verification URL shown by `login` and enter the code in the browser.
The Host directory shows computer presence and this client's pairing separately.
Pass a Host ID or exact unique name to `host connect` when several Hosts are
available. It selects the Host and reports success when the device connection
is ready. Use `host default <host-id>` to switch to a different paired Host.

`account sessions` marks the current CLI sign-in and shows when sessions expire.
`account revoke-all-sessions` signs out all WhaleRein Cloud app sessions for
the account, including this CLI. Revocation prompts for confirmation or
requires `--yes` in scripts.

For self-hosted Standalone, use `service = "standalone"` and a separate data
directory. If the server uses a private CA, set
`standalone_ca_certificate = "./ca.pem"`. Read the invitation from a private
file or an interactive pipe.

```sh
whalerein host connect --invite-stdin < invitation.txt
whalerein session list
```

Compare the fingerprint with a value obtained from the Host. For
non-interactive pairing, pass the verified `--fingerprint <hex>` or `--yes`.
The Hub owner must also approve the device in the local Hub window before
Access activates the grant. Use `--help` on each leaf command to see its arguments. Where supported,
`--host <id>` follows the leaf command and overrides its Host selection.
`--agent AGENT` accepts a stable ID or exact unique name for `session create`,
`session models` and `session model set`, or filters `session list`. For
creation and model lookup, an omitted selector uses the sole eligible Agent
and several eligible Agents require a selection; `session model set` binds a
selection to the session's owning Agent and uses `--agent` only to fence that
owner.
`session create --cwd PATH` starts the session in one working directory and
`--workspace ID` selects a shared workspace instead; the flags are mutually
exclusive. A workspace is an Agent concept: DSH forwards it, while the Codex
adapter rejects the request as `unsupported` because its protocol accepts only
a working directory.
Session IDs belong to the selected Host.

### Shell completion and shorter session targets

```sh
# Print a completion script. No profile, sign-in or Host is needed.
whalerein completion zsh        # also: bash, fish, elvish, powershell
source <(whalerein completion zsh)

# Pin one session to this terminal instead of retyping its id.
export WHALEREIN_SESSION=<session-id>
whalerein session show -
whalerein session send - "Hello"

# A unique id prefix is expanded against the Host's recent sessions.
whalerein session show 3f9c

# `@latest` resolves to the newest session on the selected Host.
whalerein session watch @latest
whalerein session send @latest "Continue"
```

`completion` writes the script to stdout and exits `0`. `--json` is rejected
with `invalid_argument` (exit `2`) so stdout always has exactly one meaning.

`-` as `<SESSION_ID>` reads `WHALEREIN_SESSION`, which isolates the active
target per terminal window without a global mutable selection file. An explicit
session id always wins over the variable. A missing or blank
`WHALEREIN_SESSION` fails with `invalid_argument` (exit `2`).

An exact session id that is already in the local session inventory is used
as-is with no extra Host request. Every other session argument first reads
exactly one bounded page (100 most recent, non-archived sessions) of the
selected Host, before the command runs:

- an exact id on that page is used as-is;
- a unique case-insensitive prefix expands to the full id;
- several prefix matches exit `2` with `invalid_argument` and name up to five
  sanitized short-id/title candidates;
- `@latest` selects the newest session on that page, preferring non-archived
  rows and breaking equal timestamps by session id; an empty or unreadable page
  is a local `not_found` (exit `3`), so the literal `@latest` never reaches the
  Host;
- no match forwards the literal argument to the Host, so an older full id that
  is not on the recent page still works; only the Host then decides `not_found`
  (exit `3`).

The page read is never paginated, so prefix lookup stays one request. An id the
local inventory does not know therefore costs one extra session-list request
before the Host lookup; an exact known id costs none. If that page cannot be
read within the command's own budget, the literal argument is forwarded
unchanged so the command itself reports the authoritative error instead of a
resolution failure. Commands whose `--timeout` leaves one second or less skip
the page read and forward the literal id, so a short observation window keeps
its full duration. Prefix expansion applies to `<SESSION_ID>` positionals only,
never to `session create --session-id`.

## Commands

- `host list` reports directory presence and the latest signed Agent and
  connected-client counts with a freshness marker. `host status` reports this device's own WebSocket connection and access state: a
  device-only network loss can make the local status reconnect while the Host
  remains online in the directory.
- `status` inspects selected paths, service, sign-in and Device access.
- `logout` signs this instance out immediately and reports a pending remote
  sign-out when Cloud or Access cannot yet confirm it. Run `status` or
  `logout` again to retry pending remote sign-out.
- `account sessions` lists Cloud App sessions. `account revoke-session ID`
  signs out an individual App session, and `account revoke-all-sessions`
  signs out all App sessions in the selected Cloud environment.
- `device revoke` applies Device revocation. `--host <id>` is Cloud-only; a
  Standalone profile rejects it instead of ignoring the named Host.
  `device forget` clears local pairing identity. Review prompts or supply
  `--yes` for non-interactive destructive commands.
- `host connect` reports success after WebSocket admission and an authenticated Host
  channel are ready. If the connection times out after pairing, the CLI keeps
  the pairing and reports the retry command. An already-paired Standalone
  Host can also be reconnected by ID without another invitation. JSON reports
  this as `data.ws_ready` (`true`, or `false` together with `paired: true`).
  The retired transport's `mqtt_ready` key was renamed in the hard cutover and
  is not emitted, so JSON consumers must read `ws_ready`.
- `session show <id>` remains a finite metadata summary. `session fork <id>`,
  `session watch <id>`, `session wait <id>` and `session interrupt <id>` operate
  on one Session. Watch uses a bounded recent history window while attaching
  to live updates. Human output reports connection progress on stderr and
  streams new session output on stdout. Human output labels live deltas as
  `[preview: …]`, complete block snapshots as `[snapshot: …]`, and committed
  messages as `[committed: …]`. A snapshot can contain the same text as its
  earlier preview. A shared local Codex App Server supports saved history and
  live observation for sessions driven by either Codex CLI or Desktop.
  `session watch --until-idle` instead exits `0` once Core reports an idle run
  phase or pending user input, with the reason (`idle`, `awaiting_approval` or
  `awaiting_question`) as `data.stop_reason` in JSON and on stderr in human
  mode. It waits for the initial approval and question reads to settle before
  reporting `idle`; only an authoritative question facet (`Current`, or
  `Unsupported` when the Host has no question capability) counts as settled, so
  a stale or unavailable read never reports `idle` and a task that already
  finished does not hang unless its question facet cannot be read. `--timeout` still wins
  and reports `timeout`. `--once` and `--until-idle` cannot be combined.
  When authorized-Host discovery alone consumes a `--timeout` window,
  `session watch` still ends cleanly with zero events (`data.stop_reason:
  "timeout"` with `--until-idle`); only `--once` reports the `timeout` error.
  `session wait --timeout` likewise reports the timeout observation
  (`data.reason: "timeout"`, exit 7 only with `--fail-on-timeout`) even when
  discovery consumed the window. `data.state_observed` is always emitted: `true`
  when Host wait state was read, and `false` (with an inactive placeholder
  `data.state`) when discovery consumed the window.
- `session list --cwd PATH` shows only one exact working directory. A trailing
  `/` or `\` is ignored, path whitespace is preserved, and the filter runs
  before `--limit`, so the limit counts matching sessions.
- `session history <id>` reads one bounded committed-history page, newest first,
  without creating a watch lease or changing the cache. Messages are
  chronological inside the page. `--continuation <token>` walks toward older
  history; an expired, stale or wrong-scope token fails with `snapshot_required`
  and asks you to restart without `--continuation`. The human page prints the
  exact command for that token. `--cache` reads the eligible encrypted local
  cache explicitly (an empty cache says so); a cache-sourced continuation must
  also be read with `--cache` (the printed command includes it),
  `--message <reference>` resolves
  one exact committed message, and `--max-messages` / `--max-bytes` bound the
  page.
- `session download <id> <reference> --to <dir>` saves one verified
  attachment. Use the `save_command` shown by `session history` (or its human
  `Save:` line); the reference is opaque and belongs to that Host and session.
  `--name <name>` overrides the Source-suggested file name, `--force` explicitly
  replaces an existing final file, and `--timeout <seconds>` bounds the whole
  transfer. Without `--force` a collision preserves the existing file. A
  verified file appears only after the local save commits; a failure removes
  temporary data and leaves existing files unchanged. Success is reported after
  that commit, never before. Recovery is always a fresh transfer, not a resume.
  An attachment without a Source name is shown and saved under a media-derived
  name (`attachment.png`, `attachment.bin`, ...). Rows the Source cannot expose
  explain why no save action is available. When two rows share a suggested
  name, later `Save:` commands add a distinct `--name`. Large images show an
  estimated decoding memory note before you download them.
- `session model`, `session queue`, `session approval` and `session question`
  expose advanced operations and their verification guards.
- `session approval list <session-id>` shows pending approvals and the
  available review details. Run `session approval approve <approval-id>`
  or `session approval reject <approval-id>` to review the current request and
  confirm your decision. Scripts must supply the reviewed `--digest` and
  `--version` from JSON. The Host checks that the approval still matches.
- `session question list <session-id>` lists questions and offered options.
  `session question answer <session-id> <batch-id>` prompts for each answer.
  For a script, use `--input FILE` with an `answers` array of objects containing
  `id`, `selected` (option labels), and optional `custom` text. Use `-` for
  standard input. Include the reviewed `--epoch`, `--version`, `--digest`, and
  `--phase` from JSON to bind it to a specific batch revision. Supplying
  `--command-id ID` recovers that command identity from the Host journal before
  reading the question, so a retry still returns the original outcome after the
  batch has settled or advanced; only when the Host proves the identity absent
  does the command fall through to a fresh answer (and its input requirements).
  Recovery is scoped to the session of the local answer command: a command id
  recorded for another session is refused with `conflict` (exit 8), a command
  id this profile recorded as a non-answer lifecycle command (`create`/`fork`)
  is refused locally with `conflict` (exit 8) even before Host recovery, and a
  durable non-answer command whose outcome the Host journal proves is refused
  with `conflict` (exit 8) because the requested answer was never submitted
  under it. A pending/non-terminal command without such local proof (for
  example a still-unresolved `send`) returns `unknown` (exit 7), as does an
  unbound or foreign answer handle, instead of being blindly resubmitted.
- `session send <id> <text>` follows the submitted message's reply and renders
  the confirmed committed message in the original command. `--detach` returns
  the submission receipt. `--timeout <seconds>` limits observation. Pending
  approval or question input shows the scoped inspection command. If the later
  content read fails, the confirmation stays and the exact
  `session history --message` command is shown; never resend because content was
  unavailable. Use `--stdin` for piped UTF-8 text, `--file PATH` for a file,
  or `--` before inline text that could be parsed as a flag.
- `--show-reasoning` renders typed reasoning blocks in live, `session history`
  and confirmed send output. It is off by default and never changes
  authorization. Hidden reasoning does not satisfy `session watch --once` and
  does not appear in default JSON.
- Human tool results are capped at 8 KiB with a hidden-byte note; `--full`
  shows the complete text. JSON always carries complete values.
- `operation list` displays retained operations. `operation recover <id>`
  checks the original operation using its recorded target. A recovered
  lifecycle receipt keeps its terminal disposition: `UNKNOWN` exits 7 with
  `unknown`, `FAILED` keeps its lifecycle error and exit, and only
  `READY`/`READY_WITH_WARNING` exit 0. Recover uncertain
  sends before submitting another message. An interrupt during recovery reports
  `unknown` (exit 7); inspect `operation list` and retry `operation recover <id>`,
  because recovery may already have completed the original operation or
  submitted its pairing finish. After a revocation, opaque unconfirmed command
  identities retained for review are listed under `unconfirmed_revoked_commands`
  (human rows end in `unconfirmed_revoked`); they carry no Host or command
  data, are not recoverable through this profile, and must not be reused for a
  new pairing.
- `doctor` asks one Host for its canonical, redacted `RuntimeSnapshot` and shows
  build, uptime, Cloud, source, channel, watch and recent-error sections; it does
  not probe directories or infer source state. `doctor --export <file>` writes
  that same captured report. A new path is created with 0600 permissions in one action,
  in terminal or noninteractive use, without `--yes`. An existing regular file
  needs an interactive overwrite answer or `--yes` in noninteractive use; a
  refusal, symlink or directory leaves it untouched. The report is never uploaded.

## Machine output

`--json` on a finite command writes exactly one newline-terminated
`whalerein/client/v1` JSON envelope on stdout with a command and typed data or
an error. Errors contain a stable code and message. An uncertain outcome
includes the operation ID when available and uses exit status 7. Explicit
`session watch` is the only streaming stdout command and emits scoped JSON
events. Sign-in prompts, progress and diagnostics use stderr.

Exit status bands are stable as well: `0` success, `1` internal, `2` caller
input or configuration rejected before any Host effect, `3` not found, `4`
identity or authorization mismatch, `5` Host or transport unavailable, `6` Host
rejection, `7` expired or uncertain outcome, `8` conflict or retryable pending
state, and `9` unsupported or incompatible. Standalone failures keep the Wire
bands: `invitation_invalid` and `insecure_downgrade` exit 2, `server_mismatch`
exits 4, `tls_untrusted` and `local_network_denied` exit 5, and
`invitation_expired` exits 7.

SIGINT/SIGTERM cancellation and pending-state exit codes follow the
[CLI signal contract](../../docs/architecture/cli.md#signals-and-cancellation):
Cloud `device revoke --host` can exit 8 with `revocations_pending` (retry),
while pending `account revoke-*` and `logout` remain exit 0 with pending
notices. Prompt lines are capped at 1 MiB, `--stdin` messages at 16 MiB and
pairing invitations at 16 KiB. A signal delivered before a prompt installs its
temporary handler may require input or a second signal.

A signal during the Host or Session target resolution reads that precede
dispatch (a slow Host directory listing or recent-session page lookup) cancels
the read and exits 2 with `cancelled`; nothing was sent to the Host. Do not
confuse that local cancellation with the exit 7 uncertain outcomes that begin
once dispatch submits work.

`session history` JSON data contains `target`, `source` (`online` or `cache`),
`projection`, `complete`, chronological `messages`, folded `activities`,
`attachments` with `reference` and `save_command`, and a usable `continuation`
or `null`. `--message` returns the same typed `message` plus its `reference`.
`session send` JSON keeps `reply.state`, the confirmed `reference` (and the
nested `reply.reference`), typed `input_kinds` when applicable, the typed
`message` when its read succeeds, and a stable `read_error` when it does not. Reasoning blocks appear as
`{"type":"reasoning"}` only with `--show-reasoning`.

`session download` JSON data contains `target`, the opaque `reference`, the
written `path`, `name`, `bytes`, `sha256`, `media_type` and `verified`. Progress
never enters stdout. In `--json` mode each progress update is one
`{"event":"download_progress","received":N,"total":N}` object on stderr; human
mode uses a throttled `Progress: received/total bytes (percent%)` line. The
envelope is written only after Core verified the bytes and committed the file.

## Detailed diagnostics

Pass `-v` or `--verbose` before or after a subcommand to include informational
and debug events. The default log level includes warnings and errors. When
combined with `--json`, diagnostic events on stderr use one JSON object per
line. Use the `event` and `trace_id` fields to locate request and connection
stages. `command_completed` includes the actual `exit_code` and the
`outcome_exit_code` selected by command execution before writing its result.
Interactive prompts can also appear on stderr. Diagnostic delivery is
best effort when stderr falls behind. The CLI limits how long it waits for
queued diagnostics after writing the command result.

```sh
whalerein --verbose --json host list > result.json 2> diagnostics.log
```

The same shape applies to history and send recovery. stdout stays one command
envelope (or watch events); stderr is one JSON event per line when `--json` is
also set. Correlate both streams with `trace_id`.

```sh
# One history page on stdout, redacted stages on stderr.
whalerein --verbose --json session history <session-id> > page.json 2> history.log

# One verified save on stdout, progress and download stages on stderr.
whalerein --verbose --json session download <id> <reference> --host <host> --to ./downloads > save.json 2> download.log
jq -c 'select(.event == "download_progress" or (.stage // "" | startswith("download_")))' download.log
jq '.data.path, .data.sha256, .data.verified' save.json

# Find the bounded history/send stages without touching stdout.
jq -c 'select(.stage | startswith("history_") or startswith("send_"))' history.log

# A later content-read failure remains a successful confirmation.
whalerein --verbose --json session send <session-id> "Hello" > send.json 2> send.log
jq -c 'select(.stage | startswith("send_"))' send.log
jq '.data.reply, .data.read_error' send.json
```

Stable diagnostic stages include `history_page`, `history_projection`,
`history_continuation`, `send_reply_confirmed`, `send_input`,
`send_reply_read`, `download_open`, `download_admission`, `download_part`,
`download_verify`, `download_commit` and `download_cancel`. A failed download
stage is a bounded warning diagnostic even without `--verbose`; verbose adds the
successful transfer stages. Events exclude message and reasoning bodies, tool
parameters, attachment names and contents, local paths, raw cursors and
credentials. Diagnostic delivery is bounded and best effort; the command result
is written before the CLI waits briefly for queued diagnostics.

## Replace an existing installation

On the old client, settle pending sends and connections while their original
authority and credentials are available. Stop old client processes. Choose a
new data directory, open the new TOML, then sign in and pair a fresh Device.
Keep the old directory and credentials for inspection. Revoking an old grant
is a separate authenticated action.
