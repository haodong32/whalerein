import { randomUUID } from 'node:crypto'
import { createReadStream } from 'node:fs'
import { stat } from 'node:fs/promises'
import { basename, isAbsolute } from 'node:path'

import { ERROR, rpcError } from './constants.js'
import { createActivityWatches } from './activity-watches.js'
import { createCommandCatalog } from './commands.js'
import {
  HISTORY_LIMITS, HistoryCursorError, HistoryTooLargeError, aggregateTurns, buildHistoryPage, byteBudgetFor,
  encodeProjectedCursor, estimatedMessageBytes, parseProjectedCursor, startsOnTurnBoundary,
  unresolvedRetryTurns,
} from './history.js'
import { observeLifecycle } from './lifecycle.js'
import { createProjection, observeEvent, replyEvidence, replySubmissionMatches } from './projector.js'
import { createQuestions } from './questions.js'
import { isTopLevelOrigin } from './session-origin.js'
import { createSessionWatches } from './session-watches.js'
import {
  PAGE_BUDGET, addressOf, callSignal, cursorFor, fingerprint, isFingerprint, nativeError,
  normalizeSelection, optionalNumber, readCursor, requiredString, sessionIdOf,
} from './session-values.js'

const MAX_PAGE = 500
const MODEL_EFFECT = 'session_and_source_default_attempt'
const PROBE_TIMEOUT_MS = 5_000
// Native history windows for the projected (RFC v1) page path. A reverse page
// must start on a turn boundary so the older page cannot re-project half of a
// turn under a different message id; the chase bounds keep a pathological turn
// from growing memory without bound.
const {
  RETRY_SEED_PAGE_LIMIT, RAW_BATCH_LIMIT, MAX_RAW_BATCHES, MAX_TURN_BATCHES, MAX_TURN_CHASE_BYTES,
} = HISTORY_LIMITS
// Reply correlation pages back until the exact submission is found. The bound
// is a fail-closed safety valve against unbounded/looping native readers; if
// it is exhausted without observing the submission the answer is `uncertain`,
// never `pending`.
const MAX_REPLY_PAGES = 512
const MAX_REPLY_PAGE_SIZE = 200
const MAX_REQUEST_ID_BYTES = 128
// Forward paging is assembled from projected messages. A continuation that
// stops inside a multi-message event (several notices projected at one native
// seq) uses this opaque source-owned form: `<head>:<seq>:<already-emitted>`.
const FORWARD_CURSOR_PREFIX = 'dsh-forward:'
const FORWARD_INITIAL_EVENTS = 32
const FORWARD_MAX_BATCHES = 1024
const MAX_FORWARD_EVENTS = 200_000

function pageLimit(params) {
  return optionalNumber(params.limit, 'limit', { min: 1, max: MAX_PAGE }) ?? 100
}

/**
 * Decode an opaque forward continuation that resumes inside one native event.
 * Plain `seq:<n>` continuations never use this form. Returns null for any
 * malformed or out-of-range cursor.
 */
function parseForwardCursor(cursor) {
  const match = /^dsh-forward:(\d+):(\d+):(\d+)$/.exec(cursor)
  if (match === null) return null
  const head = Number(match[1])
  const after = Number(match[2])
  const skip = Number(match[3])
  if (!Number.isSafeInteger(head) || !Number.isSafeInteger(after) || !Number.isSafeInteger(skip)) return null
  if (after > head || skip < 1) return null
  return { head, after, skip }
}

function optionalService(ctx, name) {
  // DSH 0.2.2 rejects uninjected property access for newer optional services
  // (for example modelController) instead of returning undefined. Treat a
  // missing or inaccessible optional service as absent so version-compatible
  // fallbacks and capability discovery still run.
  try {
    const value = ctx.get?.(name)
    if (value !== undefined) return value
  } catch {
    // Fall through to the direct property for plain test/embedded contexts.
  }
  try {
    return ctx[name]
  } catch {
    return undefined
  }
}

function contentParts(value, attachments = [], { textOnly = false } = {}) {
  const parts = typeof value === 'string' ? [{ type: 'text', text: value }] : value
  if (!Array.isArray(parts) || !Array.isArray(attachments)) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content')
  }
  const content = [...parts, ...attachments]
  for (const part of content) {
    if (part?.type === 'text' && typeof part.text === 'string') continue
    if (!textOnly && part?.type === 'image' && typeof part.data === 'string' &&
        typeof part.mediaType === 'string' && (part.name === undefined || typeof part.name === 'string')) continue
    if (!textOnly && part?.type === 'file' && typeof part.receiptId === 'string') continue
    if (!textOnly && part?.type === 'staged_file' && typeof part.path === 'string' &&
        typeof part.mediaType === 'string' && typeof part.name === 'string') continue
    if (!textOnly && part?.type === 'remote_ref' && typeof part.path === 'string' &&
        (part.kind === 'file' || part.kind === 'directory')) continue
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content part')
  }
  if (!content.some(part => part.type !== 'text' || part.text.trim())) {
    throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
  }
  return content
}

/**
 * Render one Host path as DSH's documented `@path` mention text. A completed
 * selection quotes a path containing whitespace and keeps a directory's
 * trailing slash; the model reads the referenced path with its filesystem tool.
 */
function remoteRefText(reference) {
  if (!isAbsolute(reference.path)) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid remote reference path')
  }
  const display = reference.kind === 'directory' ? `${reference.path}/` : reference.path
  // The mention grammar cannot represent control characters or quotes.
  if (/[\u0000-\u001f\u007f-\u009f"]/u.test(display)) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid remote reference path')
  }
  return /\s/u.test(display) ? `@"${display}"` : `@${display}`
}

/**
 * Turn wire content parts into native DSH prompt content.
 *
 * Text, image and receipt parts pass through. The additive Host parts are
 * forwarded through a native shape instead of being dropped:
 * - `remote_ref` files are re-staged into DSH's own upload store so DSH Web
 *   and mobile clients render them as native file attachment cards; directories
 *   (or deployments without `fileUploads`) fall back to `@path` mention text.
 * - `staged_file` bytes are re-staged into DSH's own upload store and forwarded
 *   as its durable file receipt.
 */
