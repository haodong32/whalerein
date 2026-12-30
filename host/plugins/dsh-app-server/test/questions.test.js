import assert from 'node:assert/strict'
import test from 'node:test'

import { ERROR } from '../src/constants.js'
import { createSessions } from '../src/sessions.js'

function setup() {
  const client = { signal: new AbortController().signal, cleanups: new Set() }
  const session = { session_id: 'fixture' }
  const questions = [{ id: 'choice', question: 'Choose a value', options: [{ label: 'One' }, { label: 'Two' }] }]
  const answer = { answers: [{ id: 'choice', selected: ['One'] }] }
  const timers = { claims: 0 }
  const scope = {}
  const view = { active: [], settled: [] }
  const agent = { id: session.session_id, session: { id: session.session_id } }
  const controller = {
    list: async () => ({ items: [{ sessionId: session.session_id }] }),
    projections: async () => ({ kind: 'sequenced', values: { userQuestions: view } }),
  }
  const agents = { get: () => agent, roots: () => [agent] }
  const userQuestions = {
    async *attachWait() {
      timers.claims += 1
      try { yield { remainingMs: 100 } } finally { timers.claims -= 1 }
    },
    answer(agent, callId, data) {
      view.settled.push({ callId, answers: data.answers })
      return true
    },
  }
  const app = createSessions({
    sessionController: controller, agents, userQuestions,
    on(name, listener, options) {
      assert.equal(name, 'user-questions/request')
      assert.deepEqual(options, { global: true, prepend: true })
      scope.capture = listener
      return () => { scope.capture = null }
    },
  })
  return {
    ...app, agents, questions, agent, answer, view, controller, timers, scope, userQuestions,
    call: (method, params = {}, peer = client) => app.methods[method](params, peer),
    capture: (options, next = () => new Promise(() => {})) => scope.capture({ agent, questions, ...options }, next),
    list: async params => (await app.methods['question.list'](params ?? session, client)).items,
  }
}

