# WhaleRein Conversation Glossary

Terms for WhaleRein's Harness-neutral conversation and Hub identity contracts
(currently implemented for DSH, Codex and OpenCode).

## Language

**Harness**:
The agent execution environment that owns conversation history and actions, such
as DSH, Codex or OpenCode.
_Avoid_: model provider

**Hub**:
The native local tray application (`host/desktop` + `host/hub`) that shares multiple
local Agents under one Host identity and exposes the local-only owner view.
_Avoid_: relay, account server

**App Server**:
A product-owned local endpoint that implements WhaleRein App Server Protocol v1:
it normalizes the product's native events into committed history and live
records and serves them over one owner-only NDJSON JSON-RPC connection per
client.
_Avoid_: adapter, backend

**Authority**:
One Cloud account/workspace or Standalone installation (`AuthorityId`). Grants,
Agents, aliases, journals and presence are strictly isolated by Authority.
_Avoid_: host id

**Agent**:
One logical, authority-scoped product profile (`agent_id`, mapped from a durable
profile-shared `agent_key`) persisted in the Host `agents` table.
_Avoid_: process, instance id

**Incarnation**:
One live runtime process backing an Agent (`incarnation_id`). Ephemeral;
restarts replace it in place, while two live incarnations for one Agent trigger
`conflict`.
_Avoid_: Agent identity

**Source**:
A configured Harness instance that owns a conversation and decides its history
and actions.
_Avoid_: provider (which may mean the model provider), backend

**Product**:
One agent implementation that a plugin serves (for example DSH or OpenCode),
identified by a stable key and display name plus a `ProductSpec` of runtime,
projection and installation configuration.
_Avoid_: connector, source

**Connector**:
The installed WhaleRein integration (such as `@whalerein/dsh-app-server`,
`@whalerein/opencode-app-server` or a Host adapter) that bridges a Harness to a
Host.
_Avoid_: machine, agent engine

**Host**:
The authenticated WhaleRein endpoint (a Hub or direct Connector) that owns
grants, Agents, sessions and end-to-end Noise channels.
_Avoid_: physical computer

**Session**:
A Source-owned conversation with a stable identity within its Host.
_Avoid_: connection, channel, generation

**History View**:
The particular conversation history currently selected by the Source, including
its selected branch when the Source supports branching.
_Avoid_: complete native audit log, model context

**Message**:
An authoritative conversation item belonging to a History View.
_Avoid_: token, packet, generation attempt

**Attempt**:
One attempt to produce an assistant response; an interrupted or retried Attempt
need not produce a committed Message.
_Avoid_: reply, turn (whose meaning differs between Sources)

**Preview**:
Provisional output from an Attempt that can be corrected by an authoritative
Message and can disappear without changing committed conversation history.
_Avoid_: partially committed Message

**Run**:
A Source-level period of work that may include multiple Attempts, tools, retries
and queued follow-up work.
_Avoid_: Message, accepted command

**History Cursor**:
A Source-issued position in a particular History View from which synchronization
can continue.
_Avoid_: displayed event count, preview sequence

**History Cut**:
A fixed point and History View against which all pages of one synchronization
operation are read.
_Avoid_: whichever history is latest on each page

**Approval**:
A pending decision that the Source actually requires before allowing an action.
_Avoid_: generic UI confirmation, acknowledgement of an already executed action
