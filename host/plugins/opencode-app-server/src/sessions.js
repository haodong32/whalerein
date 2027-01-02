/**
 * RPC handlers and the OpenCode v2 event pump for one location instance.
 *
 * This module owns the native session lifecycle: inventory and state, history
 * paging, watches and activity watches, create/send/cancel/message_reply, and
 * the mapping from OpenCode v2 events (`session.execution.*`, `session.text.*`,
 * `session.reasoning.*`, `session.step.*`, `permission.*`, `model.updated`) to
 * RFC v1 notifications.
 */

import { randomUUID } from 'node:crypto'
import { readFile, stat } from 'node:fs/promises'
import { basename, isAbsolute } from 'node:path'
import { pathToFileURL } from 'node:url'

import {
  createActivityBook,
  createWatchBook,
  ERROR,
  fingerprint,
  PAGE_BUDGET,
  requiredString,
  rpcError,
  seqCursor,
  sessionIdOf,
} from '@whalerein/app-server-kit'

import { DEFAULT_HISTORY_LIMIT, MAX_HISTORY_LIMIT, SOURCE_PROJECTION } from './constants.js'
import { buildHistoryPage, byteBudgetFor, parseMaxBytes } from './history.js'
import { displayText, isSessionRunning, normalizeMessage, normalizeSessionSummary } from './normalize.js'

const MAX_WATCHES = 64
const MAX_REQUEST_ID_BYTES = 128
const MAX_SAFE = Number.MAX_SAFE_INTEGER
const LIST_CURSOR = /^oclist:([0-9a-f]{64}):(\d{1,9})$/
const OPENCODE_MESSAGE_ID = /^msg_[A-Za-z0-9_-]+$/

