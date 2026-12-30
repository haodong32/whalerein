/**
 * RPC handlers and the instance event pump for the OpenCode app server.
 *
 * This module owns the native session lifecycle: inventory and state, history
 * paging, watches and activity watches, create/send/cancel/fork/message_reply,
 * and the mapping from OpenCode runtime events (`session.status`,
 * `message.updated`, `message.part.*`, `permission.*`) to RFC v1 notifications.
 * Normalization itself lives in `normalize.js`/`history.js`; live text state in
 * `live.js`; approval arbitration in `approvals.js`; model state in `models.js`.
 */

import { randomUUID } from 'node:crypto'

import {
  createActivityBook, createWatchBook, fingerprint, rpcError, ERROR, requiredString, sessionIdOf,
} from '@whalerein/app-server-kit'

import { DEFAULT_HISTORY_LIMIT, MAX_HISTORY_LIMIT } from './constants.js'
import { buildHistoryPage, encodeHistoryCursor } from './history.js'
import { normalizeMessage, normalizeSessionSummary } from './normalize.js'

const MAX_WATCHES = 64
const MAX_REQUEST_ID_BYTES = 128
const MAX_SAFE = Number.MAX_SAFE_INTEGER
const LIST_CURSOR = /^oclist:([0-9a-f]{64}):(\d{1,9})$/

