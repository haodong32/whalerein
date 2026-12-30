# DSH native service bindings

The baseline is DSH 0.2.2-rc.1. The installed
`@deepseek-ai/dsh-api-session-controller/lib/types/index.d.ts` and
`lib/index.js` describe the in-process `sessionController` surface. The
controller owns the same operations used by DSH's Web UI. Call the service
directly with the typed request and caller signal. No Web transport, connection
service, RPC carrier, browser credential, or external runtime dependency is
needed. DSH's separate `dsh-sdk-jsonrpc-server` owns SDK-created agents and a
different wire contract.

This document covers only the native DSH adaptation. The wire contract is the
[WhaleRein App Server Protocol
v1](../../../docs/specs/app-server-protocol-v1.md); transport, identity, watch
backpressure, fencing, request dedupe and approval arbitration come from
[`@whalerein/app-server-kit`](../app-server-kit/README.md). Everything below
runs inside the plugin's method handlers.

| App server operation | Verified native signature and adaptation |
| --- | --- |
| Session list | `list({}, signal)` returns `{ items }` in activity order. Apply the page limit and a server cursor to that inventory. Mark every row with `archived` from `workspaceRegistry.archivedSessionIds`; a missing or unreadable registry reports `false` and archived Sessions stay listed. Omit `origin: 'subagent'` and `origin: 'side'` rows from the top-level directory inventory, matching DSH's Session tree; ordinary and `rewind` rows stay listed. Summary rows fall back to the native row's `running` flag when a live state read fails or is unavailable. |
| Create | `create({ sessionId?, cwd?, workspaceId?, agentPreset? })` returns `{ sessionId, agentPreset? }`. Native create may reuse the requested blank session. When available, `workspaceRegistry.get(workspaceId)` and `agentPresets.resolve(agentPreset)` establish explicit missing-placement errors before the mutation starts. The preferred-ID inventory probe is advisory: a failed lookup or its 5-second timeout leaves `disposition: 'accepted'` and never blocks creation. |
| Fork | `fork({ sessionId, atSeq?, allowMigration? })` returns `{ sessionId }`. |
| State | `state({ sessionId }, signal)` returns cursor, active, running, queue, and pendingInput without starting an Agent. DSH 0.3 exposes no `turnId`; `expected_turn` checks read `turn/start` events instead. |
| History | `events({ address: { kind: 'session', sessionId }, throughSeq?, beforeSeq?, maxMessages? }, signal)` returns a page of `{ type: 'event', event }` records in source order plus `{ cursor, hasMore }`; pages advance backwards and the first page's `cursor` is pinned as the cut for older pages. The App Server accepts `through_seq` for a read pinned to the watch cut, reports that cut as the numeric `head_seq`, and returns a separate opaque cursor for the next older page. The plugin folds turns and trims a reverse page to a turn boundary, so a client never discards projected rows or resumes with `before_seq`; older pages continue from the opaque cursor at the same cut. |
| Watch | `follow({ address, maxMessages?, assistantStream: true }, signal)` yields one snapshot with a durable `cursor`, then native event or assistant-stream frames. Each subscription owns its own abort signal. The native runtime does not accept a follow-from-sequence argument. Validate requested resumption against the opening snapshot and signal a gap if it cannot cover that range. |
| Activity watch | `session.watch_activity` / `session.unwatch_activity` registers one connection-level `ctx.on('session/event', ..., { global: true })` listener (lazily attached while subscribed) and forwards top-level `turn/start`, `turn/end` (with authoritative `committed` boolean), `session/interrupted`, and `questions_changed` notifications as `session.activity` without opening per-session `follow` iterators. |
| Send | `prompt({ sessionId, requestId, mode, content }, signal)` validates input, records the caller's request ID on the message, and returns `{ accepted: true }` after admission. The method accepts native text, image and file-receipt content parts. |
| Send content parts | The RFC `staged_file` part is re-staged natively: `ctx.fileUploads.uploadStream({ sessionId, data: createReadStream(path), name, signal })` returns a Session-owned `receiptId`, forwarded as the native `{ type: 'file', receiptId }` part. The RFC `remote_ref` part becomes the documented `@path` mention text (`@"path"` when the path contains whitespace, trailing `/` for a directory) that the model reads with its filesystem tool; it never carries bytes. Advertised as `session.send.staged_file` / `session.send.remote_ref`; an absent native upload store or an invalid Host path is `invalid_params`, never a silent drop. |
| Commands and skills | `ctx.commands.list(agent)` returns the effective host command descriptors (`{ definitionId?, name, description, input? }`); a descriptor with no `input` is `instant`. `ctx.sessionSkillCatalog.list({ sessionId }, signal)` returns the cold-readable, user-invocable skill catalog. Both merge into one `commands.list` result; the method is bound only when at least one registry and `sessionController.resolveAgent` exist. A submitted text-only `/name` line that `ctx.commands.find(agent, name)` resolves is executed with `ctx.commands.execute(agent, line, [], signal)` instead of `prompt`; a native `{ kind: 'error' }` result is a definite `invalid_params`. Skills are not intercepted: `/name` prose is expanded by DSH's own user-invocation gesture during the turn. The catalog is Session-addressed (command layers hang off `agent.ctx`), so an absent `session_id` is `invalid_params`. |
| Cancel | `cancel({ sessionId })` returns `{ accepted: true }` after requesting interruption. |
| Wait | `wait({ sessionId, timeoutMs?, afterSeq?, maxMessages? }, signal)` returns `{ reason, state, output }`. A local client may read `state` independently and cancel only its own wait with its wait signal. |
| Model | `modelController.catalog()` (DSH 0.3+, provided by `@deepseek-ai/dsh-api-settings-controller`, with fallback to legacy `sessionController.modelCatalog()`) returns `{ default, groups, failures }`. `projections({ sessionId }, signal)` exposes `values.modelSelection` with `next` and `lastUsed`. Equal selections do not reveal whether one is pending. `selectModel({ sessionId, provider, model, reasoningEffort? })` returns `{ selected }`. Saving the default is asynchronous. |
| Queue | `state({ sessionId }, signal).queue` is the live inbox and can be null when the Agent is cold. `updateQueue({ sessionId, itemId, action })` validates the pending occurrence before editing, removing, or steering. App Server mutations require a queued or steering item with a native prompt receipt. This keeps system and producer context read-only even when the native UI can edit that inbox. Promotion uses native action `steer`. A steering refusal is uncertain if the original queued item is no longer visible to the App Server. The server derives a version from the inbox because DSH exposes no queue revision or native compare-and-set. |
| Approval | The `approval/request` waterfall takes `(request, next)`. `request` supplies `agent.session`, `toolName`, `callId`, `reason`, and `signal`. Native `approval.request(request)` appends `approval/asked` before calling the waterfall and `approval/decided` afterward. A remote one-time approval returns `allowed-once`. A rejection returns `rejected`. |
| Question | `user-questions/request(request, next)` exposes the open request, with optional `wait: { callId, timed }`. `userQuestions.attachWait(agent, callId, signal)` yields the remaining duration for a timed foreground question. `projections({ sessionId }, signal).values.userQuestions` supplies unresolved continued calls and committed answers. Unscoped `question.list({})` scans only live root Agents and open captures so cold or migration-required Sessions cannot fail the aggregate inventory. `userQuestions.answer(agent, callId, { answers })` returns whether the reply entered the live root inbox. The cancellation RPC applies to an open request. Continued questions remain in the native inbox. |
| Attachment | `attachments.readImage(ref, signal?)` returns a stored reference and `Uint8Array` bytes. `attachments.readFileStream(ref, signal?)` returns an `AsyncIterable<Uint8Array>`. Images use the durable `attachmentId`, media type, byte size, width and height. Files use `attachmentId`, name and byte size. |