function stringOf(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

/**
 * Resolve the directory that owns a native session.
 *
 * OpenCode v2 `Session.Info` and event payloads carry the workspace under
 * `location.directory`; the flat `directory` field is kept for older callers
 * and test fixtures. The plugin's profile/config directory is never a
 * session workspace.
 */
function sessionDirectoryOf(value) {
  const located = value.location?.directory
  if (typeof located === 'string' && located.length > 0) return located
  return stringOf(value.directory)
}

function optionalInteger(params, name, { min, max }) {
  const value = params?.[name]
  if (value === undefined || value === null) return undefined
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

function settledAssistant(message) {
  return Number.isFinite(message?.time?.completed) || typeof message?.finish === 'string'
}

function requestIdOf(value) {
  if (value === undefined || value === null) return undefined
  if (typeof value !== 'string' || value.length === 0 || Buffer.byteLength(value) > MAX_REQUEST_ID_BYTES) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid request_id')
  }
  return value
}

async function buildPromptInput(params) {
  const parts = typeof params.content === 'string'
    ? (params.content.length > 0 ? [{ type: 'text', text: params.content }] : [])
    : params.content
  if (!Array.isArray(parts)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content')
  const attachments = params.attachments === undefined ? [] : params.attachments
  if (!Array.isArray(attachments)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid message content')
  const content = [...parts, ...attachments]
  if (content.length === 0) throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
  const texts = []
  const files = []
  let hasContent = false
  for (const item of content) {
    if (!item || typeof item !== 'object') throw rpcError(ERROR.INVALID_PARAMS, 'unsupported content part')
    if (item.type === 'text' && typeof item.text === 'string') {
      texts.push(item.text)
      if (item.text.trim().length > 0) hasContent = true
      continue
    }
    if (item.type === 'image' && typeof item.data === 'string' && typeof item.mediaType === 'string') {
      const mime = item.mediaType.trim() || 'image/png'
      const name = typeof item.name === 'string' && item.name.trim().length > 0 ? item.name.trim() : 'image'
      files.push({
        uri: `data:${mime};base64,${item.data}`,
        source: { type: 'inline' },
        name,
      })
      hasContent = true
      continue
    }
    if (item.type === 'staged_file' && typeof item.path === 'string') {
      if (!isAbsolute(item.path)) throw rpcError(ERROR.INVALID_PARAMS, 'invalid staged file path')
      const info = await stat(item.path).catch(() => null)
      if (info === null || !info.isFile()) throw rpcError(ERROR.INVALID_PARAMS, 'invalid staged file path')
      const bytes = await readFile(item.path)
      const mime = typeof item.mediaType === 'string' && item.mediaType.trim().length > 0
        ? item.mediaType.trim()
        : 'application/octet-stream'
      const name = typeof item.name === 'string' && item.name.trim().length > 0
        ? item.name.trim()
        : basename(item.path)
      files.push({
        uri: `data:${mime};base64,${bytes.toString('base64')}`,
        source: { type: 'inline' },
        name,
      })
      hasContent = true
      continue
    }
    if (item.type === 'remote_ref' && typeof item.path === 'string') {
      if (!isAbsolute(item.path) || /[\u0000-\u001f\u007f-\u009f"]/u.test(item.path)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid remote reference path')
      }
      if (item.kind !== 'file' && item.kind !== 'directory') {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid remote reference kind')
      }
      if (item.kind === 'directory') {
        const display = `${item.path}/`
        texts.push(/\s/u.test(display) ? `@"${display}"` : `@${display}`)
      } else {
        const uri = pathToFileURL(item.path).href
        files.push({ uri, source: { type: 'uri', uri }, name: basename(item.path) })
      }
      hasContent = true
      continue
    }
    throw rpcError(ERROR.INVALID_PARAMS, 'unsupported content part')
  }
  if (!hasContent) throw rpcError(ERROR.INVALID_PARAMS, 'empty message content')
  return { text: texts.join('\n'), files }
}

function decodeListCursor(value) {
  if (typeof value !== 'string') throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  const match = LIST_CURSOR.exec(value)
  if (!match) throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  return { inventory: match[1], offset: Number(match[2]) }
}

function blockIdOf(prefix, ordinal) {
  const index = Number.isSafeInteger(ordinal) && ordinal >= 0 ? ordinal : 0
  return `${prefix}:${index}`
}

/**
 * Create the session layer for one OpenCode v2 location instance.
 *
 * @param {object} options
 * @param {object} options.client wrapped OpenCode v2 client
 * @param {object} options.live live tracker
 * @param {object} options.approvals approval bridge
 * @param {object} options.models model bridge
 */
export function createSessions({
  client, live, approvals, models, questions, workspaceImages = null,
} = {}) {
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
        nativeToClient: new Map(),
        clientToNative: new Map(),
        cursor: undefined,
        emitted: new Set(),
        baseline: false,
        lastAssistantId: null,
        lastOutcome: null,
        title: '',
        directory: undefined,
      }
      books.set(sessionId, book)
    }
    return book
  }

  function updateSessionInfo(value, fallbackDirectory) {
    if (!value || typeof value !== 'object') return undefined
    const id = stringOf(value.id) ?? stringOf(value.sessionID)
    if (!id) return undefined
    const book = bookOf(id)
    if (typeof value.title === 'string') book.title = value.title
    const resolvedDirectory = sessionDirectoryOf(value) ?? stringOf(fallbackDirectory)
    if (resolvedDirectory) book.directory = resolvedDirectory
    return book
  }

  /**
   * Workspace root for relative Markdown image promotion. Prefer the
   * directory captured from list/create/events; if a watch or history read
   * happens first, resolve the native session instead of guessing a root.
   * An unknown workspace returns undefined so only explicit absolute images
   * promote and relative paths never resolve against the plugin profile dir.
   */
  async function resolveWorkspaceRoot(sessionId) {
    const book = bookOf(sessionId)
    const known = stringOf(book.directory)
    if (known) return known
    try {
      updateSessionInfo(await client.sessionGet(sessionId))
    } catch {
      // The native session could not be resolved; keep the workspace unknown.
    }
    return stringOf(book.directory)
  }

  async function syncMessages(sessionId) {
    const raw = await client.sessionContext(sessionId)
    const rows = Array.isArray(raw) ? raw : []
    const normalized = []
    const book = bookOf(sessionId)
    book.ids = new Map()
    for (const row of rows) {
      const msg = normalizeMessage(row)
      if (!msg) continue
      if (msg.role === 'user') {
        const deliveryId = book.nativeToClient.get(msg.message_id)
        if (deliveryId) msg.delivery_id = deliveryId
      }
      normalized.push({ raw: row, message: msg })
      book.ids.set(msg.message_id, normalized.length)
    }
    book.head = normalized.length
    return normalized
  }

  async function currentTurnId(sessionId) {
    const attempt = live.attemptOf(sessionId)
    if (attempt) return attempt
    let entries
    try {
      entries = await syncMessages(sessionId)
    } catch {
      return undefined
    }
    for (let index = entries.length - 1; index >= 0; index -= 1) {
      const raw = entries[index].raw
      if (raw?.type === 'assistant' && !settledAssistant(raw)) return stringOf(raw.id)
    }
    return bookOf(sessionId).lastAssistantId ?? undefined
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
    // Deliver each watch's frame set as one connection-ordered unit. RFC v1
    // §10.3 requires a watch's `live.ended` to immediately precede its own
    // `run_phase:false`; iterating frames first would split a two-frame turn
    // boundary across every watch (ended(w1), ended(w2), run_phase(w1), ...).
    for (const entry of entries) {
      for (const frame of frames) {
        if (entry.closed) continue
        entry.client.notify(frame.method, { watch_id: entry.id, ...frame.params })
      }
    }
  }

  function notifyQuestionsChanged(sessionId) {
    if (!sessionId) return
    broadcast(sessionId, [{ method: 'questions.changed', params: { session_id: sessionId } }])
    broadcastActivity({ session_id: sessionId, kind: 'questions_changed' })
  }

  function broadcastActivity(payload) {
    activity.broadcast(payload)
  }

  async function deliverSettled(sessionId, entries, triggerId) {
    const book = bookOf(sessionId)
    const baseline = book.baseline !== true
    book.baseline = true
    const frames = []
    for (const { raw, message } of entries) {
      const id = message.message_id
      if (!id || book.emitted.has(id)) continue
      const settled = raw.type !== 'assistant' || settledAssistant(raw)
      if (!settled) continue
      if (baseline && id !== triggerId) {
        book.emitted.add(id)
        continue
      }
      book.emitted.add(id)
      const seq = book.ids.get(id) ?? book.head
      const cursor = seqCursor(seq)
      const from = book.cursor
      book.cursor = cursor
      let delivered = message
      if (workspaceImages) {
        const workspaceRoot = await resolveWorkspaceRoot(sessionId)
        const [promoted] = await workspaceImages.promoteMessages([message], sessionId, workspaceRoot, {
          maxSerializedBytes: PAGE_BUDGET - 2048,
        })
        delivered = promoted
      }
      frames.push({
        method: 'history.batch',
        params: { session_id: sessionId, ...(from === undefined ? {} : { from }), cursor, messages: [delivered] },
      })
    }
    if (frames.length > 0) broadcast(sessionId, frames)
  }

  async function flushSettled(sessionId, triggerId) {
    let entries
    try {
      entries = await syncMessages(sessionId)
    } catch {
      return
    }
    await deliverSettled(sessionId, entries, triggerId)
  }

  async function finishTurn(sessionId, outcome) {
    if (!live.isRunning(sessionId)) return
    const book = bookOf(sessionId)
    let lastRaw
    try {
      const entries = await syncMessages(sessionId)
      for (let index = entries.length - 1; index >= 0; index -= 1) {
        if (entries[index].raw?.type === 'assistant') {
          lastRaw = entries[index].raw
          break
        }
      }
      await deliverSettled(sessionId, entries, stringOf(lastRaw?.id) ?? book.lastAssistantId ?? undefined)
    } catch {
      // A failed re-read still ends the turn so the client is not stuck.
    }
    const effectiveOutcome = outcome ?? book.lastOutcome
    const committed = effectiveOutcome !== 'failed'
      && effectiveOutcome !== 'interrupted'
      && Boolean(lastRaw && settledAssistant(lastRaw) && !lastRaw.error)
    const lastId = stringOf(lastRaw?.id) ?? book.lastAssistantId ?? undefined
    const committedSeq = committed && lastId ? book.ids.get(lastId) : undefined
    const attempt = live.attemptOf(sessionId) ?? lastId
    const result = live.end(sessionId, { attempt, committed, committedSeq })
    if (!result.ended) return
    broadcast(sessionId, result.frames)
    approvals.closeSession(sessionId)
    book.lastAssistantId = null
    book.lastOutcome = null
    broadcastActivity({ session_id: sessionId, kind: 'turn_ended', committed })
  }

  // -- RPC handlers ---------------------------------------------------------

  async function list(params = {}) {
    const limit = optionalInteger(params, 'limit', { min: 1, max: MAX_HISTORY_LIMIT }) ?? DEFAULT_HISTORY_LIMIT
    const listing = typeof client.sessionListInventory === 'function'
      ? await client.sessionListInventory()
      : { items: await client.sessionList(), complete: true }
    const sessions = Array.isArray(listing?.items) ? listing.items : []
    const complete = listing?.complete !== false
    const items = []
    const fallbackDirectory = stringOf(client.directory)
    for (const session of Array.isArray(sessions) ? sessions : []) {
      if (!session || typeof session.id !== 'string' || session.id.length === 0) continue
      updateSessionInfo(session)
      items.push(normalizeSessionSummary(session, {
        directory: fallbackDirectory,
        running: live.isRunning(session.id) || isSessionRunning(session),
        needsConfirmation: approvals.hasPending(session.id) || (questions?.hasOpen(session.id) ?? false),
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
      complete,
    }
  }

  async function state(params = {}) {
    const sessionId = sessionIdOf(params)
    const session = await client.sessionGet(sessionId)
    const running = live.isRunning(sessionId) || isSessionRunning(session)
    if (running) {
      const turnId = await currentTurnId(sessionId)
      return { state: { running: true, active: true, phase: 'running', ...(turnId ? { turn_id: turnId } : {}) } }
    }
    return { state: { running: false, active: true, phase: 'idle' } }
  }

  async function waitState(params = {}) {
    const sessionId = sessionIdOf(params)
    const [session] = await Promise.all([
      client.sessionGet(sessionId),
      approvals.hydrate(sessionId),
      questions?.hydrate(sessionId),
    ])
    const running = live.isRunning(sessionId) || isSessionRunning(session)
    const pendingInput = []
    if (approvals.hasPending(sessionId)) pendingInput.push('approval')
    if (questions?.hasOpen(sessionId)) pendingInput.push('question')
    return {
      state: {
        active: true,
        running,
        queue_available: false,
        pending_input: pendingInput,
      },
    }
  }

  async function history(params = {}, transportClient) {
    const sessionId = sessionIdOf(params)
    const entries = await syncMessages(sessionId)
    const messages = entries.map(entry => entry.message)
    const page = buildHistoryPage({ messages, params })
    if (workspaceImages) {
      const workspaceRoot = await resolveWorkspaceRoot(sessionId)
      const callerBudget = byteBudgetFor(parseMaxBytes(params.max_bytes))
      const promotionBudget = Number.isFinite(callerBudget)
        ? Math.min(PAGE_BUDGET - 2048, callerBudget)
        : PAGE_BUDGET - 2048
      page.messages = await workspaceImages.promoteMessages(page.messages, sessionId, workspaceRoot, {
        maxSerializedBytes: promotionBudget,
        signal: transportClient?.signal,
      })
    }
    return page
  }

  async function watch(params = {}, transportClient) {
    const sessionId = sessionIdOf(params)
    const fromSeq = optionalInteger(params, 'from_seq', { min: 0, max: MAX_SAFE })
    if (transportClient?.signal?.aborted) throw rpcError(ERROR.UNAVAILABLE, 'client disconnected')
    // Snapshot messages, register the watch, and emit its opening batch in one
    // per-session event-queue task. No message/turn event can be marked
    // emitted or broadcast between the snapshot and registration, and no
    // event frame can overtake the opening cursor. Approval/question hydration
    // stays outside the queue so a slow native list call never blocks events;
    // any event arriving during hydration is broadcast to the now-registered
    // watch right after its opening batch.
    const result = await enqueueSession(sessionId, async () => {
      const entries = await syncMessages(sessionId)
      if (transportClient?.signal?.aborted) throw rpcError(ERROR.UNAVAILABLE, 'client disconnected')
      const baseline = entries.length
      const entry = watches.open(transportClient, {
        session_id: sessionId,
        from_seq: fromSeq,
        onClose: () => removeWatch(sessionId, entry),
      })
      addWatch(sessionId, entry)
      if (!entry.closed) {
        transportClient.notify('history.batch', {
          watch_id: entry.id,
          session_id: sessionId,
          cursor: seqCursor(baseline),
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
      }
      return { watch_id: entry.id, baseline_seq: baseline, live_epoch: watchEpoch }
    })
    try {
      await Promise.all([
        approvals.hydrate(sessionId),
        questions?.hydrate(sessionId),
      ])
    } catch (error) {
      watches.unwatch(transportClient, result.watch_id)
      throw error
    }
    return result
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
    const targetDir = cwd ?? workspaceId
    if (targetDir !== undefined) {
      if (typeof targetDir !== 'string' || targetDir.length === 0) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
      }
      if (typeof client.hasDirectory === 'function'
        ? !client.hasDirectory(targetDir)
        : targetDir !== stringOf(client.directory)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
      }
    }
    let agentId
    if (params.preset !== undefined) {
      if (typeof params.preset !== 'string' || params.preset.length === 0) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
      }
      const listAgents = typeof client.agentListFor === 'function'
        ? () => client.agentListFor(targetDir)
        : () => client.agentList()
      const agents = await listAgents().catch(() => null)
      const match = Array.isArray(agents)
        ? agents.find(candidate => candidate?.id === params.preset || candidate?.name === params.preset)
        : undefined
      if (!match) throw rpcError(ERROR.CREATE_PRESET_NOT_FOUND, 'create_preset_not_found')
      agentId = stringOf(match.id) ?? params.preset
    }
    const created = await client.sessionCreate({}, targetDir === undefined ? undefined : { cwd: targetDir })
    const sessionId = stringOf(created?.id)
    if (!sessionId) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
    updateSessionInfo(created, targetDir ?? stringOf(client.directory))
    if (agentId) await client.sessionSwitchAgent(sessionId, agentId)
    return { session_id: sessionId, disposition: 'created' }
  }

  async function assertExpectedTurn(sessionId, expectedTurn) {
    if (expectedTurn === undefined) return
    if (typeof expectedTurn !== 'string' || expectedTurn.length === 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    }
    const session = await client.sessionGet(sessionId)
    const running = live.isRunning(sessionId) || isSessionRunning(session)
    const current = running ? await currentTurnId(sessionId) : undefined
    if (!running || current !== expectedTurn) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
  }

  async function send(params = {}) {
    const sessionId = sessionIdOf(params)
    const { text, files } = await buildPromptInput(params)
    const mode = params.mode ?? 'queue'
    if (mode !== 'queue' && mode !== 'steer') throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    const requestedId = requestIdOf(params.client_request_id) ?? requestIdOf(params.request_id)
    await assertExpectedTurn(sessionId, params.expected_turn)
    const body = {
      text,
      ...(files.length > 0 ? { files } : {}),
      ...(mode === 'steer' ? { delivery: 'steer' } : {}),
    }
    if (requestedId && OPENCODE_MESSAGE_ID.test(requestedId)) body.id = requestedId
    const res = await client.sessionPrompt(sessionId, body)
    const nativeId = stringOf(res?.id)
    if (nativeId && requestedId) {
      const book = bookOf(sessionId)
      book.nativeToClient.set(nativeId, requestedId)
      book.clientToNative.set(requestedId, nativeId)
    }
    const messageId = nativeId ?? requestedId ?? `msg_${randomUUID().replace(/-/g, '')}`
    return { outcome: 'accepted', message_id: messageId }
  }

  async function listCommands(params = {}) {
    const sessionId = params.session_id === undefined ? undefined : sessionIdOf(params)
    if (sessionId !== undefined) await client.sessionGet(sessionId)
    const [rawCommands, rawSkills] = await Promise.all([
      sessionId ? client.commandListForSession(sessionId) : client.commandList(),
      sessionId ? client.skillListForSession(sessionId) : client.skillList(),
    ])
    const entries = []
    const seen = new Set()
    for (const skill of rawSkills) {
      const name = (stringOf(skill?.name) ?? '').trim().replace(/^\/+/, '')
      if (!name) continue
      const key = `skill:${name.toLowerCase()}`
      if (seen.has(key)) continue
      seen.add(key)
      entries.push({
        id: `skill:${stringOf(skill.id) ?? name}`,
        triggerName: name,
        description: displayText(skill.description, 200),
        kind: 'skill',
        instant: false,
      })
    }
    for (const cmd of rawCommands) {
      const name = (stringOf(cmd?.name) ?? '').trim().replace(/^\/+/, '')
      if (!name) continue
      const key = `command:${name.toLowerCase()}`
      if (seen.has(key)) continue
      seen.add(key)
      entries.push({
        id: `command:${name}`,
        triggerName: name,
        description: displayText(cmd.description, 200),
        kind: 'command',
        instant: false,
      })
    }
    entries.sort((a, b) => a.triggerName.localeCompare(b.triggerName) || a.id.localeCompare(b.id))
    return { entries }
  }

  async function cancel(params = {}) {
    const sessionId = sessionIdOf(params)
    await assertExpectedTurn(sessionId, params.expected_turn)
    await client.sessionInterrupt(sessionId)
    return { outcome: 'accepted' }
  }

  async function messageReply(params = {}) {
    const sessionId = sessionIdOf(params)
    const submitted = requiredString(params.submitted_message_id, 'submitted_message_id')
    const [rawMessages, session] = await Promise.all([
      client.sessionContext(sessionId),
      client.sessionGet(sessionId),
      approvals.hydrate(sessionId),
      questions?.hydrate(sessionId),
    ])
    const rows = Array.isArray(rawMessages) ? rawMessages : []
    const nativeSubmitted = bookOf(sessionId).clientToNative.get(submitted) ?? submitted
    const userIndex = rows.findIndex(row => row?.type === 'user' && row.id === nativeSubmitted)
    let match
    if (userIndex >= 0) {
      for (let index = userIndex + 1; index < rows.length; index += 1) {
        const row = rows[index]
        if (row?.type === 'user') break
        if (row?.type === 'assistant') match = row
      }
    }
    if (match && settledAssistant(match)) {
      const messageId = String(match.id)
      return {
        state: 'committed',
        message_id: messageId,
        source_locator: `oc:msg:${messageId}`,
        projection_id: SOURCE_PROJECTION,
      }
    }
    const pendingKinds = []
    if (approvals.hasPending(sessionId)) pendingKinds.push('approval')
    if (questions?.hasOpen(sessionId)) pendingKinds.push('question')
    if (pendingKinds.length > 0) return { state: 'input_required', kinds: pendingKinds }
    if (live.isRunning(sessionId) || isSessionRunning(session)) return { state: 'pending' }
    return { state: 'uncertain' }
  }

  // -- Native OpenCode v2 event pump ----------------------------------------

  const sessionQueues = new Map()

  function eventSessionId(data) {
    return stringOf(data?.sessionID) ?? stringOf(data?.id)
  }

  function enqueueSession(sessionId, task) {
    const previous = sessionQueues.get(sessionId) ?? Promise.resolve()
    const next = previous.catch(() => {}).then(task)
    sessionQueues.set(sessionId, next)
    const release = () => {
      if (sessionQueues.get(sessionId) === next) sessionQueues.delete(sessionId)
    }
    void next.then(release, release)
    return next
  }

  function handleEvent(event = {}, workspaceDir) {
    const type = event?.type
    const data = event?.data ?? {}
    const eventDirectory = stringOf(event?.location?.directory) ?? stringOf(workspaceDir)
    const sessionId = type && (type.startsWith('session.') || type.startsWith('permission.'))
      ? eventSessionId(data)
      : undefined
    if (!sessionId) return dispatchEvent(type, data, eventDirectory)
    return enqueueSession(sessionId, () => dispatchEvent(type, data, eventDirectory))
  }

  async function dispatchEvent(type, data, eventDirectory) {
    if (typeof type === 'string' && type.startsWith('session.') && eventDirectory) {
      const sessionId = eventSessionId(data)
      if (sessionId) updateSessionInfo({ sessionID: sessionId }, eventDirectory)
    }
    switch (type) {
      case 'session.created':
      case 'session.renamed':
      case 'session.moved': {
        updateSessionInfo(data, eventDirectory)
        return
      }
      case 'session.deleted': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) forget(sessionId)
        return
      }
      case 'session.execution.started': {
        const sessionId = stringOf(data.sessionID)
        if (!sessionId) return
        const change = live.start(sessionId)
        if (change.started) broadcastActivity({ session_id: sessionId, kind: 'turn_started' })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.step.started': {
        const sessionId = stringOf(data.sessionID)
        const assistantId = stringOf(data.assistantMessageID)
        if (sessionId && assistantId) bookOf(sessionId).lastAssistantId = assistantId
        return
      }
      case 'session.text.delta': {
        const sessionId = stringOf(data.sessionID)
        if (!sessionId) return
        const change = live.delta(sessionId, {
          messageID: stringOf(data.assistantMessageID),
          blockID: blockIdOf('text', data.ordinal),
          kind: 'text',
          text: data.delta,
        })
        if (change.started) broadcastActivity({ session_id: sessionId, kind: 'turn_started' })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.text.ended': {
        const sessionId = stringOf(data.sessionID)
        if (!sessionId) return
        const change = live.reconcile(sessionId, {
          messageID: stringOf(data.assistantMessageID),
          blockID: blockIdOf('text', data.ordinal),
          kind: 'text',
          text: data.text,
        })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.reasoning.delta': {
        const sessionId = stringOf(data.sessionID)
        if (!sessionId) return
        const change = live.delta(sessionId, {
          messageID: stringOf(data.assistantMessageID),
          blockID: blockIdOf('reasoning', data.ordinal),
          kind: 'reasoning',
          text: data.delta,
        })
        if (change.started) broadcastActivity({ session_id: sessionId, kind: 'turn_started' })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.reasoning.ended': {
        const sessionId = stringOf(data.sessionID)
        if (!sessionId) return
        const change = live.reconcile(sessionId, {
          messageID: stringOf(data.assistantMessageID),
          blockID: blockIdOf('reasoning', data.ordinal),
          kind: 'reasoning',
          text: data.text,
        })
        if (change.frames.length > 0) broadcast(sessionId, change.frames)
        return
      }
      case 'session.inbox.delivered': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) await flushSettled(sessionId, stringOf(data.inboxID))
        return
      }
      case 'session.step.ended':
      case 'session.step.failed': {
        const sessionId = stringOf(data.sessionID)
        const assistantId = stringOf(data.assistantMessageID)
        if (sessionId && assistantId) {
          bookOf(sessionId).lastAssistantId = assistantId
          await flushSettled(sessionId, assistantId)
        }
        return
      }
      case 'session.execution.succeeded': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) {
          bookOf(sessionId).lastOutcome = 'succeeded'
          await finishTurn(sessionId, 'succeeded')
        }
        return
      }
      case 'session.execution.failed': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) {
          bookOf(sessionId).lastOutcome = 'failed'
          await finishTurn(sessionId, 'failed')
        }
        return
      }
      case 'session.execution.interrupted': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) {
          bookOf(sessionId).lastOutcome = 'interrupted'
          await finishTurn(sessionId, 'interrupted')
        }
        return
      }
      case 'session.idle': {
        const sessionId = stringOf(data.sessionID)
        if (sessionId) await finishTurn(sessionId)
        return
      }
      case 'permission.asked': {
        const approval = approvals.asked(data)
        if (approval) broadcastActivity({ session_id: approval.session_id, kind: 'questions_changed' })
        return
      }
      case 'permission.replied': {
        const sessionId = stringOf(data.sessionID)
        if (approvals.replied(data) && sessionId) {
          broadcastActivity({ session_id: sessionId, kind: 'questions_changed' })
        }
        return
      }
      case 'form.created': {
        questions?.created(data)
        return
      }
      case 'form.replied': {
        questions?.replied(data)
        return
      }
      case 'form.cancelled': {
        questions?.cancelled(data)
        return
      }
      case 'model.updated':
      case 'provider.updated': {
        models.invalidateCatalog()
        return
      }
      default:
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
    approvals.closeSession(sessionId)
    questions?.closeSession?.(sessionId)
  }

  /**
   * Tell every open watch that the shared native event stream was interrupted
   * and re-established, so clients resynchronize committed history and live
   * previews instead of assuming the frames they missed never happened.
   */
  function notifyEventStreamGap(reason = 'native_watch_unavailable') {
    let notified = 0
    for (const [sessionId, entries] of bySession) {
      const book = books.get(sessionId)
      const latest = Number.isSafeInteger(book?.head) ? book.head : undefined
      for (const entry of entries) {
        if (entry.closed) continue
        entry.client.notify('session.gap', {
          watch_id: entry.id,
          session_id: sessionId,
          reason,
          ...(latest === undefined ? {} : { latest_seq: latest }),
        })
        notified += 1
      }
    }
    return notified
  }

  /**
   * Reconcile bridge state after the native event stream recovered from an
   * unexpected gap: notify open watches, then re-hydrate approvals and
   * questions for sessions the plugin is observing so events missed while the
   * stream was down (native resolutions, new asks/forms) are caught up.
   */
  async function reconcileAfterEventStreamGap(reason = 'native_watch_unavailable') {
    const sessionIds = new Set()
    for (const [sessionId, entries] of bySession) {
      if ([...entries].some(entry => !entry.closed)) sessionIds.add(sessionId)
    }
    for (const sessionId of approvals?.pendingSessions?.() ?? []) sessionIds.add(sessionId)
    for (const sessionId of questions?.openSessionIds?.() ?? []) sessionIds.add(sessionId)
    const notified = notifyEventStreamGap(reason)
    await Promise.allSettled([...sessionIds].map(async sessionId => {
      await approvals?.hydrate?.(sessionId)
      await questions?.hydrate?.(sessionId)
    }))
    return notified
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
    'session.message_reply': messageReply,
    'commands.list': listCommands,
  }

  return {
    methods,
    handleEvent,
    broadcastActivity,
    notifyQuestionsChanged,
    notifyEventStreamGap,
    reconcileAfterEventStreamGap,
    close,
    forget,
  }
}