test('a local answer can win and open requests use guarded, complete answer batches', async () => {
  const { answer, call, capture, close, list } = setup()
  const local = Promise.withResolvers()
  const request = capture({}, () => local.promise)
  const [item] = await list()
  const { question_id, guard } = item
  assert.equal(item.state, 'open')
  await assert.rejects(call('question.answer', { question_id, guard: 'stale', answer }), { code: ERROR.GUARD_MISMATCH })
  await assert.rejects(call('question.answer', { question_id, guard, answer: { answers: [] } }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('question.answer', { question_id, guard, answer: { answers: [{ id: 'choice', selected: ['Missing'] }] } }), {
    code: ERROR.INVALID_PARAMS,
  })
  local.resolve(answer)
  assert.deepEqual(await request, answer)
  assert.deepEqual(await list(), [])
  assert.deepEqual(await call('question.answer', { question_id, guard, answer }), { outcome: 'already_resolved' })
  close()
})

test('a remote answer holds a timed claim only through one arbitration and observes the committed answer', async () => {
  const { answer, call, capture, close, list, timers, view } = setup()
  const request = capture({ wait: { timed: true, callId: 'timed-call' } }).then(value => {
    view.settled.push({ callId: 'timed-call', answers: value.answers })
    return value
  })
  const [item] = await list({})
  const { question_id, guard } = item
  const winner = call('question.answer', { question_id, guard, answer })
  const loser = call('question.answer', { question_id, guard, answer })
  assert.deepEqual(await winner, { outcome: 'confirmed' })
  assert.deepEqual(await loser, { outcome: 'already_resolved' })
  assert.deepEqual(await request, answer)
  assert.equal(timers.claims, 0)
  assert.deepEqual(await list(), [])
  close()
})

test('a reused timed call ID verifies the new native settlement', async () => {
  const { answer, call, capture, close, list, timers, view } = setup()
  const callId = 'reused-timed-call'
  view.settled.push({ callId, answers: [{ id: 'choice', selected: ['Two'] }] })
  const request = capture({ wait: { timed: true, callId } }).then(value => {
    view.settled.push({ callId, answers: value.answers })
    return value
  })
  const [current] = await list()
  assert.deepEqual(await call('question.answer', { ...current, answer }), { outcome: 'confirmed' })
  assert.deepEqual(await request, answer)
  assert.equal(view.settled.length, 2)
  assert.equal(timers.claims, 0)
  close()
})

for (const origin of ['host', 'provider']) {
  test(`a ${origin} timeout keeps the question's position relative to live untimed questions`, async () => {
    const { capture, close, list, questions, view } = setup()
    const timeout = new AbortController()
    const localTimer = Promise.withResolvers()
    const earlier = Promise.withResolvers()
    const later = Promise.withResolvers()
    const first = capture({ questions: [{ id: 'earlier', question: 'Earlier' }] }, () => earlier.promise)
    const timed = assert.rejects(capture({
      signal: timeout.signal,
      wait: { timed: true, callId: 'timed' },
    }, () => localTimer.promise), { code: 'ASK_TIMED_OUT' })
    const last = capture({ questions: [{ id: 'later', question: 'Later' }] }, () => later.promise)

    const ids = async () => (await list()).map(batch => batch.questions[0].id)
    assert.deepEqual(await ids(), ['earlier', 'choice', 'later'])
    const expired = Object.assign(new Error('native timeout'), { code: 'ASK_TIMED_OUT' })
    if (origin === 'host') timeout.abort(expired)
    else localTimer.reject(expired)
    await timed
    view.active.push({ callId: 'timed', questions, state: 'continued' })
    assert.deepEqual(await ids(), ['earlier', 'choice', 'later'])
    assert.equal((await list())[1].state, 'continued')
    view.active.length = 0
    assert.deepEqual(await ids(), ['earlier', 'later'])
    earlier.resolve({ answers: [] })
    later.resolve({ answers: [] })
    await Promise.all([first, last])
    close()
  })
}

test('open cancellation, caller abort, and plugin detachment settle only the owned request', async () => {
  const { answer, call, capture, close, list, scope } = setup()
  const cancelled = assert.rejects(capture({}), { code: 'ASK_CANCELLED' })
  const [open] = await list()
  assert.deepEqual(await call('question.cancel', open), { outcome: 'cancelled' })
  await cancelled
  const abort = new AbortController()
  const interrupted = assert.rejects(capture({ signal: abort.signal }), { message: 'fixture interrupted' })
  abort.abort(new Error('fixture interrupted'))
  await interrupted
  const local = Promise.withResolvers()
  const request = capture({}, () => local.promise)
  close()
  assert.equal(scope.capture, null)
  local.resolve(answer)
  assert.deepEqual(await request, answer)
})

test('open request hooks restore the caller signal once the local answer resolves', async () => {
  const { agent, answer, close, questions, scope } = setup()
  const original = new AbortController()
  const request = { agent, questions, signal: original.signal }

  const result = await scope.capture(request, async () => answer)

  assert.deepEqual(result, answer)
  assert.equal(request.signal, original.signal)
  assert.equal(original.signal.aborted, false)
  close()
})

test('open request hooks restore the caller signal when the local handler throws', async () => {
  const { agent, close, questions, scope } = setup()
  const original = new AbortController()
  const request = { agent, questions, signal: original.signal }
  const failure = new Error('fixture local failure')

  await assert.rejects(scope.capture(request, async () => { throw failure }), failure)

  assert.equal(request.signal, original.signal)
  close()
})

test('open request hooks restore the caller signal after plugin detachment', async () => {
  const { agent, answer, close, questions, scope } = setup()
  const original = new AbortController()
  const request = { agent, questions, signal: original.signal }
  const local = Promise.withResolvers()
  let observed
  const pending = scope.capture(request, () => {
    observed = request.signal
    return local.promise
  })
  await new Promise(resolve => setImmediate(resolve))
  assert.notEqual(observed, original.signal)

  close()
  local.resolve(answer)

  assert.deepEqual(await pending, answer)
  assert.equal(request.signal, original.signal)
})

test('open request hooks leave a signal replaced by a later layer untouched', async () => {
  const { agent, answer, close, questions, scope } = setup()
  const original = new AbortController()
  const replacement = new AbortController()
  const request = { agent, questions, signal: original.signal }

  const result = await scope.capture(request, async () => {
    request.signal = replacement.signal
    return answer
  })

  assert.deepEqual(result, answer)
  assert.equal(request.signal, replacement.signal)
  close()
})

test('open request hooks forward a combined signal that aborts with the caller', async () => {
  const { agent, close, questions, scope } = setup()
  const original = new AbortController()
  const request = { agent, questions, signal: original.signal }
  const observed = Promise.withResolvers()
  const forwarded = Promise.withResolvers()
  const pending = scope.capture(request, () => {
    observed.resolve(request.signal)
    request.signal.addEventListener('abort', () => forwarded.resolve(request.signal.reason), { once: true })
    return new Promise(() => {})
  })
  const combined = await observed.promise
  assert.notEqual(combined, original.signal)
  assert.equal(combined.aborted, false)

  const reason = new Error('fixture caller abort')
  original.abort(reason)

  assert.equal(await forwarded.promise, reason)
  assert.equal(combined.aborted, true)
  await assert.rejects(pending, { message: 'fixture caller abort' })
  close()
})

test('open request hooks keep the combined signal live until the local handler settles', async () => {
  const { agent, answer, call, close, list, questions, scope } = setup()
  const original = new AbortController()
  const request = { agent, questions, signal: original.signal }
  const observed = Promise.withResolvers()
  const local = Promise.withResolvers()
  const pending = scope.capture(request, () => {
    observed.resolve(request.signal)
    return local.promise
  })
  const [item] = await list()
  assert.deepEqual(await call('question.answer', { ...item, answer }), { outcome: 'confirmed' })

  const combined = await observed.promise
  await new Promise(resolve => setImmediate(resolve))
  // The hook returned early on the remote answer, but the still-running local
  // handler keeps observing the forwarded signal until it settles.
  assert.equal(request.signal, combined)
  assert.equal(combined.aborted, true)
  assert.equal(original.signal.aborted, false)

  local.resolve(answer)
  await pending
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(request.signal, original.signal)
  close()
})

test('continued answers use the exact live root and report native availability', async () => {
  const { answer, call, close, controller, list, questions, view, userQuestions } = setup()
  view.active.push({ callId: 'persisted-call', questions, state: 'continued' })
  const [item] = await list()
  assert.equal(item.state, 'continued')
  await assert.rejects(call('question.cancel', item), { code: ERROR.UNSUPPORTED_CAPABILITY })
  assert.deepEqual(await call('question.answer', { ...item, answer }), { outcome: 'confirmed' })
  userQuestions.answer = () => false
  assert.deepEqual(await call('question.answer', { ...item, answer }), { outcome: 'already_resolved' })
  controller.projections = async () => null
  await assert.rejects(call('question.list', { session_id: 'absent' }), { code: ERROR.NOT_FOUND })
  controller.projections = async () => ({ kind: 'cached' })
  assert.deepEqual(await call('question.list'), { availability: 'unavailable', items: [] })
  close()
})

test('rejects a canonical continued question id with a malformed shape', async () => {
  const { answer, call, close, list, questions, view } = setup()
  view.active.push({ callId: 'persisted-call', questions, state: 'continued' })
  const [item] = await list()
  const { cursorFor, readCursor } = await import('../src/session-values.js')
  const question_id = cursorFor([...readCursor(item.question_id), 'extra'])
  await assert.rejects(call('question.answer', { question_id, guard: item.guard, answer }), {
    code: ERROR.INVALID_PARAMS,
  })
  close()
})

test('an answerable continued question marks its session as needing confirmation in both listings', async () => {
  const { agents, call, close, agent, list, questions, view } = setup()
  agent.inbox = { nextTurn: [], nextStep: [] }
  view.active.push({ callId: 'persisted-call', questions, state: 'continued' })
  const [item] = await list()
  assert.equal(item.state, 'continued')
  assert.equal(item.answerable, true)

  const listings = async () => {
    const summary = await call('session.list', { summary_only: true })
    const full = await call('session.list', {})
    return {
      summary: summary.items.find(row => row.session_id === 'fixture')?.needs_confirmation,
      full: full.items.find(row => row.session_id === 'fixture')?.needs_confirmation,
    }
  }
  assert.deepEqual(await listings(), { summary: true, full: true })

  // A reply already queued for admission is no longer answerable.
  agent.inbox.nextStep.push({ source: { kind: 'user-question-reply', callId: 'persisted-call' } })
  assert.deepEqual(await listings(), { summary: false, full: false })

  // Retiring the live root leaves the durable question without a remote answerer.
  agent.inbox.nextStep.length = 0
  agents.get = () => undefined
  agents.roots = () => []
  assert.deepEqual(await listings(), { summary: false, full: false })
  close()
})

test('session summaries do not report an orphaned question after its root is replaced', async () => {
  const { agents, answer, call, capture, close, list } = setup()
  const local = Promise.withResolvers()
  const pending = capture({}, () => local.promise)
  const [open] = await list()
  assert.ok(open)
  assert.equal(
    (await call('session.list', { summary_only: true })).items[0].needs_confirmation,
    true,
  )

  // Replacing the root retires the old capture from the remote inventory. The
  // old hook can stay pending until it settles, but it must not keep the
  // session flagged as needing confirmation.
  const replacement = { id: 'fixture', session: { id: 'fixture' } }
  agents.roots = () => [replacement]
  agents.get = () => replacement
  assert.deepEqual(await list(), [])
  assert.equal(
    (await call('session.list', { summary_only: true })).items[0].needs_confirmation,
    false,
  )

  local.resolve(answer)
  assert.deepEqual(await pending, answer)
  close()
})

test('large detail is deferred without changing the inventory stamp or native guard', async () => {
  const { agent, call, close, questions, view, timers } = setup()
  agent.inbox = { nextTurn: [], nextStep: [] }
  questions[0].question = 'é'.repeat(3 * 1024 * 1024)
  view.active.push({ callId: 'large', questions, state: 'continued' })
  const params = { session_id: 'fixture', normalize_admission: true, defer_content: true }
  const { items: [summary], stamp } = await call('question.list', params)
  assert.equal(summary.questions, undefined)
  assert.equal(summary.content.minimum_wire_bytes, 6 * 1024 * 1024)
  assert.deepEqual((await call('question.list', params)).stamp, stamp)

  const target = { session_id: params.session_id, question_id: summary.question_id, guard: summary.guard }
  const first = await call('question.content', { ...target, offset: 0 })
  const prefix = Buffer.from(first.data_base64, 'base64')
  assert.equal(first.serialized_bytes, summary.content.serialized_bytes)
  assert.equal(prefix.length, 4 * 1024 * 1024)
  const rest = await call('question.content', { ...target, offset: prefix.length })
  assert.equal(rest.offset, prefix.length)
  const detail = Buffer.concat([prefix, Buffer.from(rest.data_base64, 'base64')])
  assert.equal(detail.length, summary.content.serialized_bytes)
  assert.equal(JSON.stringify(JSON.parse(detail)) === JSON.stringify(questions), true)
  await assert.rejects(call('question.content', { ...target, offset: detail.length }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('question.content', { ...target, offset: -1 }), { code: ERROR.INVALID_PARAMS })
  questions[0].question = 'replacement'
  await assert.rejects(call('question.content', { ...target, offset: prefix.length }), { code: ERROR.GUARD_MISMATCH })
  assert.equal(timers.claims, 0)
  close()
})

test('question content accepts the guard from a list read without admission normalization', async () => {
  const { agent, call, close, questions, view } = setup()
  agent.inbox = {
    nextTurn: [],
    nextStep: [{ source: { kind: 'user-question-reply', callId: 'queued' } }],
  }
  questions[0].question = 'é'.repeat(1100 * 1024)
  view.active.push({ callId: 'queued', questions, state: 'continued' })
  const params = { session_id: 'fixture', defer_content: true }
  const { items: [summary] } = await call('question.list', params)
  assert.equal(summary.state, 'continued')
  assert.equal(summary.answerable, true)
  assert.equal(summary.questions, undefined)
  assert.ok(summary.content)

  const target = { session_id: params.session_id, question_id: summary.question_id, guard: summary.guard }
  const chunk = await call('question.content', { ...target, offset: 0 })
  assert.equal(chunk.serialized_bytes, summary.content.serialized_bytes)
  const detail = Buffer.from(chunk.data_base64, 'base64')
  assert.equal(detail.length, summary.content.serialized_bytes)
  assert.equal(JSON.stringify(JSON.parse(detail)), JSON.stringify(questions))
  close()
})

test('batch validation leaves the answer order and exact selections with the source', async () => {
  const { call, capture, close, list, questions } = setup()
  questions.push({ id: 'multi', question: 'Choose values', multiSelect: true, options: [{ label: 'A' }, { label: 'B' }] })
  const pending = capture({})
  const [item] = await list()
  assert.ok(item.answerable && item.source_epoch)
  const answer = { answers: [
    { id: 'multi', selected: ['B', 'A'] },
    { id: 'choice', selected: [], custom: 'custom choice' },
  ] }
  await assert.rejects(
    call('question.answer', { ...item, answer: { answers: [answer.answers[0]] } }),
    { code: ERROR.INVALID_PARAMS },
  )
  assert.deepEqual(await list(), [item])
  assert.deepEqual(await call('question.answer', { ...item, answer }), { outcome: 'confirmed' })
  assert.deepEqual(await pending, answer)
  close()
})

test('a continued reply can confirm queue admission while the native projection stays open', async () => {
  const { agent, answer, call, close, list, questions, view, userQuestions } = setup()
  view.active.push({ callId: 'pending-native-call', questions, state: 'continued' })
  agent.inbox = { nextTurn: [], nextStep: [] }
  const read = () => call('question.list', { session_id: 'fixture', normalize_admission: true })
  const before = await read()
  const [item] = before.items
  let queued
  userQuestions.answer = (_agent, _callId, value) => {
    if (queued) throw Object.assign(new Error('private fixture detail'), { code: 'REPLY_QUEUED' })
    queued = value
    agent.inbox.nextStep.push({ source: { kind: 'user-question-reply', callId: 'pending-native-call' } })
    return true
  }
  const params = { ...item, answer, admission_receipt: true }
  assert.deepEqual(await call('question.answer', params), { outcome: 'reply_queued' })
  assert.deepEqual(queued, answer)
  assert.deepEqual(view.settled, [])
  assert.deepEqual(await list(), [item])
  const after = await read()
  const [admitted] = after.items
  assert.equal(after.stamp.revision, before.stamp.revision + 1)
  assert.equal(admitted.question_id, item.question_id)
  assert.equal(admitted.state, 'reply_queued')
  assert.equal(admitted.answerable, false)
  assert.ok(admitted.version > item.version)
  assert.notEqual(admitted.guard, item.guard)
  await assert.rejects(call('question.answer', params), {
    code: ERROR.ALREADY_RESOLVED, message: 'native request already resolved',
  })
  close()
})

test('question inventory stamps are scoped to a stable collection and advance on mutation', async () => {
  const { answer, call, capture, close } = setup()
  const read = () => call('question.list', { session_id: 'fixture' })
  const initial = await read()
  assert.deepEqual(await read(), initial)
  const question = capture({})
  const current = await read()
  assert.equal(current.stamp.observation_epoch, initial.stamp.observation_epoch)
  assert.equal(current.stamp.revision, initial.stamp.revision + 1)
  assert.notEqual(current.stamp.observation_epoch, current.items[0].source_epoch)
  const aggregate = await call('question.list')
  assert.notEqual(aggregate.stamp.observation_epoch, current.stamp.observation_epoch)
  assert.deepEqual(await read(), current)
  await call('question.answer', { ...current.items[0], answer })
  await question
  const resolved = await read()
  assert.deepEqual(resolved.items, [])
  assert.equal(resolved.stamp.observation_epoch, current.stamp.observation_epoch)
  assert.equal(resolved.stamp.revision, current.stamp.revision + 1)
  close()
})

test('the native selection option preserves ordinary labels and still checks approval choices', async () => {
  const { call, capture, close, list, questions } = setup()
  const pending = capture({})
  const [item] = await list()
  const answer = { answers: [{ id: questions[0].id, selected: ['Two', 'Missing', 'Two'] }] }
  await assert.rejects(call('question.answer', { ...item, answer }), { code: ERROR.INVALID_PARAMS })
  assert.deepEqual(await call('question.answer', { ...item, answer, preserve_native_selection: true }), { outcome: 'confirmed' })
  assert.deepEqual(await pending, answer)

  const approval = capture({ questions: [{ ...questions[0], intent: { kind: 'approval' } }] })
  const [decision] = await list()
  await assert.rejects(call('question.answer', {
    ...decision, answer, preserve_native_selection: true,
  }), { code: ERROR.INVALID_PARAMS })
  await call('question.answer', { ...decision, answer: { answers: [{ id: questions[0].id, selected: ['One'] }] } })
  await approval
  close()
})

test('aborting an open answer releases its claim and leaves the original question active', async () => {
  const { answer, call, capture, close, list, timers, userQuestions, view } = setup()
  const entered = Promise.withResolvers()
  const original = userQuestions.attachWait
  userQuestions.attachWait = async function * (_agent, _callId, signal) {
    timers.claims++
    entered.resolve()
    try {
      await new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }))
    } finally {
      timers.claims--
    }
  }
  const question = capture({ wait: { timed: true, callId: 'held' } }).then(value => {
    view.settled.push({ callId: 'held', answers: value.answers })
    return value
  })
  const [item] = await list()
  const params = { ...item, answer, answer_id: 'fixture-answer' }
  const failed = assert.rejects(call('question.answer', params), { code: ERROR.UNAVAILABLE })
  await entered.promise
  assert.equal(timers.claims, 1)
  const foreign = { signal: new AbortController().signal }
  assert.deepEqual(await call('question.abort_answer', params, foreign), { outcome: 'not_pending' })
  assert.deepEqual(await call('question.abort_answer', params), { outcome: 'cancelled' })
  await failed
  assert.equal(timers.claims, 0)
  assert.deepEqual(await list(), [item])
  assert.deepEqual(await call('question.abort_answer', params), { outcome: 'not_pending' })

  userQuestions.attachWait = original
  assert.deepEqual(await call('question.answer', params), { outcome: 'confirmed' })
  assert.deepEqual(await question, answer)
  close()
})

