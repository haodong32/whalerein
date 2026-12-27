import { randomUUID } from 'node:crypto'
import { setTimeout as sleep } from 'node:timers/promises'

import { combineAndRestore } from './combined-signal.js'
import { ERROR, rpcError } from './constants.js'
import {
  callSignal, cursorFor, fingerprint, readCursor, requiredString, sessionIdOf,
} from './session-values.js'

const INLINE_DETAIL_BYTES = 2 * 1024 * 1024
const DETAIL_CHUNK_BYTES = 4 * 1024 * 1024

function validateAnswer(questions, value, preserveNativeSelection) {
  const answers = value?.answers
  if (!Array.isArray(answers) || answers.length !== questions.length) {
    throw rpcError(ERROR.INVALID_PARAMS, 'answer must cover every question')
  }
  const byId = new Map(questions.map(question => [question.id, question]))
  const seen = new Set()
  // Native consumers receive the submitted batch and label order unchanged.
  return {
    answers: answers.map(answer => {
      const question = byId.get(answer?.id)
      if (!question || typeof answer.id !== 'string' || seen.has(answer.id) ||
          !Array.isArray(answer.selected) || !answer.selected.every(label => typeof label === 'string') ||
          (answer.custom !== undefined && typeof answer.custom !== 'string')) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
      }
      seen.add(answer.id)
      const offered = new Set((question.options ?? []).map(option => option.label))
      const approval = question.intent?.kind === 'approval'
      const invalidSelection = new Set(answer.selected).size !== answer.selected.length ||
        (question.multiSelect !== true && answer.selected.length > 1) ||
        answer.selected.some(label => !offered.has(label))
      // The Host retains the native provider's selection semantics for
      // ordinary questions. Approval decisions still require one offered
      // label and must never substitute free text for an explicit choice.
      if (((!preserveNativeSelection || approval) && invalidSelection) ||
          (approval && (answer.selected.length !== 1 || answer.custom !== undefined))) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid question selection')
      }
      return { id: answer.id, selected: answer.selected, ...(answer.custom === undefined ? {} : { custom: answer.custom }) }
    }),
  }
}

function nativeCancellation() {
  const error = new Error('The user dismissed the question')
  error.name = 'UserQuestionError'
  error.code = 'ASK_CANCELLED'
  return error
}

