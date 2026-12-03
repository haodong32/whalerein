import { randomUUID } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, rpcError } from './constants.js'
import { createQuestions } from './questions.js'
import {
  addressOf, callSignal, cursorFor, fingerprint, nativeError, normalizeSelection,
  optionalNumber, readCursor, requiredString, sessionIdOf,
} from './session-values.js'

const MAX_PAGE = 500
const PAGE_BUDGET = MAX_FRAME_BYTES - 16 * 1024
const MAX_WATCHES_PER_CLIENT = 64
const MODEL_EFFECT = 'session_and_source_default_attempt'

function pageLimit(params) {
  return optionalNumber(params.limit, 'limit', { min: 1, max: MAX_PAGE }) ?? 100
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

function boundedItems(items, { fromEnd = false } = {}) {
  let bytes = 0
  let index = 0
  while (index < items.length) {
    const item = items[fromEnd ? items.length - 1 - index : index]
    bytes += Buffer.byteLength(JSON.stringify(item)) + 1
    if (bytes > PAGE_BUDGET) break
    index += 1
  }
  if (index === 0 && items.length > 0) {
    throw rpcError(ERROR.LIMIT_EXCEEDED, 'one page item exceeds the frame limit')
  }
  return fromEnd ? items.slice(items.length - index) : items.slice(0, index)
}

export function createSessions(ctx) {
  const controller = ctx.get?.('sessionController') ?? ctx.sessionController
  const capabilities = []
  const methods = {}
  const watches = new WeakMap()
  const waits = new WeakMap()
  const queueOperations = new Map()
  const watchEpoch = randomUUID()

  function bind(name, requirements, run) {
    if (!requirements.every(method => typeof controller?.[method] === 'function')) return
    methods[name] = async (params, client) => {
      try {
        client.signal.throwIfAborted()
        return await run(params, client)
      } catch (error) {
        throw nativeError(error)
      }
    }
  }

  const nativeState = (sessionId, signal) => controller.state({ sessionId }, signal)
  const nativeList = signal => controller.list({}, signal)

  bind('session.list', ['list'], async (params, client) => {
    const limit = pageLimit(params)
    const { items } = await nativeList(client.signal)
    const inventory = fingerprint(items.map(row => row.sessionId))
    let offset = 0
    if (params.cursor !== undefined) {
      const [kind, expected, start] = readCursor(params.cursor)
      if (kind !== 'list' || !Number.isSafeInteger(start) || start < 0 || start >= items.length) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid list cursor')
      }
      if (inventory !== expected) throw rpcError(ERROR.GUARD_MISMATCH, 'session inventory changed')
      offset = start
    }
    const page = boundedItems(items.slice(offset, offset + limit))
    const next = offset + page.length
    return {
      items: page,
      ...(next < items.length ? { next_cursor: cursorFor(['list', inventory, next]) } : {}),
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
    // The controller only returns the chosen identity. Probe the inventory for
    // a preferred ID if visible so creation and reuse are distinguishable.
    const prior = request.sessionId && typeof controller.list === 'function'
      ? (await nativeList(AbortSignal.any([client.signal, AbortSignal.timeout(5_000)]))).items.some(row => row.sessionId === request.sessionId)
      : null
    client.signal.throwIfAborted()
    const result = await controller.create(request)
    return {
      session_id: result.sessionId,
      disposition: result.sessionId === request.sessionId
        ? prior === null ? 'accepted' : prior ? 'reused' : 'created'
        : 'created',
    }
  })

  bind('session.fork', ['fork'], async params => {
    const sessionId = sessionIdOf(params)
    const atSeq = optionalNumber(params.at_seq, 'at_seq')
    const value = await controller.fork({ sessionId, atSeq })
    return { session_id: value.sessionId, parent_session_id: sessionId }
  })

  bind('session.state', ['state'], async (params, client) => ({
    state: await nativeState(sessionIdOf(params), client.signal),
  }))

  bind('session.history', ['events'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const maxMessages = pageLimit(params)
    const address = addressOf(sessionId)
    let throughSeq
    let beforeSeq
    if (params.cursor !== undefined) {
      const [kind, owner, through, before] = readCursor(params.cursor)
      if (kind !== 'history' || owner !== sessionId || through === undefined || before === undefined ||
          optionalNumber(before, 'cursor position') > optionalNumber(through, 'cursor cut')) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid history cursor')
      }
      throughSeq = through
      beforeSeq = before
    }
    const page = await controller.events({ address, throughSeq, beforeSeq, maxMessages }, client.signal)
    const allEvents = page.records.map(record => record.event)
    const events = boundedItems(allEvents, { fromEnd: true })
    const hasMore = page.hasMore || events.length < allEvents.length
    if (hasMore && events.length === 0) {
      throw rpcError(ERROR.UNAVAILABLE, 'native history could not advance the page')
    }
    return {
      events,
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
      const page = await controller.events({ address: addressOf(sessionId), maxMessages: 200 }, signal)
      const latest = page.records.findLast(record => record.event?.type === 'turn/start')
      if (latest?.event?.data?.turn === turn) return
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
    if (value.accepted !== true) return { outcome: 'rejected' }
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
    let pending = waits.get(client)
    if (!pending) waits.set(client, pending = new Map())
    if (pending.has(sessionId)) throw rpcError(ERROR.LIMIT_EXCEEDED, 'wait already open for session')
    const request = {
      sessionId,
      timeoutMs: optionalNumber(params.timeout_ms, 'timeout_ms', { min: 1, max: 60_000 }),
      afterSeq: optionalNumber(params.after_seq, 'after_seq'),
      maxMessages: optionalNumber(params.limit, 'limit', { min: 1, max: MAX_PAGE }),
    }
    const stop = new AbortController()
    pending.set(sessionId, stop)
    try {
      return await controller.wait(request, callSignal(client, stop))
    } finally {
      pending.delete(sessionId)
    }
  })

  bind('session.wait_state', ['state'], async (params, client) => ({
    state: await nativeState(sessionIdOf(params), client.signal),
  }))

  bind('session.cancel_wait', ['wait'], (params, client) => {
    const stop = waits.get(client)?.get(sessionIdOf(params))
    if (!stop || stop.signal.aborted) return { outcome: 'not_pending' }
    stop.abort()
    return { outcome: 'cancelled' }
  })

  bind('session.watch', ['follow'], async (params, client) => {
    const sessionId = sessionIdOf(params)
    const fromSeq = optionalNumber(params.from_seq, 'from_seq')
    let subscriptions = watches.get(client)
    if (!subscriptions) watches.set(client, subscriptions = new Map())
    if (subscriptions.size >= MAX_WATCHES_PER_CLIENT) {
      throw rpcError(ERROR.LIMIT_EXCEEDED, 'watch limit exceeded')
    }
    const id = randomUUID()
    const stop = new AbortController()
    const signal = callSignal(client, stop)
    const iterator = controller.follow({
      address: addressOf(sessionId),
      maxMessages: 100,
      ...(params.interests?.conversation === false ? {} : { assistantStream: true }),
    }, signal)[Symbol.asyncIterator]()
    const close = () => {
      subscriptions.delete(id)
      client.cleanups.delete(close)
      stop.abort()
    }
    subscriptions.set(id, close)
    client.cleanups.add(close)
    let snapshot
    try {
      const opening = await iterator.next()
      if (opening.done || opening.value?.type !== 'snapshot' || !Number.isSafeInteger(opening.value.cursor)) {
        throw rpcError(ERROR.UNAVAILABLE, 'native watch opening missing')
      }
      snapshot = opening.value
    } catch (error) {
      close()
      await iterator.return?.()
      throw error
    }
    let seq = snapshot.cursor
    const publish = event => client.notify('session.event', { watch_id: id, session_id: sessionId, seq, event })
    const gap = reason => client.notify('session.gap', { watch_id: id, session_id: sessionId, reason, latest_seq: seq })
    // Give the RPC transport the watch ID before emitting a frame for it.
    setImmediate(async () => {
      try {
        if (signal.aborted) return
        const firstSeq = snapshot.records?.[0]?.event?.seq ?? seq
        if (fromSeq !== undefined && (fromSeq > seq || (snapshot.hasMore && fromSeq < firstSeq - 1))) {
          gap('resume_unavailable')
        }
        if (Buffer.byteLength(JSON.stringify(snapshot)) > PAGE_BUDGET) {
          gap('snapshot_too_large')
        } else {
          publish(snapshot)
        }
        for await (const event of iterator) {
          if (event.type === 'event') seq = event.event.seq
          if (Buffer.byteLength(JSON.stringify(event)) > PAGE_BUDGET) {
            gap('event_too_large')
          } else {
            publish(event)
          }
        }
        if (!signal.aborted) gap('native_watch_closed')
      } catch {
        if (!signal.aborted) gap('native_watch_unavailable')
      } finally {
        close()
        await iterator.return?.().catch(() => {})
      }
    })
    return { watch_id: id, baseline_seq: seq, live_epoch: watchEpoch }
  })

  bind('session.unwatch', ['follow'], (params, client) => {
    watches.get(client)?.get(requiredString(params.watch_id, 'watch_id'))?.()
    return { ok: true }
  })

  bind('model.list', ['modelCatalog'], async () => {
    const catalog = await controller.modelCatalog()
    return {
      default_selection: normalizeSelection(catalog.default),
      groups: catalog.groups,
      failures: (catalog.failures ?? []).map(failure => ({ id: failure.id, name: failure.name, code: 'unavailable' })),
      effect_scope: MODEL_EFFECT,
      complete: (catalog.failures ?? []).length === 0,
    }
  })

  bind('model.read', ['projections', 'modelCatalog'], async (params, client) => {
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
    const catalog = await controller.modelCatalog()
    return {
      pending: equal ? null : next,
      last_used: lastUsed,
      default_selection: normalizeSelection(catalog.default),
      default_is_fallback: next === null,
      next,
      pending_known: !equal,
    }
  })

  bind('model.select', ['selectModel'], async params => {
    const value = await controller.selectModel({
      sessionId: sessionIdOf(params),
      provider: requiredString(params.provider, 'provider'),
      model: requiredString(params.model, 'model'),
      ...(params.effort === undefined ? {} : { reasoningEffort: requiredString(params.effort, 'effort') }),
    })
    return {
      selected: normalizeSelection(value.selected),
      effect_scope: MODEL_EFFECT,
      default_persistence: 'unconfirmed',
    }
  })

  async function readQueue(sessionId, signal) {
    const { queue } = await nativeState(sessionId, signal)
    if (!Array.isArray(queue)) throw rpcError(ERROR.UNAVAILABLE, 'session queue is unavailable')
    return { items: queue, version: fingerprint(queue) }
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
    const previous = queueOperations.get(sessionId) ?? Promise.resolve()
    const operation = previous.catch(() => {}).then(async () => {
      client.signal.throwIfAborted()
      const before = await readQueue(sessionId, client.signal)
      if (params.expected_version !== undefined && params.expected_version !== before.version) {
        throw rpcError(ERROR.VERSION_MISMATCH, 'queue version changed')
      }
      if (!before.items.some(item => item.id === itemId)) {
        throw rpcError(ERROR.NOT_FOUND, 'queue item is no longer pending')
      }
      client.signal.throwIfAborted()
      const value = await controller.updateQueue({ sessionId, itemId, action })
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

  const questions = createQuestions(ctx, controller)
  for (const [name, run] of Object.entries(questions.methods)) {
    bind(name, [], run)
  }

  for (const group of ['session', 'model', 'queue', 'question']) {
    if (Object.keys(methods).some(method => method.startsWith(`${group}.`))) capabilities.push(group)
  }
  const live = Boolean(methods['session.watch'])
  return {
    methods,
    capabilities,
    features: { live_text: live, live_reasoning: live, tool_activity: live, conversation_notices: live },
    close: questions.close,
  }
}
