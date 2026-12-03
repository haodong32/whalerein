# DSH app server

A DSH plugin exposing one local NDJSON JSON-RPC 2.0 connection per client.
It requires DSH 0.2.2-rc.1 or later and Node.js 26 LTS.

Install the package in a DSH profile using the profile's plugin manager and
start that profile. On macOS, discover sockets in `~/.dsh-as/`. On Linux,
use `$XDG_RUNTIME_DIR/dsh-as/` or `~/.cache/dsh-as/` when
`XDG_RUNTIME_DIR` is unset. `DSH_APP_SERVER_RUN_DIR` can override the runtime
directory. The directory must be owned by the running user with mode
`0700`; each socket has mode `0600`. A profile always keeps the same
`profile_id`, while restarting creates a new `incarnation_id` and socket.

Send `initialize` with `protocol_version: 1` and a `client` object containing
`name` and `version`. The response lists the callable methods and supported
features. Mutating methods accept `expected_incarnation_id` from the
handshake. Use `session.watch` to receive `session.event` notifications and
refresh from the source after `session.gap`. An approval can be settled by
the local UI or any connected, initialized client with its current guard and
version. See [native service bindings](NATIVE-SERVICES.md) for native behavior.

An explicit plugin setting of `listen: tcp://127.0.0.1:<port>` uses
loopback TCP. Obtain the bearer token from the owner-readable `.token` file
in the runtime directory and supply it as `auth_token` during initialization.

The implementation currently opens listeners on macOS and Linux. Windows
support requires a transport that can atomically create a Named Pipe with an
owner-only DACL.