export function createQuestions(ctx, controller, onChanged) {
  const service = ctx.get?.('userQuestions') ?? ctx.userQuestions
  const agents = ctx.get?.('agents') ?? ctx.agents
  const hasRoots = typeof agents?.roots === 'function'
  const hasList = typeof agents?.list === 'function'
  if (typeof service?.answer !== 'function' || typeof service.attachWait !== 'function' ||
      typeof agents?.get !== 'function' || (!hasRoots && !hasList) ||
      typeof controller?.projections !== 'function' || typeof ctx.on !== 'function') {
    return { hasOpen: () => false, hasPendingConfirmation: async () => false, methods: {}, close() {} }
  }

  const open = new Map()
  const timedOut = new WeakMap()
  const inventories = new Map()
  const pendingAnswers = new WeakMap()
  const owners = new WeakMap()
  let nextOwnerVersion = 1
  const epoch = randomUUID()
  let closed = false
  let nextOrder = 0

  function listRoots() {
    if (hasRoots) return agents.roots()
    return agents.list().filter(agent => {
      const origin = agent?.session?.header?.origin
      return origin !== 'subagent' && origin !== 'side'
    })
  }

  function isRoot(agent) {
    if (!agent || agents.get(agent.id) !== agent) return false
    if (hasRoots) return agents.roots().includes(agent)
    return agent.session?.header?.origin !== 'subagent'
  }

  function ownerId(agent) {
    if (!isRoot(agent)) return null
    if (!owners.has(agent)) {
      owners.set(agent, { guard: randomUUID(), version: nextOwnerVersion })
      nextOwnerVersion += 2
    }
    return owners.get(agent)
  }

  function owns(record) {
    return isRoot(record.agent) && record.agent.session === record.session && !record.signal?.aborted
  }

  function item(sessionId, callId, state, questions, owner, id) {
    const questionId = id ?? cursorFor(['continued', sessionId, callId])
    return {
      question_id: questionId,
      session_id: sessionId,
      call_id: callId,
      source_epoch: epoch,
      answerable: owner !== null && state !== 'reply_queued',
      guard: fingerprint([epoch, questionId, state, questions, owner]),
      // A continued question retains its public ID across native root
      // replacement. Reserve both phases before allocating the next owner.
      version: (owner?.version ?? 1) + Number(state === 'reply_queued'),
      state,
      questions,
    }
  }

  // Keep the local provider active while a remote client may answer. Removing
  // the plugin detaches the broker and lets the original local request continue.
  const dispose = ctx.on('user-questions/request', async (request, next) => {
    if (closed || !isRoot(request?.agent) || request.signal?.aborted || !Array.isArray(request.questions)) return next()
    const agent = request.agent
    const session = agent.session
    const sessionId = String(session.id)
    const id = randomUUID()
    const callId = request.wait?.callId ?? id
    const signal = request.signal
    const local = new AbortController()
    const remote = Promise.withResolvers()
    const stop = Promise.withResolvers()
    const completion = Promise.withResolvers()
    const { restore: restoreSignal } = combineAndRestore(request, signal, local.signal)
    const record = {
      agent, session, signal, timed: request.wait?.timed === true,
      order: ++nextOrder,
      item: item(sessionId, callId, 'open', request.questions, id, id),
      remote, stop, completion, busy: false,
    }
    open.set(id, record)
    onChanged?.(sessionId)
    const abort = () => stop.resolve({ kind: 'abort', error: signal.reason })
    signal?.addEventListener('abort', abort, { once: true })
    const runLocal = Promise.resolve().then(next)
    const localResult = runLocal.then(
      answer => ({ kind: 'local', answer }),
      error => error?.code === 'NO_PROVIDER' ? stop.promise : { kind: 'error', error },
    )
    // Restore rides the local handler's settlement, not this hook's return.
    void runLocal.then(restoreSignal, restoreSignal)
    try {
      const result = await Promise.race([localResult, remote.promise, stop.promise])
      completion.resolve(result.kind)
      if (result.kind === 'detach') return await runLocal
      if (result.error) throw result.error
      return result.answer
    } catch (error) {
      const reason = signal?.aborted ? signal.reason : error
      if (record.timed && reason?.code === 'ASK_TIMED_OUT') {
        // The foreground handle retires on timeout, but the same native call
        // keeps its position when the durable projection makes it continuable.
        let positions = timedOut.get(session)
        if (!positions) timedOut.set(session, positions = new Map())
        positions.set(callId, record.order)
      }
      throw error
    } finally {
      open.delete(id)
      onChanged?.(sessionId)
      signal?.removeEventListener('abort', abort)
      local.abort()
    }
  }, { global: true, prepend: true })

  async function projected(sessionId, signal) {
    const value = await controller.projections({ sessionId }, signal)
    if (value === null) throw rpcError(ERROR.NOT_FOUND, 'session not found')
    if (value?.kind !== 'sequenced' || !value.values?.userQuestions) {
      throw rpcError(ERROR.UNAVAILABLE, 'question projection unavailable')
    }
    return value.values.userQuestions
  }

  async function listSession(sessionId, signal, normalizeAdmission = false, onlyId) {
    const previousSession = agents.get(sessionId)?.session
    const observedTimeouts = new Map(timedOut.get(previousSession))
    const view = await projected(sessionId, signal)
    const captures = [...open.values()].filter(record => record.item.session_id === sessionId && owns(record))
    const agent = agents.get(sessionId)
    const owner = ownerId(agent)
    const positions = timedOut.get(agent?.session)
    if (positions && agent.session === previousSession) {
      const activeCalls = new Set(view.active.map(question => question.callId))
      for (const [callId, order] of observedTimeouts) {
        if (!activeCalls.has(callId) && positions.get(callId) === order) positions.delete(callId)
      }
    }
    const queued = normalizeAdmission && owner !== null
      ? new Set([...agent.inbox.nextTurn, ...agent.inbox.nextStep]
        .filter(message => message.source?.kind === 'user-question-reply')
        .map(message => message.source.callId))
      : new Set()
    const entries = captures
      .filter(record => onlyId === undefined || record.item.question_id === onlyId)
      .map(record => ({ order: record.order, value: record.item }))
    const calls = new Set(captures.map(record => record.item.call_id))
    // Projection order is already stable. Calls carried into this runtime
    // have no capture position and precede fresh local captures.
    let order = 0
    for (const question of view.active) {
      if (calls.has(question.callId)) continue
      if (question.state === 'continued') {
        order = Math.max(order, positions?.get(question.callId) ?? 0)
        const id = cursorFor(['continued', sessionId, question.callId])
        if (onlyId !== undefined && id !== onlyId) continue
        const state = queued.has(question.callId) ? 'reply_queued' : question.state
        entries.push({ order, value: item(sessionId, question.callId, state, question.questions, owner, id) })
      }
    }
    return entries.sort((left, right) => left.order - right.order).map(entry => entry.value)
  }

  // An observation stamp tracks the collection. Answer guards still bind
  // each batch to its live native owner. Retiring an idle collection entry
  // gives its next observation a new epoch so revisions cannot go backwards.
  function stamp(sessionId, items) {
    const signature = fingerprint(items.map(item => [item.question_id, item.guard, item.answerable]))
    const previous = inventories.get(sessionId)
    const current = previous ?? { epoch: randomUUID(), revision: 0, signature: null }
    if (current.signature !== signature) {
      current.revision++
      current.signature = signature
    }
    inventories.delete(sessionId)
    inventories.set(sessionId, current)
    if (inventories.size > 512) inventories.delete(inventories.keys().next().value)
    return { observation_epoch: current.epoch, revision: current.revision }
  }

  async function list(params, client) {
    const normalizeAdmission = params.normalize_admission === true
    let sessionIds
    if (params.session_id !== undefined) {
      sessionIds = [sessionIdOf(params)]
    } else {
      // Only live root Agents (and currently captured open requests) can hold
      // answerable questions. Scanning every cold or migration-required row
      // from controller.list() is O(N) and fails the aggregate inventory if any
      // cold session lacks a sequenced projection.
      sessionIds = [
        ...listRoots().map(agent => String(agent.session.id)),
        ...[...open.values()].filter(owns).map(record => record.item.session_id),
      ]
    }
    const items = []
    for (const sessionId of new Set(sessionIds)) {
      try {
        items.push(...await listSession(sessionId, client.signal, normalizeAdmission))
      } catch (error) {
        if (error?.code === ERROR.NOT_FOUND && params.session_id !== undefined) throw error
        return { availability: 'unavailable', items }
      }
    }
    const observed = stamp(JSON.stringify([params.session_id ?? null, normalizeAdmission]), items)
    return {
      availability: 'available',
      items: params.defer_content === true ? deferContent(items) : items,
      stamp: observed,
    }
  }

  // Chunk only the detail. The ordered inventory and its stamp remain one
  // observation, even when the fields would exceed the local RPC frame.
  function deferContent(items) {
    let remaining = INLINE_DETAIL_BYTES
    return items.map(item => {
      const { questions, ...summary } = item
      const bytes = Buffer.byteLength(JSON.stringify(questions))
      if (bytes <= remaining) {
        remaining -= bytes
        return item
      }
      return {
        ...summary,
        content: {
          serialized_bytes: bytes,
          // Only count bytes guaranteed to appear in the remote protobuf.
          minimum_wire_bytes: questions.reduce((sum, question) =>
            sum + Buffer.byteLength(question.question), 0),
        },
      }
    })
  }

  async function content(params, client) {
    const sessionId = sessionIdOf(params)
    const id = requiredString(params.question_id, 'question_id')
    const guard = requiredString(params.guard, 'guard')
    const offset = params.offset
    if (!Number.isSafeInteger(offset) || offset < 0) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question content offset')
    }
    // Recheck the exact native guard on each chunk. An answer or owner
    // replacement must never splice detail from two source observations.
    // The listing may have requested or omitted admission normalization; both
    // projections carry the same question detail and differ only in whether a
    // queued reply is visible. Match the guard against whichever observation
    // the caller actually listed.
    let current = (await listSession(sessionId, client.signal, true, id))[0]
    if (current?.guard !== guard) {
      current = (await listSession(sessionId, client.signal, false, id))[0]
    }
    if (current?.guard !== guard) {
      throw rpcError(ERROR.GUARD_MISMATCH, 'question guard changed')
    }
    const bytes = Buffer.from(JSON.stringify(current.questions))
    if (offset >= bytes.length) throw rpcError(ERROR.INVALID_PARAMS, 'invalid question content offset')
    return {
      offset,
      serialized_bytes: bytes.length,
      data_base64: bytes.subarray(offset, offset + DETAIL_CHUNK_BYTES).toString('base64'),
    }
  }

  function answerToken(params) {
    const token = requiredString(params.answer_id, 'answer_id')
    if (Buffer.byteLength(token) > 128) throw rpcError(ERROR.INVALID_PARAMS, 'answer id is too long')
    return token
  }

  function abortAnswer(params, client) {
    const token = answerToken(params)
    const controller = pendingAnswers.get(client)?.get(token)
    if (!controller || controller.signal.aborted) return { outcome: 'not_pending' }
    controller.abort()
    return { outcome: 'cancelled' }
  }

  async function resolve(params, client, cancel) {
    const id = requiredString(params.question_id, 'question_id')
    const guard = requiredString(params.guard, 'guard')
    if (params.admission_receipt !== undefined && typeof params.admission_receipt !== 'boolean') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid admission receipt preference')
    }
    const preserveNativeSelection = params.preserve_native_selection === true
    const record = open.get(id)
    if (record) {
      if (!owns(record) || record.busy) return { outcome: 'already_resolved' }
      if (guard !== record.item.guard) throw rpcError(ERROR.GUARD_MISMATCH, 'question guard changed')
      const answer = cancel ? null : validateAnswer(record.item.questions, params.answer, preserveNativeSelection)
      const claim = new AbortController()
      const token = params.answer_id === undefined || cancel ? null : answerToken(params)
      let pending = pendingAnswers.get(client)
      if (token !== null) {
        if (!pending) pendingAnswers.set(client, pending = new Map())
        if (pending.has(token)) throw rpcError(ERROR.GUARD_MISMATCH, 'answer id is already in use')
        pending.set(token, claim)
      }
      const signal = callSignal(client, claim)
      let iterator
      let previousSettlements = 0
      record.busy = true
      try {
        if (record.timed) {
          iterator = service.attachWait(record.agent, record.item.call_id, signal)
          const frame = await iterator.next()
          signal.throwIfAborted()
          if (frame.done) return { outcome: 'already_resolved' }
          if (!cancel) {
            previousSettlements = await settledCount(record.item.session_id, record.item.call_id, signal)
          }
        }
        signal.throwIfAborted()
        if (open.get(id) !== record || !owns(record)) return { outcome: 'already_resolved' }
        if (token !== null) pending.delete(token)
        record.remote.resolve(cancel
          ? { kind: 'remote', error: nativeCancellation() }
          : { kind: 'remote', answer })
        if (await record.completion.promise !== 'remote') return { outcome: 'already_resolved' }
      } finally {
        claim.abort()
        try {
          await iterator?.return?.()
        } finally {
          record.busy = false
          if (token !== null && pending.get(token) === claim) pending.delete(token)
        }
      }
      if (cancel) return { outcome: 'cancelled' }
      if (!record.timed) return { outcome: 'confirmed' }
      return verifyAnswer(record.item.session_id, record.item.call_id, answer, previousSettlements, client.signal)
    }

    let key
    try {
      key = readCursor(id)
    } catch {
      return { outcome: 'already_resolved' }
    }
    const [kind, sessionId, callId] = key
    if (key.length !== 3 || kind !== 'continued' || typeof sessionId !== 'string' || typeof callId !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question id')
    }
    const admissionOnly = params.admission_receipt === true
    const previousSettlements = cancel || admissionOnly ? 0 : await settledCount(sessionId, callId, client.signal)
    const [current] = await listSession(sessionId, client.signal, false, id)
    if (!current) return { outcome: 'already_resolved' }
    if (guard !== current.guard) throw rpcError(ERROR.GUARD_MISMATCH, 'question guard changed')
    if (cancel) throw rpcError(ERROR.UNSUPPORTED_CAPABILITY, 'continued questions cannot be cancelled')
    const agent = agents.get(sessionId)
    const owner = ownerId(agent)
    if (owner === null) throw rpcError(ERROR.UNAVAILABLE, 'continued question has no live agent')
    const owned = item(sessionId, callId, current.state, current.questions, owner)
    if (owned.guard !== guard) throw rpcError(ERROR.GUARD_MISMATCH, 'question agent changed')
    const answer = validateAnswer(current.questions, params.answer, preserveNativeSelection)
    client.signal.throwIfAborted()
    if (!await service.answer(agent, callId, answer)) return { outcome: 'already_resolved' }
    onChanged?.(sessionId)
    // Native admission enqueues the reply; the Agent can commit it later.
    // Clients that need this distinction can request the admission receipt.
    if (admissionOnly) return { outcome: 'reply_queued' }
    return verifyAnswer(sessionId, callId, answer, previousSettlements, client.signal)
  }

  async function settledCount(sessionId, callId, signal) {
    const view = await projected(sessionId, signal)
    return view.settled.filter(item => item.callId === callId).length
  }

  async function verifyAnswer(sessionId, callId, answer, previousSettlements, signal) {
    const deadline = Date.now() + 5_000
    do {
      const view = await projected(sessionId, signal)
      // Providers may reuse a tool call ID across turns. A matching answer
      // from a previous turn cannot prove that this call committed.
      const settlements = view.settled.filter(item => item.callId === callId)
      const recorded = settlements[previousSettlements]
      if (recorded) {
        const normalize = answers => answers.map(item => [item.id, item.selected, item.custom ?? null])
        return {
          outcome: fingerprint(normalize(recorded.answers)) === fingerprint(normalize(answer.answers))
            ? 'confirmed' : 'unknown',
        }
      }
      await sleep(100, undefined, { signal })
    } while (Date.now() < deadline)
    return { outcome: 'unknown' }
  }

  function hasOpen(sessionId) {
    const target = String(sessionId)
    for (const record of open.values()) {
      // Match the remote inventory: only an owned root capture is answerable.
      if (record.item.session_id === target && owns(record)) return true
    }
    return false
  }

  async function hasPendingConfirmation(sessionId, signal) {
    // Native state.pendingInput only covers in-flight remote requests on DSH
    // 0.3; a durable continued question is answerable from the projection.
    // Reuse the normalized inventory so reply_queued and ownerless questions
    // agree with what question.list reports to the client.
    try {
      if (hasOpen(sessionId)) return true
      const agent = agents.get(sessionId)
      if (!agent || ownerId(agent) === null) return false
      return (await listSession(sessionId, signal, true)).some(item => item.answerable)
    } catch {
      // A listing must not lose its other rows because one question read failed.
      return false
    }
  }

  return {
    hasOpen,
    hasPendingConfirmation,
    methods: {
      'question.list': list,
      'question.content': content,
      'question.answer': (params, client) => resolve(params, client, false),
      'question.cancel': (params, client) => resolve(params, client, true),
      'question.abort_answer': abortAnswer,
    },
    close() {
      closed = true
      dispose()
      for (const record of open.values()) {
        record.stop.resolve({ kind: 'detach' })
      }
    },
  }
}
