import assert from 'node:assert/strict'
import test from 'node:test'
import { setImmediate } from 'node:timers/promises'

import { ERROR } from '../src/constants.js'
import { createSessions } from '../src/sessions.js'

function client(notify = () => {}) {
  const close = new AbortController()
  return { signal: close.signal, close, cleanups: new Set(), notify }
}

function event(seq, type = 'user/message', data = {}) {
  return { type: 'event', event: { type, seq, data } }
}

function makeFixture(options, services = {}) {
  const trace = []
  const sessionId = 'session-test'
  const rows = [sessionId, 'session-other'].map(sessionId => ({ sessionId }))
  const selection = { provider: 'test-provider', model: 'test-model', reasoningEffort: 'high' }
  const pending = { id: 'item', rpcId: 'receipt', content: [{ type: 'text', text: 'fixture' }], placement: 'queued' }
  const state = { cursor: 9, active: true, running: true, queue: [pending], pendingInput: [] }
  const controller = {
    list: async () => ({ items: rows }),
    create: async request => {
      trace.push(['create', request])
      return { sessionId: request.sessionId ?? 'new-session' }
    },
    fork: async request => {
      trace.push(['fork', request])
      return { sessionId: 'forked-session' }
    },
    state: async () => state,
    events: async request => {
      trace.push(['history', request])
      return request.beforeSeq === undefined
        ? { cursor: 9, records: [event(8, 'turn/start', { turn: 3 }), event(9)], hasMore: true }
        : { cursor: 9, records: [event(7)], hasMore: false }
    },
    prompt: async request => {
      trace.push(['prompt', request])
      return { accepted: true }
    },
    cancel: request => {
      trace.push(['cancel', request])
      return { accepted: true }
    },
    wait: async (request, signal) => {
      trace.push(['wait', request])
      if (request.timeoutMs !== undefined) return { reason: 'timeout', state, output: { records: [] } }
      return new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason), { once: true }))
    },
    follow: async function* (request, signal) {
      trace.push(['watch', request])
      yield { type: 'snapshot', cursor: 9, records: [event(8), event(9)], hasMore: true }
      yield event(10)
      if (!signal.aborted) await new Promise(resolve => signal.addEventListener('abort', resolve, { once: true }))
    },
    selectModel: async request => {
      trace.push(['model', request])
      return { selected: selection }
    },
    modelCatalog: async () => ({ default: selection, groups: [], failures: [] }),
    projections: async () => ({ kind: 'sequenced', values: { modelSelection: { lastUsed: selection, next: selection } } }),
    updateQueue: async request => {
      trace.push(['queue', request])
      if (request.action.kind === 'remove') state.queue = []
      if (request.action.kind === 'steer') state.queue = [{ ...pending, placement: 'steering' }]
      if (request.action.kind === 'edit') state.queue = [{ ...pending, content: request.action.content }]
      return { accepted: true }
    },
  }
  const api = createSessions({
    get: key => key === 'sessionController' ? controller : services[key],
  }, options)
  const session = { session_id: sessionId }
  return {
    ...api, controller, rows, selection, session, state, trace,
    call: (name, params = {}, peer = client()) => api.methods[name](params, peer),
  }
}

test('advertises capabilities from callable native services', async () => {
  const api = createSessions({
    sessionController: { state: async () => null },
  })
  assert.deepEqual(Object.keys(api.methods).sort(), ['session.state', 'session.wait_state'])
  assert.deepEqual(api.capabilities, ['session'])
  assert.equal(api.features.live_text, false)
  api.close()
})