function stringOf(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function optionalInteger(params, name, { min, max }) {
  const value = params?.[name]
  if (value === undefined || value === null) return undefined
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

function statusRunning(status) {
  return status?.type === 'busy' || status?.type === 'retry'
}

function settledAssistant(info) {
  return Number.isFinite(info?.time?.completed)
}

function requestIdOf(value) {
  if (value === undefined || value === null) return `msg_${randomUUID().replace(/-/g, '')}`
  if (typeof value !== 'string' || value.length === 0 || Buffer.byteLength(value) > MAX_REQUEST_ID_BYTES) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid request_id')
  }
  return value
}

function contentParts(params) {
  if (params.attachments !== undefined) {
    if (!Array.isArray(params.attachments)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content')
    // `features.attachments` is false: OpenCode 1.19.6 has no attachment upload
    // or pull API, so a request carrying parts is refused rather than dropped.
    if (params.attachments.length > 0) throw rpcError(ERROR.INVALID_PARAMS, 'unsupported content part')
  }
  const content = params.content
  if (typeof content === 'string') {
    if (content.trim().length === 0) throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
    return [{ type: 'text', text: content }]
  }
  const items = content
  if (!Array.isArray(items) || items.length === 0) throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content')
  const parts = []
  let hasText = false
  for (const item of items) {
    if (!item || item.type !== 'text' || typeof item.text !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'unsupported content part')
    }
    parts.push({ type: 'text', text: item.text })
    if (item.text.trim().length > 0) hasText = true
  }
  if (!hasText) throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
  return parts
}

function decodeListCursor(value) {
  if (typeof value !== 'string') throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  const match = LIST_CURSOR.exec(value)
  if (!match) throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  return { inventory: match[1], offset: Number(match[2]) }
}

/**
 * Create the session layer for one OpenCode directory instance.
 *
 * @param {object} options
 * @param {object} options.client wrapped OpenCode client
 * @param {string} options.directory canonical served directory
 * @param {object} options.live live tracker
 * @param {object} options.approvals approval bridge
 * @param {object} options.models model bridge
 */
export function createSessions({ client, directory, live, approvals, models } = {}) {
  const books = new Map()
  const bySession = new Map()
  const watches = createWatchBook({ maxPerClient: MAX_WATCHES })
  const activity = createActivityBook({
    method: 'session.activity',
    params: ({ watch_id, payload }) => ({ watch_id, ...payload }),
  })
  const watchEpoch = randomUUID()

  function bookOf(sessionId) {
    let book = books.get(sessionId)
    if (!book) {
      book = {
        head: null,
        ids: new Map(),
        cursor: undefined,
        emitted: new Set(),
        baseline: false,
        lastAssistant: null,
        title: '',
        model: null,
        agent: null,
      }
      books.set(sessionId, book)
    }
    return book
  }

  function updateSessionInfo(value) {
    if (!value || typeof value !== 'object') return undefined
    const id = stringOf(value.id)
    if (!id) return undefined
    const book = bookOf(id)
    if (typeof value.title === 'string') book.title = value.title
    if (typeof value.agent === 'string' && value.agent.length > 0) book.agent = value.agent
    const model = value.model
    if (model && typeof model === 'object') {
      const provider = stringOf(model.providerID)
      const modelId = stringOf(model.id) ?? stringOf(model.modelID)
      if (provider && modelId) book.model = { provider, model: modelId }
    }
    return book
  }

  async function statusMap() {
    const payload = await client.sessionStatus()
    return payload && typeof payload === 'object' && !Array.isArray(payload) ? payload : {}
  }

  async function syncMessages(sessionId) {
    const payload = await client.sessionMessages(sessionId)
    const rows = Array.isArray(payload) ? payload : []
    const book = bookOf(sessionId)
    book.head = rows.length
    book.ids = new Map()
    for (let index = 0; index < rows.length; index += 1) {
      const id = stringOf(rows[index]?.info?.id)
      if (id) book.ids.set(id, index + 1)
    }
    return rows
  }

  async function currentTurnId(sessionId) {
    const attempt = live.attemptOf(sessionId)
    if (attempt) return attempt
    let rows
    try {
      rows = await syncMessages(sessionId)
    } catch {
      return undefined
    }
    for (let index = rows.length - 1; index >= 0; index -= 1) {
      const info = rows[index]?.info
      if (info?.role === 'assistant' && !settledAssistant(info)) return stringOf(info.id)
    }
    return undefined
  }

  function addWatch(sessionId, entry) {
    let entries = bySession.get(sessionId)
    if (!entries) bySession.set(sessionId, entries = new Set())
    entries.add(entry)
  }

  function removeWatch(sessionId, entry) {
    const entries = bySession.get(sessionId)
    if (!entries) return
    entries.delete(entry)
    if (entries.size === 0) bySession.delete(sessionId)
  }

  function broadcast(sessionId, frames) {
    const entries = bySession.get(sessionId)
    if (!entries || entries.size === 0) return
    for (const frame of frames) {
      for (const entry of entries) {
        if (entry.closed) continue
        entry.client.notify(frame.method, { watch_id: entry.id, ...frame.params })
      }
    }
  }

  function broadcastActivity(payload) {
    activity.broadcast(payload)
  }

  /**
   * Emit `history.batch` for settled messages that were not delivered yet.
   *
   * The first run for a session marks the already-committed history as the
   * baseline (a client reads it through `session.history`, never through the
   * watch), so only the triggering message and later settlements are batched.
   * Runs before `live.ended` so a turn that goes idle without a second
   * `message.updated` still delivers its committed message first.
   */
  function deliverSettled(sessionId, rows, triggerId) {
    const book = bookOf(sessionId)
    const baseline = book.baseline !== true
    book.baseline = true
    const frames = []
    for (const row of rows) {
      const info = row?.info
      const id = stringOf(info?.id)
      if (!id || book.emitted.has(id)) continue
      const settled = info.role === 'user' || (info.role === 'assistant' && settledAssistant(info))
      if (!settled) continue
      if (baseline && id !== triggerId) {
        book.emitted.add(id)
        continue
      }
      const message = normalizeMessage(row)
      book.emitted.add(id)
      if (!message) continue
      const cursor = encodeHistoryCursor({ head: book.head, before: book.head })
      const from = book.cursor
      book.cursor = cursor
      frames.push({
        method: 'history.batch',
        params: { session_id: sessionId, ...(from === undefined ? {} : { from }), cursor, messages: [message] },
      })
    }
    if (frames.length > 0) broadcast(sessionId, frames)
  }

  async function flushSettled(sessionId, triggerId) {
    let rows
    try {
      rows = await syncMessages(sessionId)
    } catch {
      return
    }
    deliverSettled(sessionId, rows, triggerId)
  }

  async function finishTurn(sessionId) {
    if (!live.isRunning(sessionId)) return
    const book = bookOf(sessionId)
    let last = book.lastAssistant
    try {
      const rows = await syncMessages(sessionId)
      if (!last) {
        for (let index = rows.length - 1; index >= 0; index -= 1) {
          const info = rows[index]?.info
          if (info?.role === 'assistant') {
            last = info
            break
          }
        }
      }
      // Deliver the committed ending turn before the terminal boundary.
      deliverSettled(sessionId, rows, stringOf(last?.id))
    } catch {
      // A failed re-read still ends the turn so the client is not stuck.
    }
    const committed = Boolean(last?.finish) && !last?.error
    const committedSeq = committed && stringOf(last?.id) ? book.ids.get(last.id) : undefined
    const attempt = live.attemptOf(sessionId) ?? stringOf(last?.id)
    const result = live.end(sessionId, { attempt, committed, committedSeq })
    if (!result.ended) return
    broadcast(sessionId, result.frames)
    approvals.closeSession(sessionId)
    book.lastAssistant = null
    broadcastActivity({ session_id: sessionId, kind: 'turn_ended', committed })
  }

  // -- RPC handlers ---------------------------------------------------------

  async function list(params = {}) {
    const limit = optionalInteger(params, 'limit', { min: 1, max: MAX_HISTORY_LIMIT }) ?? DEFAULT_HISTORY_LIMIT
    const [payload, statuses] = await Promise.all([client.sessionList(), statusMap()])
    const sessions = Array.isArray(payload) ? payload : []
    const items = []
    for (const session of sessions) {
      if (!session || typeof session.id !== 'string' || session.id.length === 0) continue
      updateSessionInfo(session)
      items.push(normalizeSessionSummary(session, {
        directory,
        running: statusRunning(statuses?.[session.id]),
        needsConfirmation: approvals.hasPending(session.id),
      }))
    }
    items.sort((left, right) => (
      right.updated_at_unix_ms - left.updated_at_unix_ms || left.session_id.localeCompare(right.session_id)
    ))
    const inventory = fingerprint(items.map(item => [item.session_id, item.updated_at_unix_ms]))
    let offset = 0
    if (params.cursor !== undefined && params.cursor !== null) {
      const cursor = decodeListCursor(params.cursor)
      if (cursor.inventory !== inventory || cursor.offset > items.length) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
      }
      offset = cursor.offset
    }
    const page = items.slice(offset, offset + limit)
    const nextOffset = offset + limit
    return {
      items: page,
      ...(nextOffset < items.length ? { next_cursor: `oclist:${inventory}:${nextOffset}` } : {}),
      complete: true,
    }
  }

  async function state(params = {}) {
    const sessionId = sessionIdOf(params)
    const statuses = await statusMap()
    if (statusRunning(statuses?.[sessionId])) {
      const turnId = await currentTurnId(sessionId)
      return { state: { running: true, active: true, phase: 'running', ...(turnId ? { turn_id: turnId } : {}) } }
    }
    return { state: { running: false, active: true, phase: 'idle' } }
  }

  async function waitState(params = {}) {
    const sessionId = sessionIdOf(params)
    const statuses = await statusMap()
    return {
      state: {
        active: true,
        running: statusRunning(statuses?.[sessionId]),
        queue_available: false,
        pending_input: approvals.hasPending(sessionId) ? ['approval'] : [],
      },
    }
  }

  async function history(params = {}) {
    const sessionId = sessionIdOf(params)
    const rows = await syncMessages(sessionId)
    const messages = rows.map(normalizeMessage).filter(Boolean)
    return buildHistoryPage({ messages, params })
  }

  async function watch(params = {}, transportClient) {
    const sessionId = sessionIdOf(params)
    const fromSeq = optionalInteger(params, 'from_seq', { min: 0, max: MAX_SAFE })
    const rows = await syncMessages(sessionId)
    const baseline = rows.length
    const entry = watches.open(transportClient, {
      session_id: sessionId,
      from_seq: fromSeq,
      onClose: () => removeWatch(sessionId, entry),
    })
    addWatch(sessionId, entry)
    const openingCursor = encodeHistoryCursor({ head: baseline, before: baseline })
    // The transport has not answered `session.watch` yet; defer the opening
    // frames so the client always receives its watch id first.
    setImmediate(() => {
      if (entry.closed) return
      transportClient.notify('history.batch', {
        watch_id: entry.id,
        session_id: sessionId,
        cursor: openingCursor,
        messages: [],
      })
      if (fromSeq !== undefined && fromSeq !== baseline) {
        transportClient.notify('session.gap', {
          watch_id: entry.id,
          session_id: sessionId,
          reason: 'resume_unavailable',
          latest_seq: baseline,
        })
      }
      for (const frame of live.replay(sessionId)) {
        transportClient.notify(frame.method, { watch_id: entry.id, ...frame.params })
      }
    })
    return { watch_id: entry.id, baseline_seq: baseline, live_epoch: watchEpoch }
  }

  function unwatch(params = {}, transportClient) {
    watches.unwatch(transportClient, requiredString(params.watch_id, 'watch_id'))
    return { ok: true }
  }

  function watchActivity(_params = {}, transportClient) {
    const subscription = activity.subscribe(transportClient)
    return { watch_id: subscription.watch_id }
  }

  function unwatchActivity(params = {}, transportClient) {
    activity.unsubscribe(transportClient, requiredString(params.watch_id, 'watch_id'))
    return { ok: true }
  }

  async function create(params = {}) {
    const cwd = params.cwd
    const workspaceId = params.workspace_id
    if (cwd !== undefined && workspaceId !== undefined) throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    if (cwd !== undefined && cwd !== directory) throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    if (workspaceId !== undefined && workspaceId !== directory) throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    let agent
    if (params.preset !== undefined) {
      if (typeof params.preset !== 'string' || params.preset.length === 0) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
      }
      const agents = await client.agents().catch(() => null)
      if (!Array.isArray(agents) || !agents.some(candidate => candidate?.name === params.preset)) {
        throw rpcError(ERROR.CREATE_PRESET_NOT_FOUND, 'create_preset_not_found')
      }
      agent = params.preset
    }
    const created = await client.sessionCreate({})
    const sessionId = stringOf(created?.id)
    if (!sessionId) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
    updateSessionInfo(created)
    if (agent) bookOf(sessionId).agent = agent
    return { session_id: sessionId, disposition: 'created' }
  }

  async function send(params = {}) {
    const sessionId = sessionIdOf(params)
    const parts = contentParts(params)
    const mode = params.mode ?? 'queue'
    // There is no native steering (or queue) surface in the v1 SDK.
    if (mode !== 'queue') throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    const requestId = requestIdOf(params.request_id)
    if (params.expected_turn !== undefined) {
      if (typeof params.expected_turn !== 'string' || params.expected_turn.length === 0) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
      }
      const statuses = await statusMap()
      const running = statusRunning(statuses?.[sessionId])
      const current = running ? await currentTurnId(sessionId) : undefined
      if (!running || current !== params.expected_turn) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
    }
    const book = bookOf(sessionId)
    const model = await models.sendModel(sessionId, book.model)
    const body = {
      messageID: requestId,
      parts,
      ...(model === undefined ? {} : { model }),
      ...(book.agent === null ? {} : { agent: book.agent }),
    }
    await client.promptAsync(sessionId, body)
    return { outcome: 'accepted', message_id: requestId }
  }

  async function cancel(params = {}) {
    const sessionId = sessionIdOf(params)
    const aborted = await client.abort(sessionId)
    return { outcome: aborted === true ? 'accepted' : 'rejected' }
  }

  async function fork(params = {}) {
    const sessionId = sessionIdOf(params)
    const rows = await syncMessages(sessionId)
    const atSeq = optionalInteger(params, 'at_seq', { min: 1, max: MAX_SAFE })
    let messageId
    if (atSeq !== undefined) {
      if (atSeq > rows.length) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
      messageId = stringOf(rows[atSeq - 1]?.info?.id)
    } else {
      messageId = stringOf(rows[rows.length - 1]?.info?.id)
    }
    if (!messageId) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
    const created = await client.fork(sessionId, { messageID: messageId })
    const forkedId = stringOf(created?.id)
    if (!forkedId) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
    return { session_id: forkedId, parent_session_id: sessionId }
  }

  async function messageReply(params = {}) {
    const sessionId = sessionIdOf(params)
    const submitted = requiredString(params.submitted_message_id, 'submitted_message_id')
    const payload = await client.sessionMessages(sessionId)
    const rows = Array.isArray(payload) ? payload : []
    let match
    for (const row of rows) {
      const info = row?.info
      if (info?.role === 'assistant' && info.parentID === submitted) match = info
    }
    if (match && settledAssistant(match)) {
      const messageId = String(match.id)
      return {
        state: 'committed',
        message_id: messageId,
        source_locator: `oc:msg:${messageId}`,
        projection_id: 'whalerein/opencode/v1',
      }
    }
    if (approvals.hasPending(sessionId)) return { state: 'input_required', kinds: ['approval'] }
    const statuses = await statusMap()
    if (statusRunning(statuses?.[sessionId])) return { state: 'pending' }
    return { state: 'uncertain' }
  }

  // -- Native event pump ----------------------------------------------------

  const sessionQueues = new Map()

  function eventSessionId(type, properties) {
    if (type === 'session.deleted' || type === 'session.status' || type === 'session.idle'
        || type === 'message.part.delta' || type === 'permission.asked' || type === 'permission.replied') {
      return stringOf(properties.sessionID) ?? stringOf(properties.info?.id)
    }
    if (type === 'message.updated') {
      return stringOf(properties.sessionID) ?? stringOf(properties.info?.sessionID)
    }
    if (type === 'message.part.updated') {
      return stringOf(properties.part?.sessionID) ?? stringOf(properties.sessionID)
    }
    return undefined
  }

  function handleEvent({ event } = {}) {
    const type = event?.type
    const properties = event?.properties ?? {}
    const sessionId = eventSessionId(type, properties)
    if (!sessionId) return dispatchEvent(type, properties)
    const previous = sessionQueues.get(sessionId) ?? Promise.resolve()
    const next = previous.catch(() => {}).then(() => dispatchEvent(type, properties))
    sessionQueues.set(sessionId, next)
    void next.finally(() => {
      if (sessionQueues.get(sessionId) === next) sessionQueues.delete(sessionId)
    })
    return next
  }

  async function dispatchEvent(type, properties) {
    switch (type) {
      case 'session.created':
      case 'session.updated': {
        updateSessionInfo(properties.info ?? properties)
        return
      }
      case 'session.deleted': {
        const sessionId = stringOf(properties.sessionID) ?? stringOf(properties.info?.id)
        if (sessionId) forget(sessionId)
        return
      }
      case 'session.status': {
        const sessionId = stringOf(properties.sessionID)
        if (!sessionId) return
        const statusType = properties.status?.type
        // Busy/retry starts the run phase; idle is the authoritative turn end
        // even when no separate `session.idle` event follows.
        if (statusType === 'idle') {
          await finishTurn(sessionId)
          return
        }
        const change = live.status(sessionId, statusType)
        if (change.started) broadcastActivity({ session_id: sessionId, kind: 'turn_started' })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.idle': {
        const sessionId = stringOf(properties.sessionID)
        if (sessionId) await finishTurn(sessionId)
        return
      }
      case 'message.updated': {
        const info = properties.info
        const sessionId = stringOf(properties.sessionID) ?? stringOf(info?.sessionID)
        if (!sessionId || !info) return
        if (info.role === 'assistant') bookOf(sessionId).lastAssistant = info
        const settled = info.role === 'user' || (info.role === 'assistant' && settledAssistant(info))
        if (settled) await flushSettled(sessionId, stringOf(info.id))
        return
      }
      case 'message.part.delta': {
        const sessionId = stringOf(properties.sessionID)
        if (!sessionId || properties.field !== 'text') return
        const text = typeof properties.delta === 'string' ? properties.delta : ''
        if (text.length === 0) return
        const change = live.delta(sessionId, {
          messageID: stringOf(properties.messageID),
          partID: stringOf(properties.partID),
          text,
        })
        if (change.started) broadcastActivity({ session_id: sessionId, kind: 'turn_started' })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'message.part.updated': {
        const sessionId = stringOf(properties.sessionID) ?? stringOf(properties.part?.sessionID)
        if (!sessionId || !properties.part) return
        const change = live.part(sessionId, properties.part)
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'permission.asked': {
        const approval = approvals.asked(properties)
        if (approval) broadcastActivity({ session_id: approval.session_id, kind: 'questions_changed' })
        return
      }
      case 'permission.replied': {
        const sessionId = stringOf(properties.sessionID)
        if (approvals.replied(properties) && sessionId) {
          broadcastActivity({ session_id: sessionId, kind: 'questions_changed' })
        }
        return
      }
      default:
        // Unknown/irrelevant runtime events are ignored per the protocol's
        // forward-compatibility rules.
        return
    }
  }

  function forget(sessionId) {
    const entries = bySession.get(sessionId)
    if (entries) {
      for (const entry of [...entries]) entry.close()
      bySession.delete(sessionId)
    }
    books.delete(sessionId)
    live.forget(sessionId)
    models.forget(sessionId)
    approvals.closeSession(sessionId)
  }

  function close() {
    watches.closeAll()
    activity.close()
    bySession.clear()
    books.clear()
  }

  const methods = {
    'session.list': list,
    'session.state': state,
    'session.wait_state': waitState,
    'session.history': history,
    'session.watch': watch,
    'session.unwatch': unwatch,
    'session.watch_activity': watchActivity,
    'session.unwatch_activity': unwatchActivity,
    'session.create': create,
    'session.send': send,
    'session.cancel': cancel,
    'session.fork': fork,
    'session.message_reply': messageReply,
  }

  return { methods, handleEvent, broadcastActivity, close, forget }
}
