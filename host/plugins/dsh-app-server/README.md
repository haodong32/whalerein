# DSH app server

A DSH plugin exposing one local NDJSON JSON-RPC 2.0 connection per client.
It requires DSH 0.2.2-rc.1 or later and Node.js 26 LTS. A plugin instance
supports up to 32 simultaneous connections. Frames are limited to 8 MiB
before the trailing newline, and string request IDs are limited to 256 UTF-8
bytes.

When initialization advertises `rpc.bulk`, `session.send`, `session.state`,
`queue.read` and `queue.update` can use bounded transfers on that connection.
`bulk.open` reserves a JSON request by method and byte size. Send its UTF-8
bytes in ordered 2 MiB base64 chunks with `bulk.write`, then call `bulk.exec`.
Small requests can call `bulk.exec` with the method and params directly. A
large reply supplies an ID and byte size for `bulk.read`. Close the transfer
with `bulk.close`; disconnect and lease expiry also release its staging.

Install the package in a DSH profile using the profile's plugin manager and
start that profile. On macOS, discover sockets in `~/.dsh-as/`. On Linux,
use `$XDG_RUNTIME_DIR/dsh-as/` or `~/.cache/dsh-as/` when
`XDG_RUNTIME_DIR` is unset. `DSH_APP_SERVER_RUN_DIR` can override the runtime
directory. On macOS and Linux the directory must be owned by the running
user with mode `0700`, and each socket has mode `0600`. A profile keeps the
same `profile_id` while restarting creates a new `incarnation_id` and endpoint.

Send `initialize` with `protocol_version: 1` and a `client` object containing
`name` and `version`. The response lists the callable methods and supported
features. Mutating methods accept `expected_incarnation_id` from the
handshake. Use `session.watch` to receive `session.event` notifications and
refresh from the source after `session.gap`. An approval can be settled by
the local UI or any connected, initialized client with its current guard and
version. See [native service bindings](NATIVE-SERVICES.md) for native behavior.

An App Server advertising `session.wait_ids` accepts independently scoped
waits through `session.wait`. To stop one observation, call
`session.cancel_wait` on the same connection with its session and wait IDs.
Cancellation leaves the native turn running.

A client recovering a missing history interval can use `session.history`
with `after_seq` when the server advertises `session.history_forward`.
Preserve the returned `head_seq` as `through_seq` for every continuation.
A forward `next_cursor` has the form `seq:<number>`. Pass that sequence as
`after_seq` on the next call. The normal `cursor` parameter is for older
pages.

A client that handles continued questions can send `admission_receipt: true`
with `question.answer` when the server advertises
`question.answer_admission`. The `reply_queued` outcome confirms that DSH
queued the complete reply. The question stays in the projection until the
Agent admits it. Omitting the option retains settlement verification.
A client can supply an `answer_id` on an open `question.answer`, then send
`question.abort_answer` with that ID on the same initialized connection.
This releases that command's native claim and leaves the original question
available. The `question.list_stamp` capability supplies a collection stamp
independent of each batch's answer guard. Passing `normalize_admission: true`
projects native queued replies as non-answerable while preserving the
underlying continued question.

If the server advertises `question.content`, send `defer_content: true` on
`question.list` to keep large details out of the inventory frame. An item
with `content.serialized_bytes` carries a summary. To fetch its JSON question
array, send the same `session_id`, `question_id` and `guard` to
`question.content` with `offset: 0`. Decode each `data_base64` chunk, then
advance the byte offset until it reaches `serialized_bytes`. If the guard
changes, discard the partial read and refresh the list. Session listings mark
each row with `archived` from the native workspace registry and keep archived
Sessions in the inventory. Listings omit `subagent` and `side` conversations
from the top-level directory, matching DSH, while ordinary and `rewind`
Sessions stay listed. Directory clients can request `summary_only: true` on
`session.list` for identity, location, update time, title, archive state and
lightweight running/queued counts without the projection payload; when a live
state read is unavailable, the row's native `running` flag is used.

`attachment.open` returns a handle and chunk bound. A repeated
`attachment.pull` at the last delivered offset replays that chunk only when
`max_bytes` still bounds it; a smaller bound returns `guard_mismatch` because
the stream position already advanced. Close and reopen the handle to change
the chunk size. A final chunk carries the SHA-256 of the delivered bytes.

Set `pendingQueueEnabled: false` to omit queue listing and mutation RPCs
from the profile's App Server without disabling native queue behavior.
Set `approvalTtlMs` in the plugin configuration to change the decision window
for the profile. It defaults to 300,000 milliseconds. Set `approvalMode` to
`delegate` to leave decisions to the local DSH UI and omit the approval RPCs
from the advertised capabilities. The default mode is `claim`.

On macOS and Linux, an explicit plugin setting of `listen: tcp://127.0.0.1:<port>` uses
loopback TCP. Obtain the bearer token from the owner-readable `.token` file
in the runtime directory and supply it as `auth_token` during initialization.

## Windows

Start DSH with this bundle installed. Read the `*.pipe` files under
`%LOCALAPPDATA%\dsh-app-server\run` (or `DSH_APP_SERVER_RUN_DIR`). Each file
contains the full local named pipe path. Open that path as a byte stream and
send the same `initialize` request. Ignore pointers whose pipes have stopped.
The runtime directory and pointer files have a DACL restricted to the
running Windows user's SID. The pipe applies the same restriction at
creation and rejects remote connections. Clients should verify the owner and
DACL of the directory, pointer and connected pipe before sending requests.

The plugin automatically starts the bundled Windows pipe component. It
forwards byte streams to the plugin over private named pipes. Hub and other
clients connect directly to the DSH endpoint and use the same wire protocol.

### Package the Windows component

The DSH App Server Windows workflow builds and tests on x64 and Arm64
runners. It assembles a single npm archive with both helper executables. To
prepare the component in a Windows source checkout, run
`cargo build --locked --release -p dsh-app-server-pipe` at the repository
root and copy `target/release/dsh-app-server-pipe.exe` into this package's
`bin/win32-x64/` or `bin/win32-arm64/`, according to the native build
architecture. With both architectures staged, run `npm run pack:release`.
Windows Hub bundles include this same `bin` directory.