## Turn outcome

`turn/end` carries the authoritative turn outcome in `data.reason`. DSH 0.3
`TurnEndReasonMap` values are `completed`, `max-tokens`, `blocked` (pre-step
rejection), `error`, `aborted`, `interrupted` (crash-orphan closer) and `forked`
(fork-boundary closer); plugins may extend the union. A bare legacy
`session/interrupted` event is also a turn boundary but has no completion proof.

`max-tokens` is a committed answer truncated at the output ceiling.
`assistant-stream` `end` frames settle one LLM attempt only: a committed
durable `assistant/message` or `assistant/attempt`, or `abandoned` when the
append failed. A failed attempt can be retried inside the same turn, so the
adapter keeps `turn/end` authoritative: `completed` and `max-tokens` end
committed, while `blocked`, `forked`, `error`, `aborted`, `interrupted`,
unknown/absent reasons end non-committed. See
[DSH adapter turn outcomes](../../../docs/architecture/dsh-plugin.md#turn-outcomes).

## Error mapping

DSH 0.3 reports definite request rejections with native codes. The App Server
maps them to protocol codes so callers do not mistake a definite refusal for
an uncertain native outcome:

- Creation placement and preset lookup errors that can also occur while
  mounting the preset after the Session header is written stay `unavailable`;
  only the pre-call preflight proves them before the write.
  `agent-preset/no-default`, `agent-preset/conflict`, `session/conflict` and
  `session/agent-busy` are definite for creation.
- Outside creation, `agent-preset/not-found`, `invalid`, `no-default` and
  `conflict` map to `invalid_params`, while `agent-preset/locked` maps to
  `guard_mismatch`.
- `session/conflict`, `session/agent-busy`, `session/writer-held`,
  `session/steer-unavailable` and `session/fork-unavailable` map to
  `guard_mismatch`; `session/migration-required` maps to `already_resolved`;
  `session/not-found`, `session/queue-item-not-found` and
  `subagent/not-found` map to `not_found`; `session/model-unavailable`,
  `session/attachment-invalid`, `session/invalid-time-zone` and
  `session/title-invalid` map to `invalid_params`; `subagent/unauthorized`
  maps to `unauthorized`.
- `gateway/internal`, `gateway/cancelled`, `session/workspace-attach-failed`,
  read-only availability failures and nested create/setup errors remain
  `unavailable` because they do not prove that a mutation did not happen or
  that a read can recover.

The declarations and runtime bodies in `@deepseek-ai/dsh-user-questions`,
`@deepseek-ai/dsh-user-approval`, and `@deepseek-ai/dsh-attachment` provide
the matching event, service and reference definitions. Capability detection
uses the services bound to the current Cordis context.

An isolated Web profile on macOS with DSH 0.2.2-rc.1 (on its Node 26.13.1
runtime) exposed
all of these service entry points. The native smoke probe exercised session
inventory, creation, state, history, watch, wait, model catalog and selection
read, queue read, and both answering and dismissing a live question. Forking
a blank session was rejected by DSH because it had no completed turn. The
service tests cover successful fork mapping and deterministic mutation and
arbitration cases.