async function nativePromptContent(content, { sessionId, fileUploads, signal }) {
  const native = []
  for (const part of content) {
    if (part.type === 'remote_ref') {
      const mention = remoteRefText(part)
      if (part.kind !== 'directory' && typeof fileUploads?.uploadStream === 'function') {
        const info = await stat(part.path).catch(() => null)
        if (info !== null && info.isFile()) {
          const upload = await fileUploads.uploadStream({
            sessionId,
            data: createReadStream(part.path),
            name: basename(part.path),
            signal,
          })
          native.push({ type: 'file', receiptId: upload.receiptId })
          continue
        }
      }
      native.push({ type: 'text', text: mention })
      continue
    }
    if (part.type === 'staged_file') {
      if (!isAbsolute(part.path)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid staged file path')
      }
      if (typeof fileUploads?.uploadStream !== 'function') {
        throw rpcError(ERROR.INVALID_PARAMS, 'staged_file content parts are not supported')
      }
      const info = await stat(part.path).catch(() => null)
      if (info === null || !info.isFile()) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid staged file path')
      }
      const name = part.name === '' ? basename(part.path) : part.name
      const upload = await fileUploads.uploadStream({
        sessionId,
        data: createReadStream(part.path),
        name,
        signal,
      })
      native.push({ type: 'file', receiptId: upload.receiptId })
      continue
    }
    native.push(part)
  }
  return native
}

function boundedItems(items, { fromEnd = false, tooLargeCode = ERROR.LIMIT_EXCEEDED } = {}) {
  let bytes = 0
  let index = 0
  while (index < items.length) {
    const item = items[fromEnd ? items.length - 1 - index : index]
    bytes += Buffer.byteLength(JSON.stringify(item)) + 1
    if (bytes > PAGE_BUDGET) break
    index += 1
  }
  if (index === 0 && items.length > 0) {
    throw rpcError(tooLargeCode, 'one page item exceeds the frame limit')
  }
  return fromEnd ? items.slice(items.length - index) : items.slice(0, index)
}

function archivedSessionIds(ctx) {
  try {
    const ids = ctx.get?.('workspaceRegistry')?.archivedSessionIds
    if (ids instanceof Set) return new Set([...ids].map(String))
    return new Set(Array.isArray(ids) ? ids.map(String) : [])
  } catch {
    // A missing or unreadable registry reports no archived Sessions.
    return new Set()
  }
}

function sessionSummary(row, state, archived = false, needsConfirmation = false) {
  // Clients building the session directory need the title plus lightweight live
  // status. The normalized RFC v1 summary is the only shape on the wire.
  return {
    session_id: String(row.sessionId),
    title: typeof row.projections?.values?.title === 'string' ? row.projections.values.title : '',
    ...(typeof row.cwd === 'string' ? { cwd: row.cwd } : {}),
    updated_at_unix_ms: Number.isSafeInteger(row.updatedAt) ? row.updatedAt : 0,
    // A failed or unavailable state read must not hide a running native row.
    running: Boolean(state?.running ?? row.running),
    queued_prompts: Array.isArray(state?.queue) ? state.queue.length : 0,
    archived: Boolean(archived),
    needs_confirmation: Boolean(needsConfirmation),
  }
}

function pendingConfirmation(state) {
  return Array.isArray(state?.pendingInput) &&
    state.pendingInput.some(kind => kind === 'question' || kind === 'approval')
}

function directoryRows(items) {
  // DSH surfaces subagent children through their parent's catalog and side
  // conversations through the source Session; neither is a top-level row.
  return items.filter(row => isTopLevelOrigin(row.origin))
}

function waitInputKinds(native) {
  const kinds = []
  const push = kind => {
    if (!kinds.includes(kind)) kinds.push(kind)
  }
  for (const input of native?.pendingInput ?? []) {
    push(input === 'approval' ? 'approval' : input === 'question' ? 'question' : 'other')
  }
  return kinds
}

function historyLimit(params) {
  return Math.min(Math.max(pageLimit(params), 1), MAX_PAGE)
}

function readNativePage(page) {
  return {
    events: page.records.map(record => record.event),
    hasMore: page.hasMore === true,
    cursor: page.cursor,
  }
}

/**
 * Read the native events in `(afterSeq, until]` in ascending order. Native
 * history only pages backwards, so this walks older batches until the lower
 * bound is reached and returns them chronologically.
 */
async function readForwardWindow(controller, address, { afterSeq, until, signal }) {
  if (until <= afterSeq) return []
  const chunks = []
  // A dense sequence range holds at most `until - afterSeq` events; never ask
  // the native reader for more than that, so tail reads stay small.
  const want = Math.min(RAW_BATCH_LIMIT, until - afterSeq)
  let beforeSeq
  for (let batches = 0; batches < FORWARD_MAX_BATCHES; batches += 1) {
    const page = readNativePage(await controller.events({
      address, throughSeq: until, beforeSeq, maxMessages: want,
    }, signal))
    const inRange = page.events.filter(event => event.seq > afterSeq)
    chunks.push(inRange)
    if (page.events.length < want || !page.hasMore || page.events.length === 0) break
    const oldest = page.events[0]?.seq
    if (!Number.isSafeInteger(oldest) || oldest <= afterSeq) break
    // The requested count already spans every sequence position in range, or
    // reached the first position after the lower bound.
    if (want === until - afterSeq || oldest <= afterSeq + 1) break
    beforeSeq = oldest
  }
  chunks.reverse()
  return chunks.flat()
}

/**
 * Replay retry-lifecycle events from older native pages so a paged read emits
 * the same cancellation notices a live watcher observed. Only retry state is
 * advanced; no messages are produced from the older pages themselves.
 */
async function seedProjection(controller, sessionId, { events, reverse, hasMore, headSeq, afterSeq }, signal) {
  const projection = createProjection()
  const needed = unresolvedRetryTurns(events)
  if (needed.size === 0 || events.length === 0) return projection
  const firstSeq = events[0].seq
  let beforeSeq
  if (reverse) {
    if (!hasMore) return projection
    beforeSeq = firstSeq
  } else {
    if (afterSeq === undefined || afterSeq < 0 || firstSeq <= 0) return projection
    beforeSeq = firstSeq
  }
  let oldestSeen = firstSeq
  const collected = []
  while (needed.size > 0) {
    const page = readNativePage(await controller.events({
      address: addressOf(sessionId), throughSeq: headSeq, beforeSeq, maxMessages: RETRY_SEED_PAGE_LIMIT,
    }, signal))
    let advanced = false
    for (let index = page.events.length - 1; index >= 0; index -= 1) {
      const event = page.events[index]
      if (!Number.isSafeInteger(event?.seq) || event.seq >= oldestSeen) continue
      advanced = true
      collected.push(event)
      if (event.type === 'turn/end' || event.type === 'turn/start') {
        needed.delete(event.data?.turn ?? null)
      }
      if (needed.size === 0) break
    }
    if (needed.size === 0 || !page.hasMore) break
    const pageOldest = page.events[0]?.seq
    if (!advanced || !Number.isSafeInteger(pageOldest) || pageOldest >= oldestSeen) break
    oldestSeen = pageOldest
    beforeSeq = pageOldest
  }
  for (let index = collected.length - 1; index >= 0; index -= 1) {
    observeEvent(projection, collected[index])
  }
  return projection
}

