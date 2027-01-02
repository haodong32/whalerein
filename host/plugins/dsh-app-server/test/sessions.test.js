import assert from 'node:assert/strict'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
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

function native(seq, type, data) {
  return { type: 'event', event: { type, seq, time: 1_000 + seq, data } }
}

const historyEvent = (seq, id, text) => native(seq, 'user/message', {
  id,
  source: { kind: 'user', rpcId: id },
  content: [{ type: 'text', text }],
})

function historyRecords() {
  return [
    historyEvent(1, 'rpc-1', 'hello'),
    native(2, 'turn/start', { turn: 1 }),
    native(3, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'hi' }] } }),
    native(4, 'turn/end', { turn: 1, reason: { kind: 'completed' } }),
  ]
}

/** Native reverse paging: `beforeSeq` is exclusive, `throughSeq` pins the cut. */
function pageReader(records, head = records.at(-1)?.event.seq ?? 0) {
  return async ({ throughSeq, beforeSeq, maxMessages }) => {
    const upper = throughSeq ?? head
    const filtered = records.filter(record =>
      record.event.seq <= upper && (beforeSeq === undefined || record.event.seq < beforeSeq))
    const slice = filtered.slice(-maxMessages)
    return { cursor: upper, records: slice, hasMore: slice.length < filtered.length }
  }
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
    resolveAgent: async sessionId => ({ session: { id: sessionId } }),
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
  assert.deepEqual(first.items, rows.slice(0, 1).map(row => ({
    session_id: row.sessionId,
    title: '',
    updated_at_unix_ms: 0,
    running: true,
    queued_prompts: 1,
    archived: false,
    needs_confirmation: false,
  })))
  assert.equal(first.complete, true)
  const second = await call('session.list', { limit: 1, cursor: first.next_cursor })
  assert.deepEqual(second.items.map(item => item.session_id), ['session-other'])
  assert.equal(second.next_cursor, undefined)
  await assert.rejects(call('session.list', { limit: 0 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.list', { cursor: 'invalid' }), { code: ERROR.INVALID_PARAMS })
  rows.reverse()
  await assert.rejects(call('session.list', { cursor: first.next_cursor }), { code: ERROR.GUARD_MISMATCH })
  rows[0].projections = { values: { title: 'a'.repeat(8 * 1024 * 1024) } }
  await assert.rejects(call('session.list', { limit: 1 }), { code: ERROR.LIMIT_EXCEEDED })
  rows[0].projections = { values: { title: 'fixture title', userQuestions: rows[0].title } }
  const summary = await call('session.list', { limit: 1, summary_only: true })
  assert.equal(summary.items[0].title, 'fixture title')
  assert.equal(summary.items[0].session_id, rows[0].sessionId)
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
  assert.deepEqual(page.items.map(row => row.session_id), ['session-test'])
})

test('marks sessions archived by the workspace registry in summaries and full listings', async () => {
  const { call } = makeFixture({}, { workspaceRegistry: { archivedSessionIds: ['session-other'] } })
  const first = await call('session.list', { limit: 1, summary_only: true })
  assert.deepEqual(first.items.map(item => [item.session_id, item.archived]), [['session-test', false]])
  const second = await call('session.list', { limit: 1, summary_only: true, cursor: first.next_cursor })
  assert.deepEqual(second.items.map(item => [item.session_id, item.archived]), [['session-other', true]])
  const full = await call('session.list', {})
  assert.deepEqual(full.items.map(item => [item.session_id, item.archived]), [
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
  assert.deepEqual((await call('session.list', {})).items.map(row => row.session_id), ['main', 'rewind'])
  const first = await call('session.list', { limit: 1 })
  assert.deepEqual(first.items.map(row => row.session_id), ['main'])
  assert.ok(first.next_cursor)
  assert.deepEqual((await call('session.list', { limit: 1, cursor: first.next_cursor })).items.map(row => row.session_id), ['rewind'])
  const reads = []
  controller.state = async ({ sessionId }) => {
    reads.push(sessionId)
    return { running: sessionId === 'main', queue: [] }
  }
  assert.deepEqual((await call('session.list', { summary_only: true })).items.map(row => [row.session_id, row.running]), [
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
    item.session_id, item.running, item.queued_prompts,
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
      page.items.map(item => [item.session_id, item.needs_confirmation]),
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
        page.items.map(item => [item.session_id, item.needs_confirmation]),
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
    page.items.map(item => [item.session_id, item.running, item.queued_prompts]),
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

test('returns normalized turn history with projected cursors and a pinned cut', async () => {
  const { call, controller, session, capabilities } = makeFixture()
  assert.ok(capabilities.includes('session.history_before_seq'))
  controller.events = pageReader(historyRecords())
  const page = await call('session.history', session)
  assert.equal(page.projection_id, 'whalerein/app-server/v1')
  assert.equal(page.head_seq, 4)
  assert.equal(page.has_more, false)
  assert.deepEqual(page.messages.map(message => [message.message_id, message.role]), [
    ['rpc-1', 'user'], ['a1', 'assistant'],
  ])
  // One message per page: the oldest end is retained and the continuation is a
  // projected cursor that resumes at the retained boundary.
  const newest = await call('session.history', { ...session, limit: 1 })
  assert.equal(newest.messages.at(-1).message_id, 'a1')
  assert.equal(newest.has_more, true)
  assert.match(newest.next_cursor, /^dsh-projected:4:/)
  const older = await call('session.history', { ...session, limit: 1, cursor: newest.next_cursor })
  assert.deepEqual(older.messages.map(message => message.message_id), ['rpc-1'])
  assert.equal(older.has_more, false)
  // A provided cut must agree with the projected head.
  assert.equal((await call('session.history', { ...session, through_seq: 4 })).head_seq, 4)
  await assert.rejects(call('session.history', { ...session, through_seq: 5, cursor: newest.next_cursor }), {
    code: ERROR.GUARD_MISMATCH,
  })
  await assert.rejects(call('session.history', { ...session, before_seq: 3 }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(call('session.history', { ...session, through_seq: 4, before_seq: 9 }), {
    code: ERROR.INVALID_PARAMS,
  })
  await assert.rejects(call('session.history', { ...session, before_seq: 3, after_seq: 1 }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('binds native create, fork, normalized state, and fixed-cut history', async () => {
  const { call, controller, session, trace } = makeFixture()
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
  assert.deepEqual(await call('session.state', session), {
    state: { running: true, active: true, phase: 'running' },
  })
  controller.state = async () => ({ running: false, active: true, turnId: 'turn-7', queue: [], pendingInput: ['message', 'question'] })
  assert.deepEqual(await call('session.state', session), {
    state: { running: false, active: true, turn_id: 'turn-7', phase: 'idle' },
  })
  controller.state = async () => ({ running: false, active: false })
  assert.deepEqual(await call('session.state', session), {
    state: { running: false, active: false, phase: 'inactive' },
  })
  controller.events = pageReader(historyRecords())
  const first = await call('session.history', session)
  assert.deepEqual(first.messages.map(message => message.message_id), ['rpc-1', 'a1'])
  assert.equal(first.head_seq, 4)
  assert.equal(first.has_more, false)
  assert.equal(first.projection_id, 'whalerein/app-server/v1')
  const pinned = await call('session.history', { ...session, through_seq: 3 })
  assert.equal(pinned.head_seq, 3)
  assert.deepEqual(pinned.messages.map(message => message.message_id), ['rpc-1', 'a1'])
  assert.equal(pinned.has_more, false)
})

test('rejects malformed or foreign history cursors', async () => {
  const { call, controller, session } = makeFixture()
  controller.events = pageReader(historyRecords())
  const { cursorFor } = await import('../src/session-values.js')
  const legacy = cursorFor(['history', session.session_id, 4, 3])
  const page = await call('session.history', { ...session, cursor: legacy })
  assert.deepEqual(page.messages.map(message => message.message_id), ['rpc-1'])
  assert.equal(page.has_more, false)
  for (const malformed of [
    ['history', session.session_id, 4, 3, 'extra'],
    ['history', 123, 4, 3],
    ['history', session.session_id, '4', 3],
    ['history', session.session_id, 4.5, 3],
    ['history', session.session_id, 2, 4],
  ]) {
    await assert.rejects(
      call('session.history', { ...session, cursor: cursorFor(malformed) }),
      { code: ERROR.INVALID_PARAMS },
      JSON.stringify(malformed),
    )
  }
  for (const cursor of ['dsh-projected:bad', cursorFor(['list', 'x', 0])]) {
    await assert.rejects(call('session.history', { ...session, cursor }), { code: ERROR.INVALID_PARAMS })
  }
  await assert.rejects(call('session.history', { session_id: 'other', cursor: legacy }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('an oversized single-message history page is reported as a response size failure', async () => {
  // The Host turns RESPONSE_TOO_LARGE into payload_too_large so a client knows
  // a single message cannot be delivered in a frame rather than treating the
  // read as an uncertain, retryable source failure. Inventory keeps LIMIT_EXCEEDED.
  // Multi-message pages are budgeted to PAGE_BUDGET and paginate cleanly; only
  // a single message that exceeds PAGE_BUDGET fails with RESPONSE_TOO_LARGE.
  const oversized = {
    promoteMessages: async messages => messages.map(msg => ({ ...msg, text: 'a'.repeat(9 * 1024 * 1024) })),
  }
  const { call, controller, session } = makeFixture({ workspaceImages: oversized })
  const records = [historyEvent(5, 'huge-5', 'hi')]
  controller.events = pageReader(records)
  await assert.rejects(call('session.history', session), { code: ERROR.RESPONSE_TOO_LARGE })
  await assert.rejects(call('session.history', { ...session, after_seq: 4 }), { code: ERROR.RESPONSE_TOO_LARGE })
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
  assert.deepEqual(stopped.state, { active: true, running: true, queue_available: true, pending_input: [] })
  assert.deepEqual(trace.at(-1)[1], { sessionId: session.session_id, timeoutMs: 5, afterSeq: 9, maxMessages: 1 })
  assert.deepEqual(await call('session.wait_state', session), {
    state: { active: true, running: true, queue_available: true, pending_input: [] },
  })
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
  assert.equal(typeof watchA.live_epoch, 'string')
  assert.notEqual(watchA.watch_id, watchB.watch_id)
  assert.deepEqual(first, [])
  await setImmediate()
  assert.equal(first[0][0], 'session.gap')
  assert.equal(first[0][1].reason, 'resume_unavailable')
  assert.deepEqual(second.map(([method]) => method), ['history.batch', 'history.batch'])
  assert.equal(first.at(-1)[1].watch_id, watchA.watch_id)
  // The opening snapshot is metadata only: history always comes from the
  // byte-bounded history page path.
  assert.deepEqual(second[0][1].messages, [])
  assert.equal(second[0][1].cursor, 'seq:9')
  assert.deepEqual(await call('session.unwatch', watchB, peerA), { ok: true })
  assert.equal(peerB.cleanups.size, 1)
  assert.deepEqual(await call('session.unwatch', watchB, peerB), { ok: true })
  assert.equal(peerB.cleanups.size, 0)
  assert.equal(peerA.cleanups.size, 1)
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
  for (const [settledSequence, attempt] of [[2, 'attempt'], [3, undefined]]) {
    const frames = []
    const done = Promise.withResolvers()
    const controller = {
      async *follow() {
        yield { type: 'snapshot', cursor: 0, records: [] }
        yield { type: 'assistant-stream', frame: {
          type: 'chunk', attemptId: 'attempt', revision: 1, index: 0,
          chunk: { type: 'text-delta', index: 0, text: 'hi' },
        } }
        yield native(1, 'turn/start', { turn: 1 })
        yield native(2, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'hi' }] } })
        yield { type: 'assistant-stream', frame: {
          type: 'end', attemptId: 'attempt', revision: 2,
          outcome: { kind: 'committed', eventType: 'assistant/message', seq: settledSequence },
        } }
      },
    }
    const app = createSessions({ sessionController: controller })
    const notices = []
    await app.methods['session.watch']({ session_id: 'watched' }, client((method, params) => {
      notices.push([method, params])
      if (method === 'session.gap') done.resolve()
    }))
    await done.promise
    const methods = notices.map(([method]) => method)
    assert.deepEqual(methods, ['history.batch', 'live.delta', 'run_phase', 'history.batch', 'live.ended', 'session.gap'])
    assert.equal(notices[1][1].attempt, 'attempt')
    assert.equal(notices[1][1].kind, 'text')
    assert.equal(notices[1][1].text, 'hi')
    assert.equal(notices[2][1].running, true)
    const committed = notices[3][1]
    assert.equal(committed.messages.length, 1)
    assert.equal(committed.messages[0].message_id, 'a1')
    assert.equal(committed.messages[0].origin_attempt, attempt)
    assert.equal(notices[4][1].committed, true)
    assert.equal(notices[4][1].committed_seq, settledSequence)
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
  const gaps = frames.filter(([method]) => method === 'session.gap')
  assert.equal(gaps.length, 1)
  assert.equal(gaps[0][1].reason, 'native_watch_unavailable')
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
  const records = Array.from({ length: 9 }, (_, index) => historyEvent(index + 1, `rpc-${index + 1}`, `m${index + 1}`))
  let head = 9
  controller.events = async ({ throughSeq, beforeSeq, maxMessages }) => {
    const upper = throughSeq ?? head
    const filtered = records.filter(record =>
      record.event.seq <= upper && (beforeSeq === undefined || record.event.seq < beforeSeq))
    const slice = filtered.slice(-maxMessages)
    return { cursor: upper, records: slice, hasMore: slice.length < filtered.length }
  }
  const first = await call('session.history', { ...session, after_seq: 5, limit: 2 })
  assert.deepEqual(first.messages.map(message => message.message_id), ['rpc-6', 'rpc-7'])
  assert.equal(first.next_cursor, 'seq:7')
  assert.equal(first.head_seq, 9)
  assert.equal(first.has_more, true)
  head = 13
  const last = await call('session.history', { ...session, after_seq: 7, through_seq: first.head_seq, limit: 2 })
  assert.deepEqual(last.messages.map(message => message.message_id), ['rpc-8', 'rpc-9'])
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

test('session.message_reply correlates a submission with its terminal turn and broker input', async () => {
  const { call, controller, session } = makeFixture()
  const events = [
    native(1, 'user/message', {
      id: 'u1', source: { kind: 'user', rpcId: 'cmd-1' }, content: [{ type: 'text', text: 'hi' }],
    }),
    native(2, 'turn/start', { turn: 1 }),
    native(3, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] } }),
  ]
  let state = { running: true, active: true, queue: [], pendingInput: [] }
  controller.state = async () => state
  controller.events = async ({ throughSeq, beforeSeq, maxMessages }) => {
    const upper = throughSeq ?? events.at(-1)?.event.seq ?? 0
    const filtered = events.filter(record =>
      record.event.seq <= upper && (beforeSeq === undefined || record.event.seq < beforeSeq))
    const slice = filtered.slice(-maxMessages)
    return { cursor: upper, records: slice, hasMore: slice.length < filtered.length }
  }
  const reply = submitted => call('session.message_reply', {
    session_id: session.session_id, submitted_message_id: submitted,
  })
  assert.deepEqual(await reply('cmd-1'), { state: 'pending' })
  state = { ...state, pendingInput: ['approval', 'question'] }
  assert.deepEqual(await reply('cmd-1'), { state: 'input_required', kinds: ['approval', 'question'] })
  events.push(native(4, 'turn/end', { turn: 1, reason: { kind: 'completed' } }))
  assert.deepEqual(await reply('cmd-1'), {
    state: 'committed',
    message_id: 'a1',
    source_locator: 'dsh:seq:3',
    projection_id: 'whalerein/dsh/v1',
  })
  // An id the source never observed is not "pending" even while the session
  // is running: pending requires observing the submission itself.
  assert.deepEqual(await reply('not-submitted'), { state: 'uncertain' })
  state = { running: false, active: false }
  assert.deepEqual(await reply('not-submitted'), { state: 'uncertain' })
  await assert.rejects(call('session.message_reply', { session_id: session.session_id }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('session.send accepts a bounded client_request_id without forwarding it', async () => {
  const { call, session, trace } = makeFixture()
  const accepted = await call('session.send', { ...session, content: 'fixture', client_request_id: 'cid-1' })
  assert.equal(accepted.outcome, 'accepted')
  assert.equal('client_request_id' in trace.at(-1)[1], false)
  await assert.rejects(
    call('session.send', { ...session, content: 'fixture', client_request_id: 'x'.repeat(129) }),
    { code: ERROR.INVALID_PARAMS },
  )
  await assert.rejects(
    call('session.send', { ...session, content: 'fixture', client_request_id: 5 }),
    { code: ERROR.INVALID_PARAMS },
  )
})

test('session.wait_state reports broker-owned approval and question input', async () => {
  const controller = {
    state: async () => ({ running: true, active: true, queue: [], pendingInput: ['message'] }),
  }
  const api = createSessions({ get: key => key === 'sessionController' ? controller : undefined }, {
    hasPendingApproval: sessionId => sessionId === 'sess',
  })
  assert.deepEqual(await api.methods['session.wait_state']({ session_id: 'sess' }, client()), {
    state: {
      active: true, running: true, queue_available: true, pending_input: ['other', 'approval'],
    },
  })
  api.close()
})

test('reverse history trims to max_bytes and resumes at the retained boundary', async () => {
  const { call, controller, session } = makeFixture()
  controller.events = pageReader([
    historyEvent(1, 'old', 'a'.repeat(3_500)),
    historyEvent(2, 'new', 'b'.repeat(3_500)),
  ])
  const first = await call('session.history', { ...session, limit: 10, max_bytes: 5 * 1024 })
  assert.deepEqual(first.messages.map(message => message.message_id), ['new'])
  assert.equal(first.has_more, true)
  assert.match(first.next_cursor, /^dsh-projected:2:/)
  const older = await call('session.history', {
    ...session, limit: 10, max_bytes: 5 * 1024, cursor: first.next_cursor,
  })
  assert.deepEqual(older.messages.map(message => message.message_id), ['old'])
  assert.equal(older.has_more, false)
})

test('paged history seeds retry state from older native pages', async () => {
  const { call, controller, session } = makeFixture()
  // The visible page starts after turn/start, but the retry it cancels lives on
  // an older page: a paged read must replay that retry lifecycle state so the
  // cancellation notice matches what a live watcher observed.
  const records = [
    native(1, 'turn/start', { turn: 1 }),
    native(2, 'llm/retry', { retryId: 'retry-1', turn: 1, step: 1 }),
    historyEvent(3, 'rpc-3', 'user question'),
    native(4, 'assistant/message', { message: { id: 'a4', content: [{ type: 'text', text: 'answer' }] } }),
    native(5, 'step/end', { turn: 1, step: 1 }),
    native(6, 'turn/end', { turn: 1, reason: { kind: 'completed' } }),
  ]
  controller.events = pageReader(records)
  const page = await call('session.history', { ...session, limit: 1 })
  assert.equal(page.has_more, true)
  assert.equal(page.messages.length, 1)
  const notice = page.messages[0]
  assert.equal(notice.role, 'notice')
  assert.equal(notice.blocks[0].type, 'notice')
  assert.equal(notice.blocks[0].category, 'retry')
  assert.equal(notice.blocks[0].state, 'cancelled')
})

function normalizedSelection(selection) {
  return { provider: selection.provider, model: selection.model, effort: selection.reasoningEffort }
}

/** Native DSH command runtime and skill catalog doubles. */
function commandServices({ result = { kind: 'success' } } = {}) {
  const calls = []
  return {
    calls,
    services: {
      commands: {
        list: () => [
          { name: 'compact', description: 'Compact the conversation', definitionId: 'def:compact' },
          { name: 'review', description: 'Review the diff', input: { hint: 'paths' } },
        ],
        find: (_agent, name) =>
          ['compact', 'review'].includes(name) ? { name } : undefined,
        execute: async (agent, line, attachments, signal) => {
          calls.push({ agent, line, attachments, aborted: signal.aborted })
          return { commandId: 'command-1', result }
        },
      },
      sessionSkillCatalog: {
        list: async ({ sessionId }) => ({
          skills: [
            { name: 'bug-patrol', description: 'Scan for bugs', modelInvocable: true },
            { name: 'office', description: 'Office files', modelInvocable: false },
          ],
          sessionId,
        }),
      },
    },
  }
}

test('commands.list publishes native commands and user-invocable skills', async () => {
  const { services } = commandServices()
  const fixture = makeFixture({}, services)
  assert.equal(fixture.capabilities.includes('commands.list'), true)
  const catalog = await fixture.call('commands.list', { session_id: fixture.session.session_id })
  assert.deepEqual(catalog, {
    entries: [
      {
        id: 'command:compact', triggerName: 'compact',
        description: 'Compact the conversation', kind: 'command', instant: true,
      },
      {
        id: 'command:review', triggerName: 'review',
        description: 'Review the diff', kind: 'command', instant: false,
      },
      {
        id: 'skill:bug-patrol', triggerName: 'bug-patrol',
        description: 'Scan for bugs', kind: 'skill', instant: false,
      },
      {
        id: 'skill:office', triggerName: 'office',
        description: 'Office files', kind: 'skill', instant: false,
      },
    ],
  })
})

test('commands.list is session-addressed and absent without a native catalog', async () => {
  const { services } = commandServices()
  const fixture = makeFixture({}, services)
  await assert.rejects(fixture.call('commands.list', {}), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(fixture.call('commands.list', { session_id: 5 }), { code: ERROR.INVALID_PARAMS })

  const unsupported = createSessions({
    get: key => key === 'sessionController' ? { state: async () => null } : undefined,
  })
  assert.equal('commands.list' in unsupported.methods, false)
  assert.equal(unsupported.capabilities.includes('commands.list'), false)
})

test('session.send forwards remote references as DSH mention text', async () => {
  const fixture = makeFixture()
  await fixture.call('session.send', {
    ...fixture.session,
    content: [
      { type: 'text', text: 'inspect' },
      { type: 'remote_ref', path: '/host/ws/main.rs', kind: 'file' },
      { type: 'remote_ref', path: '/host/with space', kind: 'directory' },
      { type: 'remote_ref', path: '/host/docs', kind: 'directory' },
    ],
  })
  assert.deepEqual(fixture.trace.at(-1)[1].content, [
    { type: 'text', text: 'inspect' },
    { type: 'text', text: '@/host/ws/main.rs' },
    { type: 'text', text: '@"/host/with space/"' },
    { type: 'text', text: '@/host/docs/' },
  ])
  for (const remote_ref of [
    { type: 'remote_ref', path: 'relative/path', kind: 'file' },
    { type: 'remote_ref', path: '/host/a"b', kind: 'file' },
    { type: 'remote_ref', path: '/host/file', kind: 'socket' },
  ]) {
    await assert.rejects(
      fixture.call('session.send', { ...fixture.session, content: [remote_ref] }),
      { code: ERROR.INVALID_PARAMS },
    )
  }
})

test('session.send restages a staged file through the native upload receipt', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'dsh-staged-'))
  t.after(() => rm(directory, { recursive: true, force: true }))
  const path = join(directory, 'report.pdf')
  await writeFile(path, 'pdf-bytes')
  const uploads = []
  const fileUploads = {
    uploadStream: async request => {
      const chunks = []
      for await (const chunk of request.data) chunks.push(chunk)
      uploads.push({
        sessionId: request.sessionId,
        name: request.name,
        bytes: Buffer.concat(chunks).toString(),
      })
      return { receiptId: 'receipt-1' }
    },
  }
  const fixture = makeFixture({}, { fileUploads })
  assert.equal(fixture.capabilities.includes('session.send.staged_file'), true)
  assert.equal(fixture.capabilities.includes('session.send.remote_ref'), true)
  await fixture.call('session.send', {
    ...fixture.session,
    content: [{ type: 'staged_file', path, mediaType: 'application/pdf', name: '' }],
  })
  assert.deepEqual(fixture.trace.at(-1)[1].content, [{ type: 'file', receiptId: 'receipt-1' }])
  assert.deepEqual(uploads, [{
    sessionId: fixture.session.session_id,
    name: 'report.pdf',
    bytes: 'pdf-bytes',
  }])

  // A remote_ref pointing at a real file also stages into a native file card
  // when fileUploads is available, while directories keep `@path/` mention text.
  uploads.length = 0
  await fixture.call('session.send', {
    ...fixture.session,
    content: [
      { type: 'text', text: 'check this' },
      { type: 'remote_ref', path, kind: 'file' },
      { type: 'remote_ref', path: directory, kind: 'directory' },
    ],
  })
  assert.deepEqual(fixture.trace.at(-1)[1].content, [
    { type: 'text', text: 'check this' },
    { type: 'file', receiptId: 'receipt-1' },
    { type: 'text', text: `@${directory}/` },
  ])
  assert.deepEqual(uploads, [{
    sessionId: fixture.session.session_id,
    name: 'report.pdf',
    bytes: 'pdf-bytes',
  }])
})

test('session.send fails closed on staged files without a native upload store', async t => {
  const directory = await mkdtemp(join(tmpdir(), 'dsh-staged-'))
  t.after(() => rm(directory, { recursive: true, force: true }))
  const path = join(directory, 'report.pdf')
  await writeFile(path, 'pdf-bytes')
  const fixture = makeFixture()
  assert.equal(fixture.capabilities.includes('session.send.staged_file'), false)
  for (const content of [
    [{ type: 'staged_file', path, mediaType: 'application/pdf', name: 'report.pdf' }],
    [{ type: 'staged_file', path: join(directory, 'missing'), mediaType: 'application/pdf', name: 'x' }],
    [{ type: 'staged_file', path: 'relative.pdf', mediaType: 'application/pdf', name: 'x' }],
  ]) {
    await assert.rejects(
      fixture.call('session.send', { ...fixture.session, content }),
      { code: ERROR.INVALID_PARAMS },
    )
  }
  assert.equal(fixture.trace.some(([kind]) => kind === 'prompt'), false)
})

test('session.send dispatches a resolved native command instead of prompting', async () => {
  const { services, calls } = commandServices()
  const fixture = makeFixture({}, services)
  assert.deepEqual(
    await fixture.call('session.send', { ...fixture.session, content: '/compact', request_id: 'one' }),
    { outcome: 'accepted' },
  )
  assert.equal(calls.length, 1)
  assert.equal(calls[0].line, '/compact')
  assert.deepEqual(calls[0].attachments, [])
  assert.equal(calls[0].agent.session.id, fixture.session.session_id)
  assert.equal(fixture.trace.some(([kind]) => kind === 'prompt'), false)

  // BUG-104 guard parity: expected_turn must fence native commands too.
  await assert.rejects(
    fixture.call('session.send', {
      ...fixture.session,
      content: '/compact',
      request_id: 'stale-turn',
      expected_turn: 99,
    }),
    { code: ERROR.GUARD_MISMATCH },
  )
  assert.equal(calls.length, 1)

  // Prose that merely starts with a slash, and an unregistered command name,
  // stay ordinary prompt text.
  for (const line of ['/etc/passwd is stale', '/unknown-command now']) {
    await fixture.call('session.send', { ...fixture.session, content: line })
    assert.equal(fixture.trace.at(-1)[0], 'prompt')
    assert.equal(fixture.trace.at(-1)[1].content[0].text, line)
  }
  assert.equal(calls.length, 1)
})

test('a native command error is a definite send rejection', async () => {
  const { services } = commandServices({ result: { kind: 'error', text: 'nope' } })
  const fixture = makeFixture({}, services)
  await assert.rejects(
    fixture.call('session.send', { ...fixture.session, content: '/compact' }),
    { code: ERROR.INVALID_PARAMS },
  )
  assert.equal(fixture.trace.some(([kind]) => kind === 'prompt'), false)
})

// ---------------------------------------------------------------------------
// Reply-window paging (BUG-102) and forward history progress (BUG-103)
// ---------------------------------------------------------------------------

test('session.message_reply pages past the 1600-event scan boundary to a committed turn', async () => {
  const recordsFor = count => {
    const records = [
      native(1, 'user/message', {
        id: 'native-user',
        source: { kind: 'user', rpcId: 'sub-long' },
        content: [{ type: 'text', text: 'do a long task' }],
      }),
      native(2, 'turn/start', { turn: 1 }),
    ]
    for (let index = 0; index < count; index += 1) {
      records.push(native(index + 3, 'assistant/message', {
        message: { id: `a-${index}`, content: [{ type: 'text', text: `chunk ${index}` }] },
      }))
    }
    records.push(native(count + 3, 'turn/end', { turn: 1, reason: { kind: 'completed' } }))
    return records
  }
  for (const count of [10, 1590, 1600, 1700]) {
    for (const running of [true, false]) {
      const fixture = makeFixture()
      const reader = pageReader(recordsFor(count))
      let reads = 0
      fixture.controller.events = async request => {
        reads += 1
        return reader(request)
      }
      fixture.state.running = running
      const reply = await fixture.call('session.message_reply', {
        session_id: fixture.session.session_id,
        submitted_message_id: 'sub-long',
      })
      assert.deepEqual(reply, {
        state: 'committed',
        message_id: `a-${count - 1}`,
        source_locator: `dsh:seq:${count + 2}`,
        projection_id: 'whalerein/dsh/v1',
      }, `count=${count} running=${running}`)
      // Short sessions keep the one-page fast path; long ones page back until
      // the exact submission is found and stop there.
      assert.equal(reads, Math.ceil((count + 3) / 200), `count=${count}`)
    }
  }
})

test('session.message_reply keeps observed-awaiting pending but rejects unobserved ids', async () => {
  const fixture = makeFixture()
  fixture.state.running = true
  fixture.controller.events = pageReader([
    historyEvent(1, 'rpc-observed', 'hello'),
    native(2, 'turn/start', { turn: 1 }),
    native(3, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'partial' }] } }),
  ])
  const reply = submitted => fixture.call('session.message_reply', {
    session_id: fixture.session.session_id, submitted_message_id: submitted,
  })
  assert.deepEqual(await reply('rpc-observed'), { state: 'pending' })
  assert.deepEqual(await reply('never-submitted'), { state: 'uncertain' })
})

test('session.message_reply fails closed when the reply scan budget is exhausted', async () => {
  const fixture = makeFixture({ maxReplyPages: 3 })
  let reads = 0
  fixture.controller.events = async ({ beforeSeq }) => {
    reads += 1
    const upper = beforeSeq === undefined ? 10_000 : beforeSeq - 1
    const oldest = upper - 199
    const records = Array.from({ length: 200 }, (_, index) => native(oldest + index, 'assistant/message', {
      message: { id: `a-${oldest + index}`, content: [{ type: 'text', text: 'older output' }] },
    }))
    return { cursor: upper, records, hasMore: true }
  }
  fixture.state.running = true
  const reply = await fixture.call('session.message_reply', {
    session_id: fixture.session.session_id, submitted_message_id: 'not-in-budget',
  })
  // An incomplete scan must never claim the submission is pending.
  assert.deepEqual(reply, { state: 'uncertain' })
  assert.equal(reads, 3)
})

function forwardRetryRecords() {
  const records = []
  let seq = 1
  const push = record => {
    records.push(record)
    return record
  }
  // Turn 1: tool activity plus two retries cancelled by one step/end (two
  // notices at the same native sequence position).
  push(historyEvent(seq++, 'rpc-1', 'hello'))
  push(native(seq++, 'turn/start', { turn: 1 }))
  push(native(seq++, 'tool/call', { callId: 'call-1', name: 'bash', arguments: { command: 'ls' } }))
  push(native(seq++, 'llm/retry', { retryId: 'r1', turn: 1, step: 1 }))
  push(native(seq++, 'llm/retry', { retryId: 'r2', turn: 1, step: 1 }))
  push(native(seq++, 'step/end', { turn: 1, step: 1 }))
  push(native(seq++, 'tool/result', {
    message: { id: 'tr-7', isError: false, content: [{ type: 'text', text: 'some output' }] },
    callId: 'call-1',
  }))
  push(native(seq++, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'first answer' }] } }))
  push(native(seq++, 'turn/end', { turn: 1, reason: { kind: 'completed' } }))
  // Turn 2: an error projects a notice from turn/end.
  push(historyEvent(seq++, 'rpc-2', 'fail please'))
  push(native(seq++, 'turn/start', { turn: 2 }))
  push(native(seq++, 'assistant/message', { message: { id: 'a2', content: [{ type: 'text', text: 'partial' }] } }))
  push(native(seq++, 'turn/end', { turn: 2, reason: { kind: 'error' } }))
  // Turn 3: retries across steps with another multi-message settlement.
  push(historyEvent(seq++, 'rpc-3', 'retry me'))
  push(native(seq++, 'turn/start', { turn: 3 }))
  push(native(seq++, 'llm/retry', { retryId: 'r3', turn: 3, step: 1 }))
  push(native(seq++, 'llm/retry', { retryId: 'r4', turn: 3, step: 2 }))
  push(native(seq++, 'step/end', { turn: 3, step: 1 }))
  push(native(seq++, 'llm/retry', { retryId: 'r5', turn: 3, step: 2 }))
  push(native(seq++, 'step/end', { turn: 3, step: 2 }))
  push(native(seq++, 'assistant/message', { message: { id: 'a3', content: [{ type: 'text', text: 'third answer' }] } }))
  push(native(seq++, 'turn/end', { turn: 3, reason: { kind: 'completed' } }))
  for (let turn = 4; turn <= 12; turn += 1) {
    push(historyEvent(seq++, `rpc-${turn}`, `question ${turn}`))
    push(native(seq++, 'turn/start', { turn }))
    push(native(seq++, 'assistant/message', {
      message: { id: `a${turn}`, content: [{ type: 'text', text: `answer ${turn}` }] },
    }))
    push(native(seq++, 'turn/end', { turn, reason: { kind: 'completed' } }))
  }
  return records
}

function forwardFixture(records, options) {
  const fixture = makeFixture(options)
  fixture.controller.events = pageReader(records)
  fixture.controller.state = async () => ({ active: true, running: false, queue: [], pendingInput: [] })
  return fixture
}

test('forward history completes without a self-cursor on an empty session', async () => {
  for (const limit of [1, 2, 5, 10, 100, 500]) {
    for (const start of [{ after_seq: -1 }, { cursor: 'history-start' }, { after_seq: 0 }]) {
      const { call, session } = forwardFixture([])
      const page = await call('session.history', { ...session, limit, ...start })
      assert.deepEqual(page.messages, [], `limit=${limit} start=${JSON.stringify(start)}`)
      assert.equal(page.has_more, false, `limit=${limit} start=${JSON.stringify(start)}`)
      assert.equal(page.next_cursor, undefined)
      assert.equal(page.head_seq, 0)
    }
  }
})

test('forward history advances and drains retry-cancel fixtures at small limits', async () => {
  const records = forwardRetryRecords()
  for (const limit of [1, 2, 3, 4, 5, 10, 100]) {
    for (const start of [{ after_seq: -1 }, { cursor: 'history-start' }]) {
      const { call, session } = forwardFixture(records)
      const expected = (await call('session.history', { ...session, limit: 500 })).messages
        .map(message => message.message_id)
      assert.ok(expected.length > 30)
      const seen = new Set()
      const ids = []
      let request = { ...session, limit, ...start }
      let pages = 0
      let opaque = 0
      for (; pages < 300; pages += 1) {
        const page = await call('session.history', request)
        assert.ok(page.messages.length <= limit, `limit=${limit} page=${pages}`)
        for (const message of page.messages) {
          assert.equal(seen.has(message.message_id), false, `duplicate ${message.message_id} at limit=${limit}`)
          seen.add(message.message_id)
          ids.push(message.message_id)
        }
        if (!page.has_more) {
          assert.equal(page.next_cursor, undefined)
          break
        }
        assert.equal(typeof page.next_cursor, 'string')
        // A continuation always advances past the request position.
        assert.notEqual(page.next_cursor, request.cursor)
        if (request.after_seq !== undefined) assert.notEqual(page.next_cursor, `seq:${request.after_seq}`)
        if (page.next_cursor.startsWith('dsh-forward:')) opaque += 1
        request = { ...session, limit, cursor: page.next_cursor }
      }
      assert.ok(pages < 300, 'forward drain must terminate')
      assert.deepEqual(ids, expected, `limit=${limit} start=${JSON.stringify(start)}`)
      // A single event whose projected messages exceed the page limit needs an
      // opaque sub-event continuation rather than dropping notices.
      if (limit === 1) assert.ok(opaque > 0, 'expected a sub-event forward continuation at limit 1')
    }
  }
})

test('forward history validates opaque continuations and pinned cuts', async () => {
  const records = forwardRetryRecords()
  const { call, session } = forwardFixture(records)
  const forward = (params = {}) => call('session.history', { ...session, ...params })

  // A position at the pinned head is exhausted, never a self-cursor.
  const exhausted = await forward({ after_seq: 58, limit: 2 })
  assert.deepEqual(exhausted.messages, [])
  assert.equal(exhausted.has_more, false)
  assert.equal(exhausted.next_cursor, undefined)
  assert.equal(exhausted.head_seq, 58)

  // The extended continuation resumes the second notice at the same seq.
  const resumed = await forward({ cursor: 'dsh-forward:58:6:1', through_seq: 58, limit: 1 })
  assert.deepEqual(resumed.messages.map(message => message.message_id),
    ['notice-retry-cancelled-6-r2'])
  assert.equal(resumed.next_cursor, 'seq:6')
  assert.equal(resumed.head_seq, 58)
  // With both notices consumed the same cut continues at the next message.
  const drained = await forward({ cursor: 'dsh-forward:58:6:2', limit: 1 })
  assert.deepEqual(drained.messages.map(message => message.message_id), ['a1'])
  assert.equal(drained.next_cursor, 'seq:8')
  assert.equal(drained.has_more, true)

  await assert.rejects(forward({ cursor: 'dsh-forward:58:6:1', through_seq: 57 }), {
    code: ERROR.GUARD_MISMATCH,
  })
  // The skip count cannot exceed the messages projected at that event.
  await assert.rejects(forward({ cursor: 'dsh-forward:58:6:99' }), {
    code: ERROR.GUARD_MISMATCH,
  })
  for (const cursor of [
    'dsh-forward:bad',
    'dsh-forward:58:6',
    'dsh-forward:58:6:0',
    'dsh-forward:58:6:1:extra',
    'dsh-forward:-1:0:1',
    'dsh-forward:58:-2:1',
    'dsh-forward:58:59:1',
    'seq:-2',
  ]) {
    await assert.rejects(forward({ cursor, limit: 2 }), { code: ERROR.INVALID_PARAMS }, cursor)
  }
  await assert.rejects(forward({ cursor: 'dsh-forward:58:6:1', before_seq: 3 }), {
    code: ERROR.INVALID_PARAMS,
  })
})

test('forward history widens the window across a long folded turn', async () => {
  // The first projected message is a user row, then one assistant turn folds
  // dozens of tool results. A small raw window cannot yet see the turn settle,
  // so the forward scan must widen towards the pinned head before deciding the
  // page is complete.
  const records = [
    historyEvent(1, 'rpc-1', 'go'),
    native(2, 'turn/start', { turn: 1 }),
    ...Array.from({ length: 48 }, (_, index) => native(index + 3, 'tool/result', {
      message: { id: `tr-${index + 3}`, isError: false, content: [{ type: 'text', text: `out ${index}` }] },
      callId: `call-${index}`,
    })),
    native(51, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'done' }] } }),
    native(52, 'turn/end', { turn: 1, reason: { kind: 'completed' } }),
  ]
  for (const limit of [1, 2, 5]) {
    const { call, session } = forwardFixture(records)
    const expected = (await call('session.history', { ...session, limit: 500 })).messages
      .map(message => message.message_id)
    assert.deepEqual(expected, ['rpc-1', 'a1'])
    const ids = []
    let request = { ...session, limit, after_seq: -1 }
    let pages = 0
    for (; pages < 20; pages += 1) {
      const page = await call('session.history', request)
      assert.ok(page.messages.length <= limit)
      ids.push(...page.messages.map(message => message.message_id))
      if (!page.has_more) {
        assert.equal(page.next_cursor, undefined)
        break
      }
      request = { ...session, limit, cursor: page.next_cursor }
    }
    assert.ok(pages < 20)
    assert.deepEqual(ids, expected, `limit=${limit}`)
  }
})

test('forward history drains events projecting many notices with cumulative skip', async () => {
  // One turn/end with pending retries on several steps projects M messages at
  // a single native seq (the turn-failed notice plus one cancellation notice
  // per pending retry). Whenever M > 2 * limit the opaque continuation must
  // carry the cumulative already-emitted count, not just the trailing count of
  // the current page, or the next resume repeats the same cursor/messages.
  const recordsFor = retries => {
    const records = [
      historyEvent(1, 'rpc-1', 'hello'),
      native(2, 'turn/start', { turn: 1 }),
    ]
    let seq = 3
    for (let index = 0; index < retries; index += 1) {
      records.push(native(seq++, 'llm/retry', {
        retryId: `r${index + 1}`, turn: 1, step: index + 1,
      }))
    }
    records.push(native(seq++, 'turn/end', { turn: 1, reason: { kind: 'error' } }))
    return records
  }
  for (const [retries, expected] of [
    [3, [
      'rpc-1', 'notice-3', 'notice-4', 'notice-5', 'notice-6',
      'notice-retry-cancelled-6-r1', 'notice-retry-cancelled-6-r2', 'notice-retry-cancelled-6-r3',
    ]],
    [4, [
      'rpc-1', 'notice-3', 'notice-4', 'notice-5', 'notice-6', 'notice-7',
      'notice-retry-cancelled-7-r1', 'notice-retry-cancelled-7-r2',
      'notice-retry-cancelled-7-r3', 'notice-retry-cancelled-7-r4',
    ]],
  ]) {
    const records = recordsFor(retries)
    for (const limit of [1, 2, 3]) {
      const { call, session } = forwardFixture(records)
      const truth = (await call('session.history', { ...session, limit: 500, after_seq: -1 })).messages
        .map(message => message.message_id)
      assert.deepEqual(truth, expected, `retries=${retries}`)
      const seen = new Set()
      const ids = []
      const cursors = new Set()
      let request = { ...session, limit, after_seq: -1 }
      let pages = 0
      let opaque = 0
      for (; pages < 40; pages += 1) {
        const page = await call('session.history', request)
        assert.ok(page.messages.length <= limit)
        for (const message of page.messages) {
          assert.equal(seen.has(message.message_id), false,
            `duplicate ${message.message_id} retries=${retries} limit=${limit} page=${pages}`)
          seen.add(message.message_id)
          ids.push(message.message_id)
        }
        if (!page.has_more) {
          assert.equal(page.next_cursor, undefined)
          break
        }
        assert.equal(typeof page.next_cursor, 'string')
        assert.notEqual(page.next_cursor, request.cursor)
        if (request.after_seq !== undefined) assert.notEqual(page.next_cursor, `seq:${request.after_seq}`)
        assert.equal(cursors.has(page.next_cursor), false,
          `cursor cycle ${page.next_cursor} retries=${retries} limit=${limit}`)
        cursors.add(page.next_cursor)
        if (page.next_cursor.startsWith('dsh-forward:')) opaque += 1
        request = { ...session, limit, cursor: page.next_cursor }
      }
      assert.ok(pages < 40, `retries=${retries} limit=${limit} must terminate`)
      assert.deepEqual(ids, expected, `retries=${retries} limit=${limit}`)
      if (limit <= 2) assert.ok(opaque > 0, `retries=${retries} limit=${limit} needs sub-event continuations`)
    }
  }
})

test('session.history budgets multi-message pages to PAGE_BUDGET on forward and backward reads', async t => {
  // Five ~1.8 MiB projected messages total ~9 MiB (> PAGE_BUDGET ~8 MiB - 16 KiB),
  // while each individual message is safely below the 2 MiB per-message cap.
  const blockText = 'x'.repeat(120 * 1024)
  const heavyContent = () => Array.from({ length: 14 }, () => ({ type: 'text', text: blockText }))
  const records = Array.from({ length: 5 }, (_, index) => native(index + 1, 'user/message', {
    id: `heavy-${index + 1}`,
    source: { kind: 'user', rpcId: `heavy-${index + 1}` },
    content: heavyContent(),
  }))
  const { controller, call, session } = makeFixture()
  controller.events = pageReader(records)

  await t.test('forward catch-up paginates all 5 messages within PAGE_BUDGET', async () => {
    const forwardIds = []
    let forwardReq = { ...session, after_seq: 0, limit: 100 }
    let forwardPages = 0
    for (; forwardPages < 10; forwardPages += 1) {
      const page = await call('session.history', forwardReq)
      assert.ok(page.messages.length > 0 && page.messages.length < 5,
        `expected budgeted forward page, got ${page.messages.length} messages`)
      for (const msg of page.messages) forwardIds.push(msg.message_id)
      if (!page.has_more) {
        assert.equal(page.next_cursor, undefined)
        break
      }
      assert.equal(typeof page.next_cursor, 'string')
      forwardReq = { ...session, limit: 100, cursor: page.next_cursor }
    }
    assert.ok(forwardPages >= 1 && forwardPages < 10)
    assert.deepEqual(forwardIds, ['heavy-1', 'heavy-2', 'heavy-3', 'heavy-4', 'heavy-5'])
  })

  for (const maxBytes of [16 * 1024 * 1024, 0]) {
    await t.test(`backward paging with max_bytes=${maxBytes} paginates all 5 messages within PAGE_BUDGET`, async () => {
      const backwardBatches = []
      let backwardReq = { ...session, limit: 100, max_bytes: maxBytes }
      let backwardPages = 0
      for (; backwardPages < 10; backwardPages += 1) {
        const page = await call('session.history', backwardReq)
        assert.ok(page.messages.length > 0 && page.messages.length < 5,
          `expected budgeted backward page for max_bytes=${maxBytes}, got ${page.messages.length}`)
        backwardBatches.unshift(...page.messages.map(msg => msg.message_id))
        if (!page.has_more) {
          assert.equal(page.next_cursor, undefined)
          break
        }
        assert.equal(typeof page.next_cursor, 'string')
        backwardReq = { ...session, limit: 100, max_bytes: maxBytes, cursor: page.next_cursor }
      }
      assert.ok(backwardPages >= 1 && backwardPages < 10)
      assert.deepEqual(backwardBatches, ['heavy-1', 'heavy-2', 'heavy-3', 'heavy-4', 'heavy-5'])
    })
  }

  await t.test('single oversized message still fails with -32015 response_too_large', async () => {
    const oversized = {
      promoteMessages: async messages => messages.map(msg => ({ ...msg, text: 'z'.repeat(9 * 1024 * 1024) })),
    }
    const fixture = makeFixture({ workspaceImages: oversized })
    fixture.controller.events = pageReader([historyEvent(1, 'single-1', 'hi')])
    await assert.rejects(
      fixture.call('session.history', { ...fixture.session, after_seq: 0, limit: 100 }),
      { code: ERROR.RESPONSE_TOO_LARGE },
    )
    await assert.rejects(
      fixture.call('session.history', { ...fixture.session, limit: 100, max_bytes: 0 }),
      { code: ERROR.RESPONSE_TOO_LARGE },
    )
  })
})
