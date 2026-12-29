import { randomUUID } from 'node:crypto'

import { ERROR, rpcError } from './constants.js'
import { createActivityWatches } from './activity-watches.js'
import { observeLifecycle } from './lifecycle.js'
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

function pageLimit(params) {
  return optionalNumber(params.limit, 'limit', { min: 1, max: MAX_PAGE }) ?? 100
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
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content part')
  }
  if (!content.some(part => part.type !== 'text' || part.text.trim())) {
    throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
  }
  return content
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
  // status. Including all projections would let one pending question block the
  // whole inventory.
  return {
    sessionId: row.sessionId,
    updatedAt: row.updatedAt,
    cwd: row.cwd,
    projections: { values: { title: row.projections?.values?.title } },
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

export function createSessions(ctx, {
  pendingQueueEnabled = true, previewTrace, preferredProbeTimeoutMs = PROBE_TIMEOUT_MS,
  hasPendingApproval = () => false,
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
    let projected
    if (params.summary_only === true) {
      projected = window.map((row, index) =>
        sessionSummary(
          row,
          states[index],
          archived.has(String(row.sessionId)),
          confirmations[index],
        ))
    } else {
      projected = window.map((row, index) => ({
        ...row,
        archived: archived.has(String(row.sessionId)),
        needs_confirmation: confirmations[index],
      }))
    }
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

  const readState = async (params, client) => ({
    state: await nativeState(sessionIdOf(params), client.signal),
  })
  bind('session.state', ['state'], readState)

  bind('session.history', ['events'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const maxMessages = pageLimit(params)
    const address = addressOf(sessionId)
    let throughSeq = optionalNumber(params.through_seq, 'history cut', { min: -1 })
    if (params.after_seq !== undefined) {
      const afterSeq = optionalNumber(params.after_seq, 'after_seq', { min: -1 })
      if (params.cursor !== undefined || params.before_seq !== undefined) {
        throw rpcError(ERROR.INVALID_PARAMS, 'forward history cannot use an older-page position')
      }
      // Native history reads backwards. Bound the native cut by the number
      // of sequence positions to recover so a dense range cannot omit its
      // earliest events. Keep the original head fixed across all pages.
      const atHead = await controller.events({ address, throughSeq, maxMessages: 1 }, client.signal)
      const head = atHead.cursor
      if (afterSeq > head) throw rpcError(ERROR.INVALID_PARAMS, 'history position exceeds the cut')
      const scanEnd = afterSeq + Math.min(maxMessages, head - afterSeq)
      const page = await controller.events({ address, throughSeq: scanEnd, maxMessages }, client.signal)
      const events = page.records.map(record => record.event).filter(event => event.seq > afterSeq)
      // A history item that cannot fit a page is a response-size failure, not
      // an inventory limit: the Host maps it to payload_too_large so the client
      // knows the read cannot progress instead of retrying an uncertain page.
      const bounded = boundedItems(events, { tooLargeCode: ERROR.RESPONSE_TOO_LARGE })
      const end = bounded.length === events.length ? scanEnd : bounded.at(-1).seq
      return {
        events: bounded,
        head_seq: head,
        ...(end < head ? { next_cursor: `seq:${end}` } : {}),
        has_more: end < head,
      }
    }
    let beforeSeq = optionalNumber(params.before_seq, 'before_seq')
    if (beforeSeq !== undefined && (params.cursor !== undefined || throughSeq === undefined || beforeSeq > throughSeq + 1)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid history window')
    }
    // Keep the original native cut on continuation so new events cannot move
    // older entries between pages while the client is reading backwards.
    if (params.cursor !== undefined) {
      const [kind, owner, through, before] = readCursor(params.cursor, 4)
      if (kind !== 'history' || owner !== sessionId || through === undefined || before === undefined ||
          optionalNumber(before, 'cursor position') > optionalNumber(through, 'cursor cut')) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
      }
      if (throughSeq !== undefined && throughSeq !== through) {
        throw rpcError(ERROR.INVALID_PARAMS, 'history cut does not match continuation')
      }
      throughSeq = through
      beforeSeq = before
    }
    const page = await controller.events({ address, throughSeq, beforeSeq, maxMessages }, client.signal)
    const allEvents = page.records.map(record => record.event)
    const events = boundedItems(allEvents, {
      fromEnd: true,
      tooLargeCode: ERROR.RESPONSE_TOO_LARGE,
    })
    const hasMore = page.hasMore || events.length < allEvents.length
    if (hasMore && events.length === 0) {
      throw rpcError(ERROR.UNAVAILABLE, 'native history could not advance the page')
    }
    return {
      events,
      head_seq: throughSeq ?? page.cursor,
      ...(hasMore ? { next_cursor: cursorFor(['history', sessionId, throughSeq ?? page.cursor, events[0].seq]) } : {}),
      has_more: hasMore,
    }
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
    const requestId = params.request_id === undefined ? randomUUID() : requiredString(params.request_id, 'request_id')
    const mode = params.mode ?? 'queue'
    if (!['queue', 'steer'].includes(mode)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid delivery mode')
    const content = contentParts(params.content ?? [], params.attachments)
    await assertTurn(sessionId, params.expected_turn, client.signal)
    const value = await controller.prompt({ sessionId, requestId, mode, content }, client.signal)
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
      return await controller.wait(request, callSignal(client, stop))
    } finally {
      pending.delete(key)
    }
  })

  bind('session.wait_state', ['state'], readState)

  bind('session.cancel_wait', ['wait'], (params, client) => {
    const waitId = params.wait_id === undefined ? '' : requiredString(params.wait_id, 'wait_id')
    const stop = waits.get(client)?.get(JSON.stringify([sessionIdOf(params), waitId]))
    if (!stop || stop.signal.aborted) return { outcome: 'not_pending' }
    stop.abort()
    return { outcome: 'cancelled' }
  })

  let watchQuestionsChanged
  if (typeof controller?.follow === 'function') {
    const watches = createSessionWatches(controller, previewTrace)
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

  const registered = Object.keys(methods)
  const capabilities = ['session', 'model', 'queue', 'question'].filter(group =>
    registered.some(method => method.startsWith(`${group}.`)))
  if (methods['session.wait']) capabilities.push('session.wait_ids')
  if (methods['session.history']) capabilities.push('session.history_forward', 'session.history_before_seq')
  if (methods['question.answer']) capabilities.push('question.answer_admission', 'question.list_stamp')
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
