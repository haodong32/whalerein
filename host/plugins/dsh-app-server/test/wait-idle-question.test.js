import assert from 'node:assert/strict'
import test from 'node:test'

import { createSessions } from '../src/sessions.js'

function peer() {
  const close = new AbortController()
  return { signal: close.signal, close, cleanups: new Set(), notify() {} }
}

const SESSION = 'fixture'
const QUESTIONS = [{
  id: 'choice',
  question: 'Choose a value',
  options: [{ label: 'One' }, { label: 'Two' }],
}]

/**
 * Real `createSessions` + real `createQuestions` wiring: one live root agent
 * whose durable question projection keeps a `continued` question answerable.
 */
function setup({ hasPendingApproval, brokenProjection = false } = {}) {
  const view = { active: [], settled: [] }
  const agent = {
    id: SESSION,
    session: { id: SESSION },
    inbox: { nextTurn: [], nextStep: [] },
  }
  let state = { cursor: 12, active: true, running: false, queue: [], pendingInput: [] }
  let waitValue = null
  const controller = {
    list: async () => ({ items: [{ sessionId: SESSION }] }),
    projections: async () => {
      if (brokenProjection) throw new Error('projection unavailable')
      return { kind: 'sequenced', values: { userQuestions: view } }
    },
    state: async () => state,
    wait: async () => waitValue ?? { reason: 'idle', state, output: { records: [] } },
  }
  const agents = {
    get: id => id === SESSION ? agent : undefined,
    roots: () => [agent],
  }
  const userQuestions = {
    answer: async () => true,
    attachWait: async function * () {},
  }
  const app = createSessions({
    sessionController: controller,
    agents,
    userQuestions,
    on: () => () => {},
  }, hasPendingApproval ? { hasPendingApproval } : {})
  const call = (method, params = {}) => app.methods[method]({ session_id: SESSION, ...params }, peer())
  return {
    app,
    call,
    view,
    agents,
    setState: next => { state = next },
    setWait: next => { waitValue = next },
    state: () => state,
  }
}

const continued = fixture => {
  fixture.view.active.push({ callId: 'call-1', state: 'continued', questions: QUESTIONS })
}

test('idle continued question is answerable, needs confirmation, and pending in wait_state', async () => {
  const fixture = setup()
  continued(fixture)
  const page = await fixture.call('question.list')
  const item = page.items.find(entry => entry.call_id === 'call-1')
  assert.ok(item, 'continued question is listed')
  assert.equal(item.state, 'continued')
  assert.equal(item.answerable, true)

  const listed = await fixture.call('session.list', { summary_only: true })
  const row = listed.items.find(entry => entry.session_id === SESSION)
  assert.equal(row.needs_confirmation, true)

  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: ['question'] },
  })
  fixture.app.close()
})

test('session.wait normalizes actionable pending input to input-required', async () => {
  for (const running of [false, true]) {
    const fixture = setup()
    continued(fixture)
    fixture.setState({ cursor: 12, active: true, running, queue: [], pendingInput: [] })
    // Native wait reports idle for the idle continued question and timeout
    // while running; the normalized pending-input set must win either way.
    fixture.setWait({
      reason: running ? 'timeout' : 'idle',
      state: fixture.state(),
      output: { records: [] },
    })
    const observed = await fixture.call('session.wait', { timeout_ms: 25 })
    assert.equal(observed.reason, 'input-required', `running=${running}`)
    assert.deepEqual(observed.state, {
      active: true,
      running,
      queue_available: true,
      pending_input: ['question'],
    }, `running=${running}`)
    assert.deepEqual(observed.output, { records: [] })
    fixture.app.close()
  }

  // Without actionable or native pending input the native reason is preserved.
  for (const [running, reason] of [[false, 'idle'], [true, 'timeout']]) {
    const fixture = setup()
    fixture.setState({ cursor: 12, active: true, running, queue: [], pendingInput: [] })
    fixture.setWait({ reason, state: fixture.state(), output: { records: [] } })
    const observed = await fixture.call('session.wait', { timeout_ms: 25 })
    assert.equal(observed.reason, reason, `running=${running}`)
    assert.deepEqual(observed.state.pending_input, [], `running=${running}`)
    fixture.app.close()
  }
})

test('native kinds and broker-owned input stay included while idle', async () => {
  // Native pending input always contributes first, even idle.
  let fixture = setup()
  continued(fixture)
  fixture.setState({ cursor: 12, active: true, running: false, queue: [], pendingInput: ['message'] })
  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: ['other', 'question'] },
  })
  fixture.setWait({ reason: 'idle', state: fixture.state(), output: { records: [] } })
  assert.equal((await fixture.call('session.wait', { timeout_ms: 25 })).reason, 'input-required')
  fixture.app.close()

  // Broker approval alone (idle, no continued question) is actionable input.
  fixture = setup({ hasPendingApproval: sessionId => sessionId === SESSION })
  fixture.setState({ cursor: 12, active: true, running: false, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: ['approval'] },
  })
  fixture.setWait({ reason: 'idle', state: fixture.state(), output: { records: [] } })
  assert.equal((await fixture.call('session.wait', { timeout_ms: 25 })).reason, 'input-required')
  fixture.app.close()

  // A failing approval check must not fail the wait or hide the question.
  fixture = setup({ hasPendingApproval: () => { throw new Error('approval store unavailable') } })
  continued(fixture)
  fixture.setState({ cursor: 12, active: true, running: false, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: ['question'] },
  })
  fixture.app.close()
})

test('cold, ownerless, or unreadable question inventories report no pending input', async () => {
  // Durable projection still shows continued, but no live root can answer it.
  let fixture = setup()
  continued(fixture)
  fixture.agents.get = () => undefined
  fixture.agents.roots = () => []
  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: [] },
  })
  fixture.setWait({ reason: 'idle', state: fixture.state(), output: { records: [] } })
  const idle = await fixture.call('session.wait', { timeout_ms: 25 })
  assert.equal(idle.reason, 'idle')
  assert.deepEqual(idle.state.pending_input, [])
  fixture.app.close()

  // A broken question projection degrades to empty pending input safely.
  fixture = setup({ brokenProjection: true })
  fixture.setState({ cursor: 12, active: true, running: false, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.call('session.wait_state'), {
    state: { active: true, running: false, queue_available: true, pending_input: [] },
  })
  fixture.setWait({ reason: 'idle', state: fixture.state(), output: { records: [] } })
  assert.equal((await fixture.call('session.wait', { timeout_ms: 25 })).reason, 'idle')
  fixture.app.close()
})