test('DSH 0.3 AgentRegistry without roots() captures root questions and skips subagents', async () => {
  const { createSessions } = await import('../src/sessions.js')
  const rootAgent = {
    id: 'root-session',
    session: { id: 'root-session', header: { origin: 'user' } },
    inbox: { nextTurn: [], nextStep: [] },
  }
  const childAgent = {
    id: 'child-session',
    session: { id: 'child-session', header: { origin: 'subagent' } },
    inbox: { nextTurn: [], nextStep: [] },
  }
  const sideAgent = {
    id: 'side-session',
    session: { id: 'side-session', header: { origin: 'side' } },
    inbox: { nextTurn: [], nextStep: [] },
  }
  const live = new Map([
    [rootAgent.id, rootAgent],
    [childAgent.id, childAgent],
    [sideAgent.id, sideAgent],
  ])
  const listeners = new Map()
  const services = {
    sessionController: {
      async projections({ sessionId }) {
        if (!live.has(sessionId)) return null
        return { kind: 'sequenced', values: { userQuestions: { active: [], settled: [] } } }
      },
    },
    userQuestions: {
      answer() { return true },
      async * attachWait() { yield { remainingMs: 1000 } },
    },
    // DSH 0.3 AgentRegistry exposes get() and list(), without roots().
    agents: {
      get: id => live.get(id),
      list: () => [...live.values()],
    },
  }
  const ctx = {
    get: name => services[name],
    on(event, listener) {
      listeners.set(event, listener)
      return () => listeners.delete(event)
    },
  }
  const app = createSessions(ctx)
  assert.ok(app.capabilities.includes('question'))
  assert.ok(app.capabilities.includes('question.list_stamp'))
  const handler = listeners.get('user-questions/request')
  assert.equal(typeof handler, 'function')

  const questions = [{ id: 'q1', question: 'Pick one', options: [{ label: 'A' }, { label: 'B' }] }]
  const answer = { answers: [{ id: 'q1', selected: ['A'] }] }
  const client = { signal: new AbortController().signal }

  // Subagent requests pass straight through to next() and are never listed.
  let subagentPassedThrough = false
  const subagentResult = await handler(
    { agent: childAgent, questions, signal: new AbortController().signal },
    async () => { subagentPassedThrough = true; return answer },
  )
  assert.equal(subagentPassedThrough, true)
  assert.deepEqual(subagentResult, answer)

  // Side conversations are surfaced through their source Session, never as
  // answerable top-level questions, even when DSH lacks agents.roots().
  let sideNextCalled = false
  const sidePending = handler(
    { agent: sideAgent, questions, signal: new AbortController().signal },
    async () => { sideNextCalled = true; return new Promise(() => {}) },
  )
  await new Promise(resolve => setImmediate(resolve))
  assert.equal(sideNextCalled, true, 'side conversation request passes to next()')

  // Root agent requests are captured and visible in both session-scoped and aggregate lists.
  const pending = handler(
    { agent: rootAgent, questions, signal: new AbortController().signal },
    async () => { const err = new Error('no provider'); err.code = 'NO_PROVIDER'; throw err },
  )
  const aggregate = await app.methods['question.list']({}, client)
  assert.equal(aggregate.items.length, 1)
  assert.equal(aggregate.items[0].session_id, 'root-session')
  const sideList = await app.methods['question.list']({ session_id: 'side-session' }, client)
  assert.deepEqual(sideList.items, [], 'side-session questions are not answerable or listed')
  const [item] = aggregate.items
  assert.deepEqual(await app.methods['question.answer']({ ...item, answer }, client), { outcome: 'confirmed' })
  assert.deepEqual(await pending, answer)
  void sidePending
  app.close()
})

test('unscoped question.list checks only live root agents and ignores cold or migration-required sessions', async () => {
  const { call, close, controller } = setup()
  let listCalled = false
  controller.list = async () => {
    listCalled = true
    return {
      items: [
        { sessionId: 'fixture' },
        { sessionId: 'cold-migration-required' },
        { sessionId: 'subagent-row', origin: 'subagent' },
      ],
    }
  }
  const origProjections = controller.projections
  controller.projections = async ({ sessionId }) => {
    if (sessionId !== 'fixture') return { kind: 'migration-required', values: {} }
    return origProjections({ sessionId })
  }
  const result = await call('question.list', {})
  assert.equal(result.availability, 'available')
  assert.deepEqual(result.items, [])
  assert.equal(listCalled, false)
  close()
})