test('inventories sessions with a change-checked cursor and a bounded page', async () => {
  const { call, rows } = makeFixture()
  const first = await call('session.list', { limit: 1 })
  assert.deepEqual(first.items, rows.slice(0, 1).map(row => ({ ...row, archived: false, needs_confirmation: false })))
  assert.equal(first.complete, true)
  const second = await call('session.list', { limit: 1, cursor: first.next_cursor })
  assert.deepEqual(second.items, rows.slice(1).map(row => ({ ...row, archived: false, needs_confirmation: false })))
  assert.equal(second.next_cursor, undefined)
  await assert.rejects(call('session.list', { limit: 0 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.list', { cursor: 'invalid' }), { code: ERROR.INVALID_PARAMS })
  rows.reverse()
  await assert.rejects(call('session.list', { cursor: first.next_cursor }), { code: ERROR.GUARD_MISMATCH })
  rows[0].title = 'a'.repeat(8 * 1024 * 1024)
  await assert.rejects(call('session.list', { limit: 1 }), { code: ERROR.LIMIT_EXCEEDED })
  rows[0].projections = { values: { title: 'fixture title', userQuestions: rows[0].title } }
  const summary = await call('session.list', { limit: 1, summary_only: true })
  assert.deepEqual(summary.items[0].projections.values, { title: 'fixture title' })
  assert.equal(summary.items[0].sessionId, rows[0].sessionId)
  assert.equal(summary.items[0].running, true)
  assert.equal(summary.items[0].queued_prompts, 1)
  assert.equal(summary.items[0].needs_confirmation, false)
  assert.ok(summary.next_cursor)
})

test('a list cursor whose inventory shrank reports a guard mismatch', async () => {
  const { call, rows } = makeFixture()
  const first = await call('session.list', { limit: 1 })
  assert.ok(first.next_cursor)
  // The cursor was issued for a valid inventory; removing a later Session makes
  // its position unreachable, which is an inventory change, not a malformed cursor.
  rows.splice(1)
  await assert.rejects(call('session.list', { limit: 1, cursor: first.next_cursor }), {
    code: ERROR.GUARD_MISMATCH,
  })

  // A cursor that matches the current inventory but points past its end remains
  // an invalid cursor instead of producing an empty page.
  const { cursorFor, fingerprint } = await import('../src/session-values.js')
  const inventory = fingerprint(rows.map(row => row.sessionId))
  await assert.rejects(
    call('session.list', { limit: 1, cursor: cursorFor(['list', inventory, rows.length]) }),
    { code: ERROR.INVALID_PARAMS },
  )
})

test('rejects malformed canonical list cursors as invalid params', async () => {
  const { call, rows } = makeFixture()
  const { cursorFor, fingerprint } = await import('../src/session-values.js')
  const inventory = fingerprint(rows.map(row => row.sessionId))
  // Each cursor re-encodes canonically, so its shape and types are the only
  // malformed part. A planted client bug must not be reported as a changed
  // inventory, which would ask the caller to restart pagination.
  for (const cursor of [
    ['list', 123, 0],
    ['list', 'x', 0],
    ['list', null, 0],
    ['list', inventory.slice(1), 0],
    ['list', inventory, 0, 'extra'],
    ['list', inventory],
  ]) {
    await assert.rejects(
      call('session.list', { limit: 1, cursor: cursorFor(cursor) }),
      { code: ERROR.INVALID_PARAMS },
      JSON.stringify(cursor),
    )
  }
  // A well-formed cursor for an older inventory remains a stale target.
  const stale = (inventory[0] === '0' ? '1' : '0') + inventory.slice(1)
  await assert.rejects(call('session.list', { limit: 1, cursor: cursorFor(['list', stale, 0]) }), {
    code: ERROR.GUARD_MISMATCH,
  })
  // A well-formed cursor for the current inventory still paginates.
  const page = await call('session.list', { limit: 1, cursor: cursorFor(['list', inventory, 0]) })
  assert.deepEqual(page.items.map(row => row.sessionId), ['session-test'])
})

test('marks sessions archived by the workspace registry in summaries and full listings', async () => {
  const { call } = makeFixture({}, { workspaceRegistry: { archivedSessionIds: ['session-other'] } })
  const first = await call('session.list', { limit: 1, summary_only: true })
  assert.deepEqual(first.items.map(item => [item.sessionId, item.archived]), [['session-test', false]])
  const second = await call('session.list', { limit: 1, summary_only: true, cursor: first.next_cursor })
  assert.deepEqual(second.items.map(item => [item.sessionId, item.archived]), [['session-other', true]])
  const full = await call('session.list', {})
  assert.deepEqual(full.items.map(item => [item.sessionId, item.archived]), [
    ['session-test', false], ['session-other', true],
  ])
})

test('reports sessions as unarchived when the workspace registry is unavailable', async () => {
  const missing = makeFixture()
  assert.deepEqual((await missing.call('session.list', { summary_only: true })).items.map(item => item.archived), [
    false, false,
  ])
  const unreadable = makeFixture({}, {
    workspaceRegistry: { get archivedSessionIds() { throw new Error('registry unavailable') } },
  })
  assert.deepEqual((await unreadable.call('session.list', {})).items.map(item => item.archived), [false, false])
})

test('lists ordinary and rewind sessions while hiding subagent and side children', async () => {
  const { call, controller } = makeFixture()
  controller.list = async () => ({
    items: [
      { sessionId: 'main', updatedAt: 5, running: true },
      { sessionId: 'rewind', origin: 'rewind', parentSessionId: 'archived-source', updatedAt: 4, cwd: '/project' },
      { sessionId: 'child', origin: 'subagent', parentSessionId: 'main', updatedAt: 3 },
      { sessionId: 'aside', origin: 'side', parentSessionId: 'main', updatedAt: 2 },
    ],
  })
  assert.deepEqual((await call('session.list', {})).items.map(row => row.sessionId), ['main', 'rewind'])
  const first = await call('session.list', { limit: 1 })
  assert.deepEqual(first.items.map(row => row.sessionId), ['main'])
  assert.ok(first.next_cursor)
  assert.deepEqual((await call('session.list', { limit: 1, cursor: first.next_cursor })).items.map(row => row.sessionId), ['rewind'])
  const reads = []
  controller.state = async ({ sessionId }) => {
    reads.push(sessionId)
    return { running: sessionId === 'main', queue: [] }
  }
  assert.deepEqual((await call('session.list', { summary_only: true })).items.map(row => [row.sessionId, row.running]), [
    ['main', true], ['rewind', false],
  ])
  assert.deepEqual(reads, ['main', 'rewind'])
})

test('summary listings fall back to the native running flag when state is unavailable', async () => {
  const { call, controller } = makeFixture()
  controller.list = async () => ({
    items: [
      { sessionId: 'busy', updatedAt: 2, running: true },
      { sessionId: 'queued', updatedAt: 1, running: false },
    ],
  })
  controller.state = async ({ sessionId }) => {
    if (sessionId === 'busy') throw Object.assign(new Error('state read failed'), { code: 'gateway/internal' })
    return { running: true, queue: [{ id: 'queued' }] }
  }
  assert.deepEqual((await call('session.list', { summary_only: true })).items.map(item => [
    item.sessionId, item.running, item.queued_prompts,
  ]), [
    ['busy', true, 0],
    ['queued', true, 1],
  ])
  const stateless = makeFixture()
  stateless.controller.list = async () => ({ items: [{ sessionId: 'row-running', running: true }] })
  stateless.controller.state = undefined
  assert.equal((await stateless.call('session.list', { summary_only: true })).items[0].running, true)
})

test('session summaries report native pending input as needing confirmation', async () => {
  const { call, state } = makeFixture()
  for (const [pendingInput, expected] of [
    [['question'], true],
    [['approval'], true],
    [['message', 'question'], true],
    [['message', 'unknown'], false],
    [[], false],
  ]) {
    state.pendingInput = pendingInput
    const page = await call('session.list', { summary_only: true })
    assert.deepEqual(
      page.items.map(item => [item.sessionId, item.needs_confirmation]),
      [['session-test', expected], ['session-other', expected]],
      `pendingInput ${JSON.stringify(pendingInput)}`,
    )
  }
})

test('full and summary listings agree on native pending input', async () => {
  const { call, state } = makeFixture()
  for (const [pendingInput, expected] of [
    [['question'], true],
    [['approval'], true],
    [['other'], false],
    [[], false],
  ]) {
    state.pendingInput = pendingInput
    for (const params of [{ summary_only: true }, {}]) {
      const page = await call('session.list', params)
      assert.deepEqual(
        page.items.map(item => [item.sessionId, item.needs_confirmation]),
        [['session-test', expected], ['session-other', expected]],
        `pendingInput ${JSON.stringify(pendingInput)} for ${JSON.stringify(params)}`,
      )
    }
  }
})

test('summary listings skip controller.state for cold sessions without an in-memory agent', async () => {
  const liveAgents = new Map([['live-session', { id: 'live-session' }]])
  const stateCalls = []
  const { call, controller } = makeFixture({}, {
    agents: { get: id => liveAgents.get(id) },
  })
  controller.list = async () => ({
    items: [
      { sessionId: 'live-session', running: false, updatedAt: 30 },
      { sessionId: 'row-running', running: true, updatedAt: 20 },
      { sessionId: 'cold-session', running: false, updatedAt: 10 },
    ],
  })
  controller.state = async ({ sessionId }) => {
    stateCalls.push(sessionId)
    return {
      running: sessionId === 'row-running',
      queue: sessionId === 'live-session' ? [{ id: 'q1' }] : [],
      pendingInput: [],
    }
  }
  const page = await call('session.list', { summary_only: true })
  assert.deepEqual(stateCalls, ['live-session', 'row-running'])
  assert.deepEqual(
    page.items.map(item => [item.sessionId, item.running, item.queued_prompts]),
    [
      ['live-session', false, 1],
      ['row-running', true, 0],
      ['cold-session', false, 0],
    ],
  )
})

test('preferred-id creation proceeds when the inventory probe fails', async () => {
  const { call, controller, trace } = makeFixture()
  controller.list = async () => { throw Object.assign(new Error('inventory unavailable'), { code: 'gateway/internal' }) }
  assert.deepEqual(await call('session.create', { preferred_session_id: 'session-test', cwd: '/fixture' }), {
    session_id: 'session-test', disposition: 'accepted',
  })
  assert.deepEqual(trace.at(-1), ['create', { cwd: '/fixture', sessionId: 'session-test' }])
})

test('preferred-id creation proceeds after a bounded inventory probe timeout', async () => {
  const { call, controller, trace } = makeFixture({ preferredProbeTimeoutMs: 25 })
  controller.list = (request, signal) => new Promise((resolve, reject) => {
    signal.addEventListener('abort', () => reject(signal.reason), { once: true })
  })
  const started = Date.now()
  assert.deepEqual(await call('session.create', { preferred_session_id: 'new-session', cwd: '/fixture' }), {
    session_id: 'new-session', disposition: 'accepted',
  })
  assert.deepEqual(trace.at(-1), ['create', { cwd: '/fixture', sessionId: 'new-session' }])
  assert.ok(Date.now() - started < 2_000)
})

test('classifies missing placement only before native create dispatch', async () => {
  let calls = 0
  const services = {
    workspaceRegistry: new Map(),
    agentPresets: {
      async resolve(preset) {
        if (preset !== 'installed') throw Object.assign(new Error('Fixture preset'), { code: 'agent-preset/not-found' })
      },
    },
    sessionController: {
      async create() {
        calls++
        // The same label after the call entered does not prove preflight.
        throw Object.assign(new Error('Fixture nested error'), { code: 'workspace/not-found' })
      },
    },
  }
  const api = createSessions({ get: service => services[service] })
  const create = api.methods['session.create']
  await assert.rejects(create({ workspace_id: 'missing' }, client()), { code: ERROR.CREATE_WORKSPACE_NOT_FOUND })
  await assert.rejects(create({ preset: 'missing' }, client()), { code: ERROR.CREATE_PRESET_NOT_FOUND })
  assert.equal(calls, 0)
  await assert.rejects(create({ preset: 'installed' }, client()), { code: ERROR.UNAVAILABLE })
  assert.equal(calls, 1)
  api.close()
})

test('session create tolerates uninjected optional workspace and preset services', async () => {
  let creates = 0
  const controller = {
    async create() {
      creates++
      return { sessionId: 'created-fixture' }
    },
  }
  const api = createSessions({
    get(key) {
      if (key === 'workspaceRegistry' || key === 'agentPresets') {
        throw new Error(`cannot get property "${key}" without inject`)
      }
      return key === 'sessionController' ? controller : undefined
    },
  })
  const peer = client()
  // Optional services are only consulted for the placement they own: an
  // injection error cannot fail a create that requested neither a workspace
  // nor a preset.
  assert.deepEqual(await api.methods['session.create']({ cwd: '/fixture' }, peer), {
    session_id: 'created-fixture', disposition: 'created',
  })
  assert.deepEqual(await api.methods['session.create']({ workspace_id: 'workspace-1' }, peer), {
    session_id: 'created-fixture', disposition: 'created',
  })
  assert.deepEqual(await api.methods['session.create']({ preset: 'installed' }, peer), {
    session_id: 'created-fixture', disposition: 'created',
  })
  assert.equal(creates, 3)
  api.close()
})

test('session fork tolerates an absent or unreadable workspace registry', async () => {
  for (const registry of [
    () => { throw new Error('cannot get property "workspaceRegistry" without inject') },
    () => ({ list() { throw new Error('registry unavailable') } }),
  ]) {
    let forks = 0
    const controller = {
      async fork(request) {
        forks++
        assert.equal(request.sessionId, 'session-1')
        return { sessionId: 'forked-fixture' }
      },
    }
    const api = createSessions({
      get(key) {
        if (key === 'workspaceRegistry') return registry()
        return key === 'sessionController' ? controller : undefined
      },
    })
    // Workspace attachment is best-effort; neither an injection error nor an
    // unreadable registry can block the native fork.
    assert.deepEqual(
      await api.methods['session.fork']({ session_id: 'session-1' }, client()),
      { session_id: 'forked-fixture', parent_session_id: 'session-1' },
    )
    assert.equal(forks, 1)
    api.close()
  }
})

test('resumes a reverse projection at an exclusive position without moving its cut', async () => {
  const { call, session, trace, capabilities } = makeFixture()
  assert.ok(capabilities.includes('session.history_before_seq'))
  const params = { ...session, through_seq: 9, before_seq: 8, limit: 1 }
  const page = await call('session.history', params)
  assert.equal(page.head_seq, 9)
  assert.deepEqual(page.events.map(event => event.seq), [7])
  assert.equal(trace.at(-1)[1].beforeSeq, 8)
  assert.equal(trace.at(-1)[1].throughSeq, 9)
  await assert.rejects(call('session.history', { ...session, before_seq: 8 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.history', { ...params, before_seq: 11 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.history', { ...params, after_seq: 4 }), { code: ERROR.INVALID_PARAMS })
})

test('binds native create, fork, state, and fixed-cut chronological history', async () => {
  const { call, session, state, trace } = makeFixture()
  assert.deepEqual(await call('session.create', { cwd: '/fixture', preset: 'preset' }), {
    session_id: 'new-session', disposition: 'created',
  })
  assert.deepEqual(trace.at(-1)[1], { cwd: '/fixture', agentPreset: 'preset' })
  const reused = await call('session.create', { preferred_session_id: session.session_id, workspace_id: 'workspace' })
  assert.equal(reused.disposition, 'reused')
  await assert.rejects(call('session.create', { cwd: '/fixture', workspace_id: 'workspace' }), { code: ERROR.INVALID_PARAMS })
  assert.deepEqual(await call('session.fork', { ...session, at_seq: 9 }), {
    session_id: 'forked-session', parent_session_id: session.session_id,
  })
  assert.deepEqual(await call('session.state', session), { state })
  const first = await call('session.history', session)
  assert.deepEqual(first.events.map(event => event.seq), [8, 9])
  assert.equal(first.has_more, true)
  assert.equal(first.head_seq, 9)
  const pinned = await call('session.history', { ...session, through_seq: 9 })
  assert.equal(pinned.head_seq, 9)
  assert.equal(trace.at(-1)[1].throughSeq, 9)
  await assert.rejects(call('session.history', { ...session, through_seq: 10, cursor: first.next_cursor }), {
    code: ERROR.INVALID_PARAMS,
  })

  assert.deepEqual(await call('session.history', { ...session, cursor: first.next_cursor }), {
    events: [event(7).event], head_seq: 9, has_more: false,
  })
  assert.equal(trace.at(-1)[1].throughSeq, 9)
  assert.equal(trace.at(-1)[1].beforeSeq, 8)
  await assert.rejects(call('session.history', { session_id: 'other', cursor: first.next_cursor }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('rejects canonical history cursors with a malformed shape', async () => {
  const { call, session } = makeFixture()
  const { cursorFor } = await import('../src/session-values.js')
  const cursor = ['history', session.session_id, 9, 9]
  assert.deepEqual(await call('session.history', { ...session, cursor: cursorFor(cursor) }), {
    events: [event(7).event], head_seq: 9, has_more: false,
  })
  for (const malformed of [
    [...cursor, 'extra'],
    cursor.slice(0, 3),
    ['history', 123, 9, 9],
    ['history', session.session_id, '9', 9],
    ['history', session.session_id, 9.5, 9],
  ]) {
    await assert.rejects(
      call('session.history', { ...session, cursor: cursorFor(malformed) }),
      { code: ERROR.INVALID_PARAMS },
      JSON.stringify(malformed),
    )
  }
})

test('an oversized history item is reported as a response size failure', async () => {
  const { call, controller, session } = makeFixture()
  // The Host turns RESPONSE_TOO_LARGE into payload_too_large so a client knows
  // the message cannot be delivered in a page rather than treating the read as
  // an uncertain, retryable source failure. Inventory keeps LIMIT_EXCEEDED.
  controller.events = async () => ({
    cursor: 9,
    records: [event(9, 'user/message', { content: [{ type: 'text', text: 'a'.repeat(8 * 1024 * 1024) }] })],
    hasMore: false,
  })
  await assert.rejects(call('session.history', session), { code: ERROR.RESPONSE_TOO_LARGE })
  await assert.rejects(call('session.history', { ...session, after_seq: 8 }), { code: ERROR.RESPONSE_TOO_LARGE })
})

test('binds prompt admission, target turn checks, interrupt, and independent waits', async () => {
  const { call, controller, session, trace, state } = makeFixture()
  assert.deepEqual(await call('session.send', {
    ...session, content: 'fixture', request_id: 'request', mode: 'steer', expected_turn: '3',
  }), { outcome: 'accepted', message_id: 'request' })
  assert.deepEqual(trace.at(-1)[1].content, [{ type: 'text', text: 'fixture' }])
  assert.equal(trace.at(-1)[1].mode, 'steer')
  await assert.rejects(call('session.send', { ...session, mode: 'replace', content: 'fixture' }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.send', { ...session, content: ' ' }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.send', { ...session, content: false }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.send', { ...session, content: [null] }), { code: ERROR.INVALID_PARAMS })
  await call('session.send', { ...session, attachments: [{ type: 'image', mediaType: 'image/png', data: 'AA==' }] })
  await assert.rejects(call('session.cancel', { ...session, expected_turn: 2 }), { code: ERROR.GUARD_MISMATCH })
  assert.deepEqual(await call('session.cancel', { ...session, expected_turn: 3 }), { outcome: 'accepted' })
  const stopped = await call('session.wait', { ...session, timeout_ms: 5, after_seq: 9, limit: 1 })
  assert.deepEqual(stopped.state, state)
  assert.deepEqual(trace.at(-1)[1], { sessionId: session.session_id, timeoutMs: 5, afterSeq: 9, maxMessages: 1 })
  assert.deepEqual(await call('session.wait_state', session), { state })
  const peer = client()
  const waiting = call('session.wait', session, peer)
  const rejected = assert.rejects(waiting, { code: ERROR.UNAVAILABLE })
  await assert.rejects(call('session.wait', session, peer), { code: ERROR.LIMIT_EXCEEDED })
  assert.deepEqual(await call('session.cancel_wait', session), { outcome: 'not_pending' })
  assert.deepEqual(await call('session.cancel_wait', session, peer), { outcome: 'cancelled' })
  await rejected
  const first = { ...session, wait_id: 'first' }
  const second = { ...session, wait_id: 'second' }
  const firstWait = assert.rejects(call('session.wait', first, peer), { code: ERROR.UNAVAILABLE })
  const secondWait = assert.rejects(call('session.wait', second, peer), { code: ERROR.UNAVAILABLE })
  assert.deepEqual(await call('session.cancel_wait', first, peer), { outcome: 'cancelled' })
  await firstWait
  assert.deepEqual(await call('session.cancel_wait', first, peer), { outcome: 'not_pending' })
  assert.deepEqual(await call('session.cancel_wait', second, peer), { outcome: 'cancelled' })
  await secondWait
  controller.prompt = async () => { throw Object.assign(new Error('native payload'), { code: 'session/attachment-invalid' }) }
  await assert.rejects(call('session.send', { ...session, content: 'fixture' }), {
    code: ERROR.INVALID_PARAMS, message: 'invalid native request',
  })
})

test('leaves prompt admission uncertain without a positive acknowledgement', async () => {
  const { call, controller, session } = makeFixture()
  for (const receipt of [undefined, { accepted: false }, {}]) {
    controller.prompt = async () => receipt
    assert.deepEqual(await call('session.send', { ...session, content: 'fixture' }), { outcome: 'unknown' })
  }
})

test('session.wait accepts the native all-records after_seq cursor of -1', async () => {
  // DSH 0.2.2-rc.1 and 0.3 accept afterSeq >= -1 and treat -1 like omission;
  // session.history already exposes the same forward bound.
  const { call, session, trace } = makeFixture()
  const stopped = await call('session.wait', { ...session, timeout_ms: 5, after_seq: -1 })
  assert.equal(stopped.reason, 'timeout')
  assert.equal(trace.at(-1)[1].afterSeq, -1)
  await assert.rejects(call('session.wait', { ...session, timeout_ms: 5, after_seq: -2 }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('watches provide baselines and isolates resume gaps and disposal to the owning client', async () => {
  const { call, session } = makeFixture()
  const first = []
  const second = []
  const peerA = client((...notice) => first.push(notice))
  const peerB = client((...notice) => second.push(notice))
  const watchA = await call('session.watch', { ...session, from_seq: 0 }, peerA)
  const watchB = await call('session.watch', { ...session, from_seq: 9 }, peerB)
  assert.equal(watchA.baseline_seq, 9)
  assert.notEqual(watchA.watch_id, watchB.watch_id)
  assert.deepEqual(first, [])
  await setImmediate()
  assert.equal(first[0][0], 'session.gap')
  assert.equal(first[0][1].reason, 'resume_unavailable')
  assert.deepEqual(second.map(([method]) => method), ['session.event', 'session.event'])
  assert.equal(second[1][1].seq, 10)
  assert.equal(first[1][1].watch_id, watchA.watch_id)
  assert.deepEqual(await call('session.unwatch', watchB, peerA), { ok: true })
  assert.equal(peerB.cleanups.size, 1)
  assert.deepEqual(await call('session.unwatch', watchA, peerA), { ok: true })
  assert.equal(peerA.cleanups.size, 0)
  peerB.close.abort()
  await setImmediate()
  assert.equal(peerB.cleanups.size, 0)
})

test('watch resume below the delivered cursor signals a gap instead of dropping snapshot events', async () => {
  // The opening snapshot carries no records; only a client already at the
  // baseline cursor can resume without a history refresh.
  for (const fromSeq of [7, 8]) {
    const { call, session } = makeFixture()
    const frames = []
    const peer = client((...notice) => frames.push(notice))
    const watch = await call('session.watch', { ...session, from_seq: fromSeq }, peer)
    await setImmediate()
    assert.equal(watch.baseline_seq, 9)
    const gaps = frames.filter(([method]) => method === 'session.gap')
    assert.equal(gaps.length, 1, `from_seq ${fromSeq}: ${JSON.stringify(frames.map(([method]) => method))}`)
    assert.equal(gaps[0][1].reason, 'resume_unavailable')
    assert.equal(gaps[0][1].latest_seq, 9)
  }
})

test('Watch links committed content only to the matching native attempt and sequence', async () => {
  for (const [settledSequence, attempt] of [[1, 'attempt'], [2, undefined]]) {
    const frames = []
    const done = Promise.withResolvers()
    const controller = {
      async *follow() {
        yield { type: 'snapshot', cursor: 0, records: [] }
        yield { type: 'assistant-stream', frame: { type: 'chunk', attemptId: 'attempt' } }
        yield event(1, 'assistant/message')
        yield { type: 'assistant-stream', frame: {
          type: 'end', attemptId: 'attempt',
          outcome: { kind: 'committed', eventType: 'assistant/message', seq: settledSequence },
        } }
      },
    }
    const app = createSessions({ sessionController: controller })
    await app.methods['session.watch']({ session_id: 'watched' }, client((method, params) => {
      if (method === 'session.event') frames.push(params.event)
      if (method === 'session.gap') done.resolve()
    }))
    await done.promise
    assert.equal(frames.length, 4)
    assert.equal(frames[2].event.type, 'assistant/message')
    assert.equal(frames[2].attempt_id, attempt)
    assert.equal(frames[3].frame.type, 'end')
    app.close()
  }
})

test('watch failures create an isolated gap and release their iterator', async () => {
  const { call, controller, session } = makeFixture()
  const frames = []
  const peer = client((...notice) => frames.push(notice))
  controller.follow = async function* () {
    yield { type: 'snapshot', cursor: 9, records: [], hasMore: false }
    throw new Error('native stream ended')
  }
  await call('session.watch', session, peer)
  await setImmediate()
  assert.equal(frames[1][1].reason, 'native_watch_unavailable')
  assert.equal(peer.cleanups.size, 0)
  controller.follow = async function* () {}
  await assert.rejects(call('session.watch', session, peer), { code: ERROR.UNAVAILABLE })
})

test('models publish route data and accurately report pending and default resolution', async () => {
  const { call, controller, session, trace, selection } = makeFixture()
  const normalized = { provider: selection.provider, model: selection.model, effort: selection.reasoningEffort }
  assert.deepEqual((await call('model.list')).default_selection, normalized)
  assert.deepEqual(await call('model.read', session), {
    pending: null, last_used: normalized, default_selection: normalized, default_is_fallback: false, next: normalized, pending_known: false,
  })
  let catalogCalls = 0
  controller.modelCatalog = async () => {
    catalogCalls += 1
    return { default: selection, groups: [], failures: [] }
  }
  assert.deepEqual(await call('model.select', { ...session, ...normalized }), {
    selected: normalized, effect_scope: 'session_and_source_default_attempt', default_persistence: 'unconfirmed',
  })
  assert.equal(catalogCalls, 0)
  assert.equal(trace.at(-1)[1].reasoningEffort, 'high')
  controller.selectModel = async request => {
    trace.push(['model', request])
    if (request.model !== selection.model) throw Object.assign(new Error('model unavailable'), { code: 'session/model-unavailable' })
    return { selected: selection }
  }
  await assert.rejects(
    call('model.select', { ...session, provider: selection.provider, model: 'missing-model' }),
    { code: ERROR.INVALID_PARAMS },
  )
  assert.equal(catalogCalls, 1)
  controller.projections = async () => ({ kind: 'sequenced', values: { modelSelection: { next: null, lastUsed: null } } })
  assert.equal((await call('model.read', session)).default_is_fallback, true)
  controller.projections = async () => null
  await assert.rejects(call('model.read', session), { code: ERROR.NOT_FOUND })
  controller.projections = async () => ({ kind: 'cached' })
  await assert.rejects(call('model.read', session), { code: ERROR.UNAVAILABLE })
  controller.modelCatalog = async () => ({ failures: [{ id: 'provider', name: 'Provider' }], groups: [] })
  assert.deepEqual((await call('model.list')).failures, [{ id: 'provider', name: 'Provider', code: 'unavailable' }])
  controller.selectModel = async () => {
    throw Object.assign(new Error('provider unavailable'), { code: 'session/model-unavailable' })
  }
  await assert.rejects(call('model.select', { ...session, provider: 'provider', model: 'model' }), { code: ERROR.INVALID_PARAMS })
})

test('models use modelController.catalog on DSH 0.3+ and omit catalog methods when unavailable', async () => {
  const selection = { provider: 'provider-v3', model: 'model-v3', reasoningEffort: 'xhigh' }
  const normalized = { provider: selection.provider, model: selection.model, effort: selection.reasoningEffort }
  const session = { session_id: 'session-v3' }
  const selectCalls = []
  let v3CatalogCalls = 0
  const sessionController = {
    projections: async () => ({ kind: 'sequenced', values: { modelSelection: { lastUsed: selection, next: selection } } }),
    selectModel: async request => {
      selectCalls.push(request)
      if (request.model !== selection.model) {
        throw Object.assign(new Error('model unavailable'), { code: 'session/model-unavailable' })
      }
      return { selected: selection }
    },
  }
  const modelController = {
    catalog: async () => {
      v3CatalogCalls += 1
      return {
        default: selection,
        routableProviders: [selection.provider],
        groups: [{ id: selection.provider, name: 'Provider V3', models: [{ id: selection.model, name: 'Model V3' }] }],
        failures: [],
      }
    },
  }
  const services = { sessionController, modelController }
  const api = createSessions({ get: key => services[key] })
  const call = (name, params = {}) => api.methods[name](params, client())

  assert.equal((await call('model.list')).default_selection.effort, 'xhigh')
  assert.deepEqual((await call('model.read', session)).default_selection, normalized)
  const catalogBeforeSelect = v3CatalogCalls
  assert.deepEqual((await call('model.select', { ...session, ...normalized })).selected, normalized)
  assert.equal(selectCalls.length, 1)
  assert.equal(v3CatalogCalls, catalogBeforeSelect)
  await assert.rejects(
    call('model.select', { ...session, provider: selection.provider, model: 'unknown' }),
    { code: ERROR.INVALID_PARAMS },
  )
  assert.equal(selectCalls.length, 2)
  assert.equal(v3CatalogCalls, catalogBeforeSelect + 1)
  api.close()

  let legacyCalls = 0
  const preferred = createSessions({
    sessionController: { ...sessionController, modelCatalog: async () => { legacyCalls += 1; return { default: selection, groups: [], failures: [] } } },
    modelController,
  })
  assert.equal((await preferred.methods['model.list']({}, client())).default_selection.provider, selection.provider)
  assert.equal(legacyCalls, 0)
  preferred.close()

  const withoutCatalog = createSessions({ get: key => key === 'sessionController' ? sessionController : undefined })
  assert.equal(withoutCatalog.methods['model.list'], undefined)
  assert.equal(withoutCatalog.methods['model.read'], undefined)
  assert.deepEqual((await withoutCatalog.methods['model.select']({ ...session, ...normalized }, client())).selected, normalized)
  withoutCatalog.close()
})

test('model catalog falls back when older DSH refuses uninjected modelController access', async () => {
  const selection = { provider: 'provider-v2', model: 'model-v2', reasoningEffort: 'medium' }
  const sessionController = {
    modelCatalog: async () => ({ default: selection, groups: [], failures: [] }),
    projections: async () => ({ kind: 'sequenced', values: { modelSelection: { lastUsed: selection, next: selection } } }),
  }
  const api = createSessions({
    get(key) {
      if (key === 'modelController') {
        throw new Error('cannot get property "modelController" without inject')
      }
      return key === 'sessionController' ? sessionController : undefined
    },
  })
  const result = await api.methods['model.list']({}, client())
  assert.equal(result.default_selection.provider, selection.provider)
  assert.equal(result.default_selection.model, selection.model)
  api.close()
})

test('queue operations serialize by session and enforce a version before native mutation', async () => {
  const { call, session, state, trace } = makeFixture()
  const { version } = await call('queue.read', session)
  const update = { ...session, expected_version: version, item_id: 'item' }
  const edited = call('queue.update', { ...update, op: 'edit', content: 'replacement' })
  const stale = call('queue.update', { ...update, op: 'remove' })
  await assert.rejects(stale, { code: ERROR.VERSION_MISMATCH })
  assert.notEqual((await edited).version, version)
  state.running = false
  await assert.rejects(call('queue.update', { ...update, expected_version: undefined, op: 'promote' }), { code: ERROR.GUARD_MISMATCH })
  state.running = true
  await call('queue.update', { ...update, expected_version: undefined, op: 'promote' })
  assert.equal(trace.at(-1)[1].action.kind, 'steer')
  await assert.rejects(call('queue.update', { ...update, expected_version: undefined, op: 'promote' }), { code: ERROR.GUARD_MISMATCH })
  assert.deepEqual((await call('queue.update', { ...update, expected_version: undefined, op: 'remove' })).items, [])
  await assert.rejects(call('queue.update', { ...update, expected_version: undefined, op: 'remove' }), { code: ERROR.NOT_FOUND })
  await assert.rejects(call('queue.update', { ...update, op: 'move' }), { code: ERROR.INVALID_PARAMS })
  state.queue = null
  await assert.rejects(call('queue.read', session), { code: ERROR.UNAVAILABLE })
})


test('retains uncertainty when promotion removed the occurrence before failing', async () => {
  const { call, controller, session, state } = makeFixture()
  const update = { ...session, item_id: 'item', op: 'promote' }
  const refusal = () => { throw Object.assign(new Error('fixture'), { code: 'session/steer-unavailable' }) }
  controller.updateQueue = refusal
  await assert.rejects(call('queue.update', update), { code: ERROR.GUARD_MISMATCH })
  controller.updateQueue = () => {
    state.queue = []
    refusal()
  }
  assert.deepEqual(await call('queue.update', update), { outcome: 'unknown' })
})

test('refuses queue mutations without a source user submission', async () => {
  const { call, session, state, trace } = makeFixture()
  state.queue = [
    { id: 'system', placement: 'queued', content: [] },
    { id: 'context', placement: 'context', rpcId: 'source', content: [] },
  ]
  for (const item of state.queue) {
    for (const op of ['edit', 'remove', 'promote']) {
      await assert.rejects(call('queue.update', {
        ...session, item_id: item.id, op, content: 'fixture',
      }), { code: ERROR.GUARD_MISMATCH })
    }
  }
  assert.deepEqual(trace, [])
})

test('omits queue RPCs when the profile opts out', () => {
  const { capabilities, methods } = makeFixture({ pendingQueueEnabled: false })
  assert.ok(!capabilities.includes('queue'))
  assert.ok(!methods['queue.read'])
  assert.ok(!methods['queue.update'])
})

test('history repairs advance from an exclusive sequence to the same fixed head', async () => {
  const { call, controller, session, capabilities } = makeFixture()
  assert.ok(capabilities.includes('session.history_forward'))
  let head = 9
  controller.events = async ({ throughSeq, maxMessages }) => {
    const cursor = throughSeq ?? head
    const start = Math.max(0, cursor - maxMessages + 1)
    const records = Array.from({ length: cursor - start + 1 }, (_, index) => event(start + index))
    return { cursor, records, hasMore: start > 0 }
  }
  const first = await call('session.history', { ...session, after_seq: 5, limit: 2 })
  assert.deepEqual(first.events.map(item => item.seq), [6, 7])
  assert.equal(first.next_cursor, 'seq:7')
  assert.equal(first.head_seq, 9)
  assert.equal(first.has_more, true)
  head = 13
  const last = await call('session.history', { ...session, after_seq: 7, through_seq: first.head_seq, limit: 2 })
  assert.deepEqual(last.events.map(item => item.seq), [8, 9])
  assert.equal(last.head_seq, 9)
  assert.equal(last.has_more, false)
  assert.equal(last.next_cursor, undefined)
  await assert.rejects(call('session.history', { ...session, after_seq: 10, through_seq: 9 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.history', { ...session, after_seq: 5, cursor: 'older' }), { code: ERROR.INVALID_PARAMS })
})

test('expected_turn paginates backwards when a running turn has more than 200 events', async () => {
  const { call, controller, session } = makeFixture()
  const allRecords = [
    { event: { seq: 1, type: 'turn/start', data: { turn: 3 } } },
    ...Array.from({ length: 205 }, (_, index) => ({
      event: { seq: index + 2, type: 'tool/result', data: { callId: `call-${index}` } },
    })),
  ]
  controller.events = async ({ throughSeq, beforeSeq, maxMessages = 200 }) => {
    const upper = throughSeq ?? allRecords.at(-1).event.seq
    const filtered = allRecords.filter(record =>
      record.event.seq <= upper && (beforeSeq === undefined || record.event.seq < beforeSeq),
    )
    const slice = filtered.slice(-maxMessages)
    return {
      cursor: upper,
      records: slice,
      hasMore: filtered.length > slice.length,
    }
  }
  assert.deepEqual(await call('session.send', {
    ...session, content: 'steer long turn', request_id: 'req-long', mode: 'steer', expected_turn: 3,
  }), { outcome: 'accepted', message_id: 'req-long' })
  await assert.rejects(call('session.cancel', { ...session, expected_turn: 2 }), {
    code: ERROR.GUARD_MISMATCH,
  })
})

test('maps definite DSH 0.3 native rejections to protocol codes', async () => {
  const { call, controller, session, selection } = makeFixture()
  const failure = code => async () => { throw Object.assign(new Error('native failure'), { code }) }

  // A preset mount runs after the Session header is written, so placement and
  // preset lookup errors that mount can also raise stay uncertain on create.
  for (const code of ['workspace/not-found', 'agent-preset/not-found', 'agent-preset/invalid']) {
    controller.create = failure(code)
    await assert.rejects(call('session.create', { preset: 'fixture' }), { code: ERROR.UNAVAILABLE })
  }
  for (const code of ['agent-preset/no-default', 'agent-preset/conflict']) {
    controller.create = failure(code)
    await assert.rejects(call('session.create', { preset: 'fixture' }), { code: ERROR.CREATE_PRESET_NOT_FOUND })
  }
  controller.create = failure('session/conflict')
  await assert.rejects(call('session.create', { preferred_session_id: 'session-test', cwd: '/other' }), {
    code: ERROR.GUARD_MISMATCH,
  })
  controller.create = failure('session/agent-busy')
  await assert.rejects(call('session.create', { preferred_session_id: 'session-test' }), {
    code: ERROR.GUARD_MISMATCH,
  })

  for (const code of ['agent-preset/not-found', 'agent-preset/no-default', 'agent-preset/invalid', 'agent-preset/conflict']) {
    controller.fork = failure(code)
    await assert.rejects(call('session.fork', session), { code: ERROR.INVALID_PARAMS })
  }
  controller.fork = failure('session/migration-required')
  await assert.rejects(call('session.fork', session), { code: ERROR.ALREADY_RESOLVED })
  controller.fork = failure('session/fork-unavailable')
  await assert.rejects(call('session.fork', session), { code: ERROR.GUARD_MISMATCH })

  controller.prompt = failure('session/agent-busy')
  await assert.rejects(call('session.send', { ...session, content: 'fixture' }), { code: ERROR.GUARD_MISMATCH })
  controller.prompt = failure('session/writer-held')
  await assert.rejects(call('session.send', { ...session, content: 'fixture' }), { code: ERROR.GUARD_MISMATCH })
  controller.prompt = failure('session/model-unavailable')
  await assert.rejects(call('session.send', { ...session, content: 'fixture' }), { code: ERROR.INVALID_PARAMS })
  controller.cancel = failure('session/agent-busy')
  await assert.rejects(call('session.cancel', session), { code: ERROR.GUARD_MISMATCH })

  controller.selectModel = failure('session/model-unavailable')
  await assert.rejects(call('model.select', { ...session, ...normalizedSelection(selection) }), {
    code: ERROR.INVALID_PARAMS,
  })
  controller.state = failure('session/agent-busy')
  await assert.rejects(call('session.state', session), { code: ERROR.GUARD_MISMATCH })

  // Failures that may follow a mutation stay unproven to the client.
  controller.prompt = failure('gateway/internal')
  await assert.rejects(call('session.send', { ...session, content: 'fixture' }), { code: ERROR.UNAVAILABLE })
  controller.fork = failure('session/workspace-attach-failed')
  await assert.rejects(call('session.fork', session), { code: ERROR.UNAVAILABLE })
})

function normalizedSelection(selection) {
  return { provider: selection.provider, model: selection.model, effort: selection.reasoningEffort }
}