export function createSessions(ctx, {
  pendingQueueEnabled = true, previewTrace, preferredProbeTimeoutMs = PROBE_TIMEOUT_MS,
  hasPendingApproval = () => false, workspaceImages = null, maxReplyPages = MAX_REPLY_PAGES,
} = {}) {
  const controller = ctx.get?.('sessionController') ?? ctx.sessionController
  const modelController = optionalService(ctx, 'modelController')
  const rawReadModelCatalog = typeof modelController?.catalog === 'function'
    ? () => modelController.catalog()
    : typeof controller?.modelCatalog === 'function'
      ? () => controller.modelCatalog()
      : null
  // Coalesce concurrent catalog reads (e.g. parallel model.list + model.read
  // when opening the options sheet) without caching across calls.
  let inFlightCatalog = null
  const readModelCatalog = rawReadModelCatalog
    ? () => {
      if (!inFlightCatalog) {
        inFlightCatalog = Promise.resolve()
          .then(rawReadModelCatalog)
          .finally(() => { inFlightCatalog = null })
      }
      return inFlightCatalog
    }
    : null
  const methods = {}
  const lifecycle = observeLifecycle(ctx)
  const waits = new WeakMap()
  const queueOperations = new Map()
  const sessionCwds = new Map()
  const commands = createCommandCatalog(ctx, controller)

  function rememberSessionCwd(sessionId, cwd) {
    if (typeof sessionId === 'string' && sessionId && typeof cwd === 'string' && cwd) {
      if (sessionCwds.has(sessionId)) sessionCwds.delete(sessionId)
      sessionCwds.set(sessionId, cwd)
      while (sessionCwds.size > 512) {
        const oldest = sessionCwds.keys().next().value
        if (oldest === undefined) break
        sessionCwds.delete(oldest)
      }
    }
  }

  async function resolveSessionWorkspace(sessionId, signal) {
    const cached = sessionCwds.get(sessionId)
    if (cached) return cached
    try {
      const workspaces = optionalService(ctx, 'workspaceRegistry')?.list?.()
      if (Array.isArray(workspaces)) {
        const match = workspaces.find(ws => Array.isArray(ws?.sessionIds) && ws.sessionIds.includes(sessionId))
        const root = typeof match?.cwd === 'string' ? match.cwd : typeof match?.path === 'string' ? match.path : null
        if (root) {
          rememberSessionCwd(sessionId, root)
          return root
        }
      }
      if (typeof controller?.list === 'function') {
        const listed = await controller.list({}, signal)
        const rows = Array.isArray(listed?.items) ? listed.items : []
        for (const row of rows) rememberSessionCwd(String(row?.sessionId ?? ''), row?.cwd)
        const found = sessionCwds.get(sessionId)
        if (found) return found
      }
    } catch {
      // Best-effort workspace lookup; never fail history or watch reads.
    }
    return null
  }

  // Method presence also determines the advertised capabilities. Bind native
  // operations only when all of their dependencies are available in this profile.
  function bind(name, requirements, run) {
    if (!pendingQueueEnabled && name.startsWith('queue.')) return
    if (!requirements.every(method => typeof controller?.[method] === 'function')) return
    methods[name] = async (params, client) => {
      try {
        client.signal.throwIfAborted()
        return await run(params, client)
      } catch (error) {
        throw nativeError(error, name)
      }
    }
  }

  const nativeState = (sessionId, signal) => controller.state({ sessionId }, signal)
  const nativeList = signal => controller.list({}, signal)

  bind('session.list', ['list'], async (params, client) => {
    const limit = pageLimit(params)
    const { items } = await nativeList(client.signal)
    const visible = directoryRows(items)
    const archived = archivedSessionIds(ctx)
    const inventory = fingerprint(visible.map(row => row.sessionId))
    let offset = 0
    if (params.cursor !== undefined) {
      const [kind, expected, start] = readCursor(params.cursor, 3)
      // List cursors are opaque and server-issued. Validate their complete
      // shape before comparing the inventory so a malformed cursor is reported
      // as invalid input rather than as a stale target to refresh.
      if (kind !== 'list' || !isFingerprint(expected) || !Number.isSafeInteger(start) || start < 0) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid list cursor')
      }
      // A structurally valid cursor from an older inventory is a stale target
      // even when the inventory shrank past its position: report the change so
      // the caller restarts pagination instead of treating it as a bad cursor.
      if (inventory !== expected) throw rpcError(ERROR.GUARD_MISMATCH, 'session inventory changed')
      if (start >= visible.length) throw rpcError(ERROR.INVALID_PARAMS, 'invalid list cursor')
      offset = start
    }
    const window = visible.slice(offset, offset + limit)
    const agents = optionalService(ctx, 'agents')
    const canCheckLiveAgent = typeof agents?.get === 'function'
    const states = typeof controller.state === 'function'
      ? await Promise.all(window.map(row => {
        // Cold historical sessions with no in-memory agent instance cannot hold
        // live running turns, queued prompts, or in-flight pendingInput. Skip
        // per-session state RPCs on summary_only directory crawls so large
        // profiles paginate in O(active) instead of O(total_sessions).
        if (
          params.summary_only === true &&
          canCheckLiveAgent &&
          !row.running &&
          !hasPendingApproval(row.sessionId) &&
          !agents.get(row.sessionId)
        ) {
          return null
        }
        return nativeState(row.sessionId, client.signal).catch(() => null)
      }))
      : window.map(() => null)
    const confirmations = await Promise.all(window.map(async (row, index) => {
      if (hasPendingApproval(row.sessionId) || pendingConfirmation(states[index])) return true
      // DSH 0.3 state.pendingInput reports only in-flight remote requests. A
      // durable continued question (for example after a timed question expired
      // or the App Server restarted) still requires user confirmation, so ask
      // the normalized question inventory as well.
      return questions.hasPendingConfirmation(row.sessionId, client.signal)
    }))
    const projected = window.map((row, index) =>
      sessionSummary(row, states[index], archived.has(String(row.sessionId)), confirmations[index]))
    const page = boundedItems(projected)
    const next = offset + page.length
    return {
      items: page,
      ...(next < visible.length ? { next_cursor: cursorFor(['list', inventory, next]) } : {}),
      complete: true,
    }
  })

  bind('session.create', ['create'], async (params, client) => {
    const request = {}
    for (const [wire, name] of [
      ['cwd', 'cwd'], ['workspace_id', 'workspaceId'], ['preset', 'agentPreset'],
      ['preferred_session_id', 'sessionId'],
    ]) {
      if (params[wire] !== undefined) request[name] = requiredString(params[wire], wire)
    }
    if (request.cwd !== undefined && request.workspaceId !== undefined) {
      throw rpcError(ERROR.INVALID_PARAMS, 'cwd and workspace_id are mutually exclusive')
    }
    // Classify missing placement before calling create. The same native
    // errors can occur inside attachment or preset setup after a write.
    let workspace
    if (request.workspaceId !== undefined) {
      const workspaces = optionalService(ctx, 'workspaceRegistry')
      workspace = workspaces?.get?.(request.workspaceId)
      if (typeof workspaces?.get === 'function' && !workspace) {
        throw rpcError(ERROR.CREATE_WORKSPACE_NOT_FOUND, 'requested workspace not found')
      }
    }
    if (request.agentPreset !== undefined) {
      const presets = optionalService(ctx, 'agentPresets')
      if (typeof presets?.resolve === 'function') {
        try {
          await presets.resolve(request.agentPreset)
        } catch (error) {
          if (error?.code === 'agent-preset/not-found') {
            throw rpcError(ERROR.CREATE_PRESET_NOT_FOUND, 'requested agent preset not found')
          }
          throw error
        }
      }
    }
    // The controller only returns the chosen identity. Probe the inventory for
    // a preferred ID if visible so creation and reuse are distinguishable. The
    // probe is advisory: a slow or failing inventory never blocks creation.
    const prior = request.sessionId && typeof controller.list === 'function'
      ? await nativeList(AbortSignal.any([client.signal, AbortSignal.timeout(preferredProbeTimeoutMs)]))
        .then(result => result.items.some(row => row.sessionId === request.sessionId))
        .catch(() => null)
      : null
    client.signal.throwIfAborted()
    return lifecycle.run(workspace, async () => {
      const result = await controller.create(request)
      return {
        session_id: result.sessionId,
        disposition: result.sessionId === request.sessionId
          ? prior === null ? 'accepted' : prior ? 'reused' : 'created'
          : 'created',
      }
    }, sessionId => ({ session_id: sessionId, disposition: 'created' }))
  })

  bind('session.fork', ['fork'], async params => {
    const sessionId = sessionIdOf(params)
    const atSeq = optionalNumber(params.at_seq, 'at_seq')
    let workspace
    try {
      workspace = optionalService(ctx, 'workspaceRegistry')?.list?.()
        .find(row => row.sessionIds.includes(sessionId))
    } catch {
      // Workspace attachment is best-effort; an unreadable registry cannot
      // prove the fork placement invalid or block the native fork.
    }
    return lifecycle.run(workspace, async () => {
      const value = await controller.fork({ sessionId, atSeq })
      return { session_id: value.sessionId, parent_session_id: sessionId }
    }, child => ({ session_id: child, parent_session_id: sessionId }))
  })

  bind('session.state', ['state'], async (params, client) => {
    const state = await nativeState(sessionIdOf(params), client.signal)
    return { state: normalizeState(state) }
  })

  function normalizeState(state) {
    const running = state?.running === true
    const active = state?.active === true
    const turnId = state?.turnId ?? state?.turn_id
    return {
      running,
      active,
      ...(typeof turnId === 'string' && turnId ? { turn_id: turnId } : {}),
      phase: running ? 'running' : active ? 'idle' : 'inactive',
    }
  }

  async function pendingInputKinds(sessionId, state, signal) {
    const kinds = waitInputKinds(state)
    // The App Server can own a pending approval or an open question without the
    // native local wait state reporting it. A durable `continued` question is
    // still answerable while its agent is idle, so the broker checks must not
    // depend on `running`; each check is best-effort and cannot fail the wait or
    // mutation it describes.
    try {
      if (await hasPendingApproval(sessionId) && !kinds.includes('approval')) kinds.push('approval')
    } catch {
      // A pending-input read must not fail the mutation it describes.
    }
    try {
      if (await questions.hasPendingConfirmation(sessionId, signal) && !kinds.includes('question')) {
        kinds.push('question')
      }
    } catch {
      // A pending-input read must not fail the mutation it describes.
    }
    return kinds
  }

  bind('session.wait_state', ['state'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const state = await nativeState(sessionId, client.signal)
    return {
      state: {
        active: state?.active === true,
        running: state?.running === true,
        queue_available: Array.isArray(state?.queue),
        pending_input: await pendingInputKinds(sessionId, state, client.signal),
      },
    }
  })

  async function sessionHistory(params, client) {
    const sessionId = sessionIdOf(params)
    const limit = historyLimit(params)
    // The plugin always implements projected windows; they are part of RFC v1.
    const projectionWindows = true
    const maxBytes = optionalNumber(params.max_bytes, 'max_bytes', { min: 0 }) ?? 0
    const address = addressOf(sessionId)
    let cut = optionalNumber(params.through_seq, 'history cut', { min: -1 })
    let beforeSeq = optionalNumber(params.before_seq, 'before_seq')
    let afterSeq = optionalNumber(params.after_seq, 'after_seq', { min: -1 })
    let projected = null
    let legacy = null
    let forward = null
    const cursor = params.cursor
    if (cursor !== undefined) {
      if (typeof cursor !== 'string' || cursor.length === 0 || Buffer.byteLength(cursor) > 1024) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
      }
      if (cursor === 'history-start') {
        afterSeq = -1
      } else if (cursor === 'history-end') {
        // Read the newest page: no positional bound.
      } else if (/^seq:-?\d+$/.test(cursor)) {
        const position = Number(cursor.slice(4))
        if (!Number.isSafeInteger(position) || position < -1) {
          throw rpcError(ERROR.INVALID_PARAMS, 'invalid history position')
        }
        afterSeq = position
      } else if (cursor.startsWith(FORWARD_CURSOR_PREFIX)) {
        forward = parseForwardCursor(cursor)
        if (forward === null) throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
        afterSeq = forward.after
      } else {
        try {
          projected = parseProjectedCursor(cursor)
        } catch {
          throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
        }
        if (projected === null) {
          // Legacy plugin-issued continuation (`cursorFor(['history', ...])`).
          try {
            const [kind, owner, through, before] = readCursor(cursor, 4)
            if (kind === 'history' && owner === sessionId) {
              legacy = { through, before }
            }
          } catch {
            // Malformed cursor; the generic invalid-cursor error follows.
          }
          if (!legacy) throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
        }
      }
    }

    if (afterSeq !== undefined) {
      if (params.before_seq !== undefined || projected || legacy) {
        throw rpcError(ERROR.INVALID_PARAMS, 'forward history cannot use an older-page position')
      }
      if (forward !== null) {
        if (cut !== undefined && cut !== forward.head) {
          throw rpcError(ERROR.GUARD_MISMATCH, 'pinned history cut changed')
        }
        cut = forward.head
      }
      const atHead = await controller.events({ address, throughSeq: cut, maxMessages: 1 }, client.signal)
      const head = atHead.cursor
      if (forward !== null && head !== forward.head) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'pinned history cut changed')
      }
      if (afterSeq > head) throw rpcError(ERROR.INVALID_PARAMS, 'history position exceeds the cut')
      // Forward pages are bounded by projected messages, not raw event
      // positions: a multi-message event must not exceed `limit` or fail the
      // page, and an empty/fully-folded tail must complete instead of emitting
      // a self-cursor. `skip` resumes inside an event already partially sent.
      const skip = forward?.skip ?? 0
      const scanAfter = skip > 0 ? afterSeq - 1 : afterSeq
      let until = Math.min(head, Math.max(scanAfter, 0) + Math.max(limit * 4, FORWARD_INITIAL_EVENTS))
      let events
      let entries
      for (;;) {
        if (until - scanAfter > MAX_FORWARD_EVENTS) {
          throw new HistoryTooLargeError('forward history window exceeds the scan bound')
        }
        events = await readForwardWindow(controller, address, {
          afterSeq: scanAfter, until, signal: client.signal,
        })
        const projection = await seedProjection(controller, sessionId, {
          events, reverse: false, hasMore: until < head, headSeq: head, afterSeq: scanAfter,
        }, client.signal)
        entries = aggregateTurns(events, projection)
        // Stop once the page is provably followed by another projected
        // message, or once the pinned head is covered (the trailing open turn,
        // if any, is then final for this cut).
        if (entries.length > limit + skip || until >= head) break
        // Long folded turns and message-less lifecycle tails need a wider raw
        // window before the next projected message is known.
        until = Math.min(head, until + Math.max(until - scanAfter, FORWARD_INITIAL_EVENTS))
      }
      let remaining = entries
      if (skip > 0) {
        let dropped = 0
        let start = 0
        while (start < entries.length && dropped < skip && entries[start].lastSeq === afterSeq) {
          start += 1
          dropped += 1
        }
        if (dropped < skip) throw new HistoryCursorError('forward continuation boundary changed')
        remaining = entries.slice(start)
      }
      const pageEntries = []
      let serializedBytes = 2 // JSON array brackets `[]`
      for (let index = 0; index < remaining.length && pageEntries.length < limit; index += 1) {
        const entry = remaining[index]
        const entryBytes = Buffer.byteLength(JSON.stringify(entry.message))
          + (pageEntries.length > 0 ? 1 : 0)
        if (pageEntries.length > 0 && serializedBytes + entryBytes > PAGE_BUDGET) break
        pageEntries.push(entry)
        serializedBytes += entryBytes
      }
      const hasMore = remaining.length > pageEntries.length
      let nextCursor = null
      if (hasMore) {
        const baseSeq = pageEntries.at(-1).lastSeq
        if (remaining[pageEntries.length].lastSeq === baseSeq) {
          let atBoundary = 0
          for (let index = pageEntries.length - 1; index >= 0 && pageEntries[index].lastSeq === baseSeq; index -= 1) {
            atBoundary += 1
          }
          // The continuation carries the cumulative already-emitted count for
          // this event. When resuming inside the same event (`baseSeq` equals
          // the cursor's seq) the previous `skip` entries count too; otherwise
          // earlier pages ended before this event and only this page's trailing
          // entries at `baseSeq` were emitted.
          const alreadyEmitted = (baseSeq === afterSeq ? skip : 0) + atBoundary
          nextCursor = `${FORWARD_CURSOR_PREFIX}${head}:${baseSeq}:${alreadyEmitted}`
        } else {
          nextCursor = `seq:${baseSeq}`
        }
      }
      const result = buildHistoryPage({
        events: [],
        entries: pageEntries,
        limit,
        maxBytes,
        headSeq: head,
        nextCursor,
        hasMore,
        projectionWindows,
        previousCursor: null,
        reverse: false,
      })
      if (workspaceImages) {
        const cwd = await resolveSessionWorkspace(sessionId, client.signal)
        result.messages = await workspaceImages.promoteMessages(result.messages, sessionId, cwd, {
          maxSerializedBytes: PAGE_BUDGET - 2048,
          signal: client.signal,
        })
      }
      assertPageFits(result)
      return result
    }

    if (projected !== null) {
      if (cut !== undefined && cut !== projected.head) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'projected history cut changed')
      }
      cut = projected.head
      beforeSeq = projected.before
      if (params.before_seq !== undefined) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid history window')
      }
    } else if (legacy) {
      const through = optionalNumber(legacy.through, 'cursor cut')
      const before = optionalNumber(legacy.before, 'cursor position')
      if (cut !== undefined && cut !== through) {
        throw rpcError(ERROR.INVALID_PARAMS, 'history cut does not match continuation')
      }
      if (before > through + 1) throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
      cut = through
      beforeSeq = before
    } else if (beforeSeq !== undefined) {
      if (cut === undefined || beforeSeq > cut + 1) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid history window')
      }
    }

    // Small `limit` values still need full raw batches to chase a dense turn
    // back to its turn boundary; the raw batch never exceeds the page limit
    // when that limit is already larger than the default batch.
    const rawLimit = projectionWindows
      ? Math.min(Math.max(limit * 4, RAW_BATCH_LIMIT), Math.max(RAW_BATCH_LIMIT, limit))
      : limit
    const first = readNativePage(await controller.events({
      address, throughSeq: cut, beforeSeq, maxMessages: rawLimit,
    }, client.signal))
    let events = first.events
    let hasMore = first.hasMore
    const headSeq = cut ?? first.cursor
    if (!Number.isSafeInteger(headSeq)) throw rpcError(ERROR.UNAVAILABLE, 'native history cut is missing')
    if (projected !== null && headSeq !== projected.head) {
      throw rpcError(ERROR.GUARD_MISMATCH, 'projected history cut changed')
    }
    let batches = 1
    const effectiveByteBudget = Math.min(byteBudgetFor(maxBytes), PAGE_BUDGET)
    while (hasMore) {
      const probe = createProjection()
      const aggregated = aggregateTurns(events, probe)
      const totalBytes = aggregated.reduce((sum, entry) => sum + estimatedMessageBytes(entry.message), 0)
      const enough = aggregated.length >= limit || totalBytes >= effectiveByteBudget
      if (startsOnTurnBoundary(events)) {
        // Keep gathering older raw batches only while the page is short and the
        // normal batch budget is not exhausted.
        if (enough || batches >= MAX_RAW_BATCHES) break
      } else if (batches >= MAX_TURN_BATCHES || totalBytes >= MAX_TURN_CHASE_BYTES) {
        // A page that starts inside an assistant turn would return a partial
        // message and let the older page re-project another segment of the same
        // native turn under a different message id. Fail explicitly instead.
        throw new HistoryTooLargeError('turn boundary not reachable')
      }
      const oldestSeen = events[0]?.seq
      if (!Number.isSafeInteger(oldestSeen)) throw rpcError(ERROR.UNAVAILABLE, 'native history could not advance the page')
      const older = readNativePage(await controller.events({
        address, throughSeq: headSeq, beforeSeq: oldestSeen, maxMessages: rawLimit,
      }, client.signal))
      const prefix = older.events.filter(event => event.seq < oldestSeen)
      if (prefix.length === 0) {
        hasMore = older.hasMore
        break
      }
      events = [...prefix, ...events]
      hasMore = older.hasMore
      batches += 1
    }
    if (hasMore && !startsOnTurnBoundary(events)) {
      throw new HistoryTooLargeError('turn boundary not reachable')
    }
    if (hasMore && events.length === 0) {
      throw rpcError(ERROR.UNAVAILABLE, 'native history could not advance the page')
    }
    const projection = await seedProjection(controller, sessionId, {
      events, reverse: true, hasMore, headSeq,
    }, client.signal)
    const previousCursor = projected
    const nextCursor = hasMore
      ? encodeProjectedCursor({ head: headSeq, before: events[0].seq, emitted: 0 })
      : null
    const page = buildHistoryPage({
      events,
      projection,
      limit,
      maxBytes,
      maxSerializedBytes: PAGE_BUDGET,
      headSeq,
      nextCursor,
      hasMore,
      projectionWindows,
      previousCursor,
      reverse: true,
    })
    if (workspaceImages) {
      const cwd = await resolveSessionWorkspace(sessionId, client.signal)
      page.messages = await workspaceImages.promoteMessages(page.messages, sessionId, cwd, {
        maxSerializedBytes: PAGE_BUDGET - 2048,
        signal: client.signal,
      })
    }
    assertPageFits(page)
    return page
  }

  function assertPageFits(page) {
    // One projected message that cannot fit a frame is a response-size
    // failure, not an inventory limit: the Host must report payload_too_large
    // so the client knows the read cannot progress.
    if (Buffer.byteLength(JSON.stringify(page.messages)) > PAGE_BUDGET) {
      throw rpcError(ERROR.RESPONSE_TOO_LARGE, 'response_too_large')
    }
  }

  bind('session.history', ['events'], async (params, client) => {
    try {
      return await sessionHistory(params, client)
    } catch (error) {
      // A history item that cannot fit a page is a response-size failure, not
      // an inventory limit: the Host maps it to payload_too_large so the client
      // knows the read cannot progress instead of retrying an uncertain page.
      if (error instanceof HistoryTooLargeError) {
        throw rpcError(ERROR.RESPONSE_TOO_LARGE, 'response_too_large')
      }
      if (error instanceof HistoryCursorError) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
      }
      throw error
    }
  })

  bind('session.message_reply', ['events', 'state'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const submitted = requiredString(params.submitted_message_id, 'submitted_message_id')
    const pages = []
    let throughSeq
    let beforeSeq
    for (let index = 0; index < maxReplyPages; index += 1) {
      const page = readNativePage(await controller.events({
        address: addressOf(sessionId), throughSeq, beforeSeq, maxMessages: MAX_REPLY_PAGE_SIZE,
      }, client.signal))
      pages.push(page.events)
      // The exact submission is the oldest evidence correlation needs: older
      // events cannot change how the submitted prompt settles, so stop as soon
      // as its page arrives instead of walking the whole history.
      if (page.events.some(event => replySubmissionMatches(event, submitted))) break
      if (!page.hasMore) break
      const oldest = page.events[0]?.seq
      if (!Number.isSafeInteger(oldest)) throw rpcError(ERROR.UNAVAILABLE, 'native history could not advance the page')
      throughSeq ??= page.cursor
      beforeSeq = oldest
    }
    // Read newest-first above; evidence walks the stream chronologically. A
    // scan that exhausted the page budget without observing the submission is
    // incomplete, so the observation fails closed as `uncertain`.
    const events = pages.reverse().flat()
    // The observation lets the evidence report a stopped session as uncertain
    // and an open turn waiting on this submission as input_required.
    const state = await nativeState(sessionId, client.signal)
    // An accepted prompt that DSH has durably spliced into the agent inbox
    // (queued for the next turn or steered into the next step) appears in the
    // native queue snapshot by its exact submission id before DSH appends the
    // durable `user/message`. That queue occurrence is exact evidence of an
    // admitted, not-yet-committed submission.
    const queued = Array.isArray(state?.queue)
      && state.queue.some(item => item !== null && typeof item === 'object'
        && typeof item.rpcId === 'string' && item.rpcId === submitted)
    const evidence = replyEvidence(events, submitted, {
      running: state?.running === true,
      pendingInput: await pendingInputKinds(sessionId, state, client.signal),
      queued,
    })
    if (evidence?.state === 'committed') {
      return {
        state: 'committed',
        message_id: evidence.message_id,
        source_locator: evidence.source_locator,
        projection_id: evidence.projection_id,
      }
    }
    if (evidence?.state === 'input_required') {
      return { state: 'input_required', kinds: evidence.kinds ?? [] }
    }
    return { state: evidence?.state === 'uncertain' ? 'uncertain' : 'pending' }
  })

  async function assertTurn(sessionId, expected, signal) {
    if (expected === undefined) return
    const turn = typeof expected === 'string' && /^\d+$/.test(expected) ? Number(expected) : expected
    optionalNumber(turn, 'expected_turn')
    if (typeof controller.events !== 'function' || typeof controller.state !== 'function') {
      throw rpcError(ERROR.UNSUPPORTED_CAPABILITY, 'turn check unavailable')
    }
    const state = await nativeState(sessionId, signal)
    if (state.running) {
      const address = addressOf(sessionId)
      let throughSeq
      let beforeSeq
      for (let pages = 0; pages < 100; pages++) {
        const page = await controller.events({ address, throughSeq, beforeSeq, maxMessages: 200 }, signal)
        const latest = page.records.findLast(record => record.event?.type === 'turn/start')
        if (latest) {
          if (latest.event?.data?.turn === turn) return
          break
        }
        const firstSeq = page.records[0]?.event?.seq
        if (!page.hasMore || firstSeq === undefined || (beforeSeq !== undefined && firstSeq >= beforeSeq)) {
          break
        }
        throughSeq ??= page.cursor
        beforeSeq = firstSeq
      }
    }
    throw rpcError(ERROR.GUARD_MISMATCH, 'target turn is no longer running')
  }

  bind('session.send', ['prompt'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    if (params.client_request_id !== undefined) {
      // The transport dedupes this id for `session.send`; validate it here too
      // so direct callers see the same invalid-input contract.
      if (typeof params.client_request_id !== 'string' || params.client_request_id.length === 0 ||
          Buffer.byteLength(params.client_request_id) > MAX_REQUEST_ID_BYTES) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid client_request_id')
      }
    }
    const requestId = params.request_id === undefined ? randomUUID() : requiredString(params.request_id, 'request_id')
    const mode = params.mode ?? 'queue'
    if (!['queue', 'steer'].includes(mode)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid delivery mode')
    const content = contentParts(params.content ?? [], params.attachments)
    await assertTurn(sessionId, params.expected_turn, client.signal)
    // A bare host command line is not prompt text: DSH executes it directly.
    // Skills are different: `/name` prose is expanded during the turn by DSH's
    // own user-invocation gesture, so it stays on the prompt path.
    if (content.length === 1 && content[0].type === 'text') {
      const resolved = await commands.resolve(sessionId, content[0].text, client.signal)
      if (resolved !== null) {
        const execution = await commands.execute(resolved.agent, resolved.line, client.signal)
        if (execution !== undefined) {
          if (execution.result?.kind === 'error') {
            throw rpcError(ERROR.INVALID_PARAMS, 'command rejected the request')
          }
          return { outcome: 'accepted' }
        }
      }
    }
    const nativeContent = await nativePromptContent(content, {
      sessionId,
      fileUploads: optionalService(ctx, 'fileUploads'),
      signal: client.signal,
    })
    const value = await controller.prompt({ sessionId, requestId, mode, content: nativeContent }, client.signal)
    // DSH throws a typed error for a refusal. A missing positive acknowledgement
    // can follow admission, so keep the mutation uncertain for recovery.
    if (value?.accepted !== true) return { outcome: 'unknown' }
    return { outcome: 'accepted', message_id: requestId }
  })

  bind('session.cancel', ['cancel'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    await assertTurn(sessionId, params.expected_turn, client.signal)
    client.signal.throwIfAborted()
    const value = await controller.cancel({ sessionId })
    return { outcome: value.accepted === true ? 'accepted' : 'rejected' }
  })

  bind('session.wait', ['wait'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const waitId = params.wait_id === undefined ? '' : requiredString(params.wait_id, 'wait_id')
    const key = JSON.stringify([sessionId, waitId])
    let pending = waits.get(client)
    if (!pending) waits.set(client, pending = new Map())
    if (pending.has(key) || pending.size >= 64) throw rpcError(ERROR.LIMIT_EXCEEDED, 'wait limit exceeded')
    const request = {
      sessionId,
      timeoutMs: optionalNumber(params.timeout_ms, 'timeout_ms', { min: 1, max: 60_000 }),
      // DSH accepts afterSeq >= -1 and treats -1 as "include all available
      // assistant records", matching the forward history bound.
      afterSeq: optionalNumber(params.after_seq, 'after_seq', { min: -1 }),
      maxMessages: optionalNumber(params.limit, 'limit', { min: 1, max: MAX_PAGE }),
    }
    const stop = new AbortController()
    pending.set(key, stop)
    try {
      const value = await controller.wait(request, callSignal(client, stop))
      if (value?.state === undefined || value.state === null) return value
      // The RFC normalizes the observed wait state wherever it appears, and the
      // App Server broker owns approval/question input the native local wait
      // state cannot report.
      const pendingInput = await pendingInputKinds(sessionId, value.state, client.signal)
      return {
        ...value,
        // Actionable pending input (native or broker-owned) is the normalized
        // wait reason even when the native wait returned idle or timeout.
        ...(pendingInput.length > 0 ? { reason: 'input-required' } : {}),
        state: {
          active: value.state.active === true,
          running: value.state.running === true,
          queue_available: Array.isArray(value.state.queue),
          pending_input: pendingInput,
        },
      }
    } finally {
      pending.delete(key)
    }
  })

  bind('session.cancel_wait', ['wait'], (params, client) => {
    const waitId = params.wait_id === undefined ? '' : requiredString(params.wait_id, 'wait_id')
    const stop = waits.get(client)?.get(JSON.stringify([sessionIdOf(params), waitId]))
    if (!stop || stop.signal.aborted) return { outcome: 'not_pending' }
    stop.abort()
    return { outcome: 'cancelled' }
  })

  let watchQuestionsChanged
  if (typeof controller?.follow === 'function') {
    const watches = createSessionWatches(controller, previewTrace, {
      workspaceImages,
      resolveSessionWorkspace,
    })
    watchQuestionsChanged = watches.notifyQuestionsChanged
    bind('session.watch', [], watches.watch)
    bind('session.unwatch', [], watches.unwatch)
  }

  const activityWatches = typeof ctx.on === 'function' ? createActivityWatches(ctx) : null
  if (activityWatches) {
    bind('session.watch_activity', [], activityWatches.watch)
    bind('session.unwatch_activity', [], activityWatches.unwatch)
  }

  const notifyQuestionsChanged = (watchQuestionsChanged || activityWatches)
    ? sessionId => {
      watchQuestionsChanged?.(sessionId)
      activityWatches?.notifyQuestionsChanged(sessionId)
    }
    : undefined

  if (readModelCatalog) {
    bind('model.list', [], async () => {
      const catalog = await readModelCatalog()
      const failures = (catalog.failures ?? []).map(failure => ({ id: failure.id, name: failure.name, code: 'unavailable' }))
      return {
        default_selection: normalizeSelection(catalog.default),
        groups: catalog.groups,
        failures,
        effect_scope: MODEL_EFFECT,
        complete: failures.length === 0,
      }
    })

    bind('model.read', ['projections'], async (params, client) => {
      const projection = await controller.projections({ sessionId: sessionIdOf(params) }, client.signal)
      if (projection == null) throw rpcError(ERROR.NOT_FOUND, 'session not found')
      const selection = projection.values?.modelSelection
      if (projection.kind !== 'sequenced' || !selection ||
          !Object.hasOwn(selection, 'next') || !Object.hasOwn(selection, 'lastUsed')) {
        throw rpcError(ERROR.UNAVAILABLE, 'model projection unavailable')
      }
      const next = normalizeSelection(selection.next)
      const lastUsed = normalizeSelection(selection.lastUsed)
      if ((selection.next != null && next === null) || (selection.lastUsed != null && lastUsed === null)) {
        throw rpcError(ERROR.UNAVAILABLE, 'model projection is invalid')
      }
      const equal = next !== null && lastUsed !== null &&
        next.provider === lastUsed.provider && next.model === lastUsed.model && next.effort === lastUsed.effort
      const catalog = await readModelCatalog()
      return {
        pending: equal ? null : next,
        last_used: lastUsed,
        default_selection: normalizeSelection(catalog.default),
        default_is_fallback: next === null,
        next,
        pending_known: !equal,
      }
    })
  }

  bind('model.select', ['selectModel'], async params => {
    const sessionId = sessionIdOf(params)
    const provider = requiredString(params.provider, 'provider')
    const model = requiredString(params.model, 'model')
    const reasoningEffort = params.effort === undefined ? undefined : requiredString(params.effort, 'effort')
    let value
    try {
      value = await controller.selectModel({
        sessionId,
        provider,
        model,
        ...(reasoningEffort === undefined ? {} : { reasoningEffort }),
      })
    } catch (error) {
      // Only inspect the catalog when selectModel fails: DSH reports both
      // unknown choices and provider outages as model-unavailable, so a
      // complete catalog or reported provider failure classifies invalid input
      // without paying a catalog read on the happy path.
      const catalog = await Promise.resolve().then(() => readModelCatalog?.()).catch(() => null)
      if (catalog?.failures?.some(failure => failure.id === provider)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'model provider is unavailable')
      }
      if (Array.isArray(catalog?.groups) && (catalog.failures?.length ?? 0) === 0 &&
          !(catalog.default?.provider === provider && catalog.default?.model === model) &&
          !catalog.groups.some(group => group.id === provider && group.models.some(item => item.id === model))) {
        throw rpcError(ERROR.INVALID_PARAMS, 'unknown model selection')
      }
      throw error
    }
    return {
      selected: normalizeSelection(value.selected),
      effect_scope: MODEL_EFFECT,
      default_persistence: 'unconfirmed',
    }
  })

  async function readQueue(sessionId, signal) {
    const { queue, running } = await nativeState(sessionId, signal)
    if (!Array.isArray(queue)) throw rpcError(ERROR.UNAVAILABLE, 'session queue is unavailable')
    return { items: queue, version: fingerprint(queue), running }
  }

  bind('queue.read', ['state', 'updateQueue'], (params, client) => readQueue(sessionIdOf(params), client.signal))

  bind('queue.update', ['state', 'updateQueue'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const itemId = requiredString(params.item_id, 'item_id')
    const { op } = params
    if (!['edit', 'remove', 'promote'].includes(op)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid queue operation')
    const action = op === 'edit'
      ? { kind: 'edit', content: contentParts(params.content, [], { textOnly: true }) }
      : { kind: op === 'promote' ? 'steer' : op }
    // Serialize the version check, mutation and receipt read across RPC clients
    // for this session. Native DSH actions can still change the queue independently.
    const previous = queueOperations.get(sessionId) ?? Promise.resolve()
    const operation = previous.catch(() => {}).then(async () => {
      client.signal.throwIfAborted()
      const before = await readQueue(sessionId, client.signal)
      if (params.expected_version !== undefined && params.expected_version !== before.version) {
        throw rpcError(ERROR.VERSION_MISMATCH, 'queue version changed')
      }
      const item = before.items.find(item => item.id === itemId)
      if (!item) throw rpcError(ERROR.NOT_FOUND, 'queue item is no longer pending')
      // DSH's local mutation service can edit system and producer context.
      // Remote queue controls are authorized only for submitted user prompts.
      if (typeof item.rpcId !== 'string' || !item.rpcId || !['queued', 'steering'].includes(item.placement)) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'queue item is read-only')
      }
      if (op === 'promote' && (before.running !== true || item.placement !== 'queued')) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'queue promotion requires a queued item and running turn')
      }
      client.signal.throwIfAborted()
      let value
      try {
        value = await controller.updateQueue({ sessionId, itemId, action })
      } catch (error) {
        if (op !== 'promote' || error?.code !== 'session/steer-unavailable') throw error
        // Native promotion removes the queued occurrence before steering it.
        // The failure proves a refusal only while the original item remains queued.
        const current = await readQueue(sessionId, client.signal).catch(() => null)
        if (current?.items.some(other =>
          other.id === item.id && other.rpcId === item.rpcId && other.placement === 'queued')) throw error
        return { outcome: 'unknown' }
      }
      const after = await readQueue(sessionId, client.signal)
      return { outcome: value.accepted === true ? 'accepted' : 'rejected', ...after }
    })
    queueOperations.set(sessionId, operation)
    try {
      return await operation
    } finally {
      if (queueOperations.get(sessionId) === operation) queueOperations.delete(sessionId)
    }
  })

  const questions = createQuestions(ctx, controller, notifyQuestionsChanged)
  for (const [name, run] of Object.entries(questions.methods)) {
    bind(name, [], run)
  }
  if (commands.supported) {
    bind('commands.list', [], (params, client) => commands.list(params, client.signal))
  }

  const registered = Object.keys(methods)
  const capabilities = ['session', 'model', 'queue', 'question'].filter(group =>
    registered.some(method => method.startsWith(`${group}.`)))
  if (methods['session.wait']) capabilities.push('session.wait_ids')
  if (methods['session.history']) capabilities.push('session.history_forward', 'session.history_before_seq')
  if (methods['session.message_reply']) capabilities.push('session.message_reply')
  if (methods['question.answer']) capabilities.push('question.answer_admission', 'question.list_stamp')
  if (methods['session.send']) {
    capabilities.push('session.send.remote_ref')
    if (typeof optionalService(ctx, 'fileUploads')?.uploadStream === 'function') {
      capabilities.push('session.send.staged_file')
    }
  }
  if (methods['commands.list']) capabilities.push('commands.list')
  const live = Boolean(methods['session.watch'])
  return {
    methods,
    capabilities,
    features: { live_text: live, live_reasoning: live, tool_activity: live, conversation_notices: live },
    close() {
      activityWatches?.close()
      questions.close()
      lifecycle.close()
    },
  }
}
