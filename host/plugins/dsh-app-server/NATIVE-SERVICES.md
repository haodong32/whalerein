# DSH native service bindings

The baseline is DSH 0.2.2-rc.1. The installed
`@deepseek-ai/dsh-api-session-controller/lib/types/index.d.ts` and
`lib/index.js` describe the in-process `sessionController` surface. The
controller owns the same operations used by DSH's Web UI. Call the service
directly with the typed request and caller signal. No Web transport, connection
service, RPC carrier, browser credential, or external runtime dependency is
needed. DSH's separate `dsh-sdk-jsonrpc-server` owns SDK-created agents and a
different wire contract.

| App server operation | Verified native signature and adaptation |
| --- | --- |
| Session list | `list({}, signal)` returns `{ items }` in activity order. Apply the page limit and a server cursor to that inventory. |
| Create | `create({ sessionId?, cwd?, workspaceId?, agentPreset? })` returns `{ sessionId, agentPreset? }`. Native create may reuse the requested blank session. When available, `workspaceRegistry.get(workspaceId)` and `agentPresets.resolve(agentPreset)` establish explicit missing-placement errors before the mutation starts. |
| Fork | `fork({ sessionId, atSeq?, allowMigration? })` returns `{ sessionId }`. |
| State | `state({ sessionId }, signal)` returns cursor, active, running, queue, and pendingInput without starting an Agent. |
| History | `events({ address: { kind: 'session', sessionId }, throughSeq?, beforeSeq?, maxMessages? }, signal)` returns a chronological page of `{ type: 'event', event }` records and `{ cursor, hasMore }`. Pin the first page's `cursor` as the cut for earlier pages. The App Server accepts `through_seq` for a read pinned to the watch cut, reports that cut as `head_seq`, and uses a separate opaque cursor for the next older page. An adapter that discards extra projected rows can resume with an exclusive `before_seq` at the same `through_seq`, without advancing past the discarded rows. |
| Watch | `follow({ address, maxMessages?, assistantStream: true }, signal)` yields one snapshot with a durable `cursor`, then native event or assistant-stream frames. Each subscription owns its own abort signal. The native runtime does not accept a follow-from-sequence argument. Validate requested resumption against the opening snapshot and signal a gap if it cannot cover that range. |
| Send | `prompt({ sessionId, requestId, mode, content }, signal)` validates input, records the caller's request ID on the message, and returns `{ accepted: true }` after admission. The method accepts native text and image content parts. |
| Cancel | `cancel({ sessionId })` returns `{ accepted: true }` after requesting interruption. |
| Wait | `wait({ sessionId, timeoutMs?, afterSeq?, maxMessages? }, signal)` returns `{ reason, state, output }`. A local client may read `state` independently and cancel only its own wait with its wait signal. |
| Model | `modelController.catalog()` (DSH 0.3+, provided by `@deepseek-ai/dsh-api-settings-controller`, with fallback to legacy `sessionController.modelCatalog()`) returns `{ default, groups, failures }`. `projections({ sessionId }, signal)` exposes `values.modelSelection` with `next` and `lastUsed`. Equal selections do not reveal whether one is pending. `selectModel({ sessionId, provider, model, reasoningEffort? })` returns `{ selected }`. Saving the default is asynchronous. |
| Queue | `state({ sessionId }, signal).queue` is the live inbox and can be null when the Agent is cold. `updateQueue({ sessionId, itemId, action })` validates the pending occurrence before editing, removing, or steering. App Server mutations require a queued or steering item with a native prompt receipt. This keeps system and producer context read-only even when the native UI can edit that inbox. Promotion uses native action `steer`. A steering refusal is uncertain if the original queued item is no longer visible to the App Server. The server derives a version from the inbox because DSH exposes no queue revision or native compare-and-set. |
| Approval | The `approval/request` waterfall takes `(request, next)`. `request` supplies `agent.session`, `toolName`, `callId`, `reason`, and `signal`. Native `approval.request(request)` appends `approval/asked` before calling the waterfall and `approval/decided` afterward. A remote one-time approval returns `allowed-once`. A rejection returns `rejected`. |
| Question | `user-questions/request(request, next)` exposes the open request, with optional `wait: { callId, timed }`. `userQuestions.attachWait(agent, callId, signal)` yields the remaining duration for a timed foreground question. `projections({ sessionId }, signal).values.userQuestions` supplies unresolved continued calls and committed answers. `userQuestions.answer(agent, callId, { answers })` returns whether the reply entered the live root inbox. The cancellation RPC applies to an open request. Continued questions remain in the native inbox. |
| Attachment | `attachments.readImage(ref, signal?)` returns a stored reference and `Uint8Array` bytes. `attachments.readFileStream(ref, signal?)` returns an `AsyncIterable<Uint8Array>`. Images use the durable `attachmentId`, media type, byte size, width and height. Files use `attachmentId`, name and byte size. |

The declarations and runtime bodies in `@deepseek-ai/dsh-user-questions`,
`@deepseek-ai/dsh-user-approval`, and `@deepseek-ai/dsh-attachment` provide
the matching event, service and reference definitions. Capability detection
uses the services bound to the current Cordis context.

An isolated Web profile on macOS with DSH 0.2.2-rc.1 and Node 26.13.1 exposed
all of these service entry points. The native smoke probe exercised session
inventory, creation, state, history, watch, wait, model catalog and selection
read, queue read, and both answering and dismissing a live question. Forking
a blank session was rejected by DSH because it had no completed turn. The
service tests cover successful fork mapping and deterministic mutation and
arbitration cases.
