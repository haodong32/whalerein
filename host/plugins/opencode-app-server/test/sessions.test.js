import assert from 'node:assert/strict'
import { test as nodeTest } from 'node:test'

import { ERROR, fingerprint } from '@whalerein/app-server-kit'

import {
  addSession, assistantRow, createHarness, message, textPart, userRow,
} from './harness.js'

const test = (name, fn) => nodeTest(
  name,
  { skip: process.platform === 'win32' ? 'OpenCode app server is unsupported on Windows' : false },
  fn,
)

function call(harness, method, params = {}) {
  return harness.server.methods[method](params, harness.client)
}

function notifications(harness, method) {
  return harness.client.take(method)
}

function approvalPayload(overrides = {}) {
  return {
    id: 'per_1',
    sessionID: 'ses_1',
    permission: 'bash',
    patterns: ['echo hello'],
    metadata: { command: 'echo hello' },
    tool: { messageID: 'msg_1', callID: 'call_1' },
    ...overrides,
  }
}

test('session.list returns normalized inventory rows and pages with a cursor', async () => {
  const harness = await createHarness()
  const { fake } = harness
  addSession(fake, 'ses_a', [], { title: 'A', updated: 10 })
  addSession(fake, 'ses_b', [], { title: 'B', updated: 30 })
  addSession(fake, 'ses_c', [], { title: 'C', updated: 20 })
  fake.state.statuses['ses_a'] = { type: 'busy' }
  const first = await call(harness, 'session.list', { limit: 2 })
  assert.equal(first.complete, true)
  assert.deepEqual(first.items.map(item => item.session_id), ['ses_b', 'ses_c'])
  assert.equal(first.items[0].cwd, harness.fixture.directory)
  assert.equal(first.items[0].updated_at_unix_ms, 30)
  assert.equal(first.items[0].running, false)
  assert.equal(first.items[1].running, false)
  assert.match(first.next_cursor, /^oclist:[a-f0-9]{64}:2$/)
  const second = await call(harness, 'session.list', { cursor: first.next_cursor })
  assert.deepEqual(second.items.map(item => item.session_id), ['ses_a'])
  assert.equal(second.items[0].running, true)
  assert.equal(Object.hasOwn(second, 'next_cursor'), false)
  await harness.server.close()
})

test('session.list guards a changed inventory and rejects malformed cursors', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_a', [], { updated: 10 })
  addSession(harness.fake, 'ses_b', [], { updated: 20 })
  const page = await call(harness, 'session.list', { limit: 1 })
  harness.fake.state.sessions.get('ses_a').time.updated = 99
  await assert.rejects(call(harness, 'session.list', { cursor: page.next_cursor }), error => error.code === ERROR.GUARD_MISMATCH)
  await assert.rejects(call(harness, 'session.list', { cursor: 'garbage' }), error => error.code === ERROR.INVALID_PARAMS)
  const inventory = fingerprint([
    ['ses_a', 99], ['ses_b', 20],
  ])
  await assert.rejects(
    call(harness, 'session.list', { cursor: `oclist:${inventory}:9` }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  await assert.rejects(call(harness, 'session.list', { limit: 0 }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(call(harness, 'session.list', { limit: 501 }), error => error.code === ERROR.INVALID_PARAMS)
  await harness.server.close()
})

test('session.list reports held approvals as needs_confirmation and skips invalid rows', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [], { updated: 5 })
  harness.fake.state.sessions.set('bad', null)
  await harness.event('permission.asked', approvalPayload())
  const page = await call(harness, 'session.list', {})
  assert.equal(page.items.length, 1)
  assert.equal(page.items[0].needs_confirmation, true)
  await harness.server.close()
})

test('session.state reports idle, running with a live attempt, and a recovered turn id', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [], { updated: 5 })
  assert.deepEqual(await call(harness, 'session.state', { session_id: 'ses_1' }), {
    state: { running: false, active: true, phase: 'idle' },
  })
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('message.part.delta', {
    sessionID: 'ses_1', messageID: 'asst_live', partID: 'p1', field: 'text', delta: 'hi',
  })
  assert.deepEqual(await call(harness, 'session.state', { session_id: 'ses_1' }), {
    state: { running: true, active: true, phase: 'running', turn_id: 'asst_live' },
  })
  harness.server.close()
  // A fresh plugin sees a running turn without any live frames: the current
  // assistant message id is recovered from the native message list.
  const second = await createHarness()
  addSession(second.fake, 'ses_1', [
    userRow('user-1'),
    { info: message('asst_pending', 'ses_1', 'assistant', { parentID: 'user-1' }), parts: [] },
  ])
  second.fake.state.statuses['ses_1'] = { type: 'retry' }
  assert.deepEqual(await call(second, 'session.state', { session_id: 'ses_1' }), {
    state: { running: true, active: true, phase: 'running', turn_id: 'asst_pending' },
  })
  second.fake.state.messages.set('ses_1', [userRow('user-1')])
  assert.deepEqual(await call(second, 'session.state', { session_id: 'ses_1' }), {
    state: { running: true, active: true, phase: 'running' },
  })
  await second.server.close()
})

test('session.wait_state reports running and brokered pending input', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [], { updated: 5 })
  assert.deepEqual(await call(harness, 'session.wait_state', { session_id: 'ses_1' }), {
    state: { active: true, running: false, queue_available: false, pending_input: [] },
  })
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('permission.asked', approvalPayload())
  assert.deepEqual(await call(harness, 'session.wait_state', { session_id: 'ses_1' }), {
    state: { active: true, running: true, queue_available: false, pending_input: ['approval'] },
  })
  await harness.server.close()
})

test('session.history pages normalized committed messages', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [
    userRow('user-1'),
    assistantRow('asst-1'),
    userRow('user-2'),
  ])
  const page = await call(harness, 'session.history', { session_id: 'ses_1', limit: 2 })
  assert.equal(page.head_seq, 3)
  assert.deepEqual(page.messages.map(item => item.message_id), ['asst-1', 'user-2'])
  assert.equal(page.has_more, true)
  assert.equal(page.projection_id, 'whalerein/app-server/v1')
  assert.deepEqual(page.messages[0].blocks, [{ type: 'text', text: 'done' }])
  const older = await call(harness, 'session.history', { session_id: 'ses_1', cursor: page.next_cursor, limit: 2 })
  assert.deepEqual(older.messages.map(item => item.message_id), ['user-1'])
  assert.equal(older.messages[0].role, 'user')
  assert.equal(older.messages[0].delivery_id, 'user-1')
  await assert.rejects(call(harness, 'session.history', { session_id: 'missing' }), error => error.code === ERROR.NOT_FOUND)
  await harness.server.close()
})

test('session.watch opens with an empty batch and filters to its session', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [userRow('user-1')])
  addSession(harness.fake, 'ses_2', [])
  const watch = await call(harness, 'session.watch', { session_id: 'ses_1' })
  assert.equal(watch.baseline_seq, 1)
  assert.equal(typeof watch.watch_id, 'string')
  assert.equal(watch.live_epoch, watch.live_epoch)
  await harness.tick()
  const opening = harness.client.notifications.filter(entry => entry.method === 'history.batch')
  assert.equal(opening.length, 1)
  assert.equal(opening[0].params.watch_id, watch.watch_id)
  assert.equal(opening[0].params.cursor, 'oc:1:1')
  assert.deepEqual(opening[0].params.messages, [])
  assert.equal(Object.hasOwn(opening[0].params, 'from'), false)
  harness.client.clear()

  const watch2 = await call(harness, 'session.watch', { session_id: 'ses_2' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.messages.set('ses_1', [userRow('user-1'), assistantRow('asst-1')])
  await harness.event('message.updated', {
    sessionID: 'ses_1',
    info: message('asst-1', 'ses_1', 'assistant', { parentID: 'user-1', finish: 'stop', time: { created: 2, completed: 3 } }),
  })
  const batches = notifications(harness, 'history.batch')
  assert.ok(batches.length >= 1)
  assert.ok(batches.every(entry => entry.watch_id === watch.watch_id))
  assert.ok(batches.every(entry => entry.watch_id !== watch2.watch_id))
  await harness.server.close()
})

test('session.watch emits a resume gap, replays the live attempt, and unwatches', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [userRow('user-1'), assistantRow('asst-1')])
  const stale = await call(harness, 'session.watch', { session_id: 'ses_1', from_seq: 99 })
  await harness.tick()
  const gap = notifications(harness, 'session.gap')
  assert.equal(gap.length, 1)
  assert.equal(gap[0].reason, 'resume_unavailable')
  assert.equal(gap[0].latest_seq, 2)
  assert.deepEqual(await call(harness, 'session.unwatch', { watch_id: stale.watch_id }), { ok: true })
  assert.deepEqual(await call(harness, 'session.unwatch', { watch_id: 'unknown' }), { ok: true })
  assert.throws(() => call(harness, 'session.unwatch', {}), error => error.code === ERROR.INVALID_PARAMS)

  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('message.part.delta', {
    sessionID: 'ses_1', messageID: 'asst_live', partID: 'p1', field: 'text', delta: 'streaming',
  })
  harness.client.clear()
  const watch = await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  const replayed = harness.client.notifications.filter(entry => entry.method.startsWith('live.'))
  assert.deepEqual(replayed.map(entry => entry.method), ['live.started', 'live.delta'])
  assert.equal(replayed[1].params.text, 'streaming')
  assert.equal(watch.live_epoch, stale.live_epoch)
  await harness.server.close()
})

test('session.watch enforces the per-connection watch limit', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  for (let index = 0; index < 64; index += 1) {
    await call(harness, 'session.watch', { session_id: 'ses_1' })
  }
  await assert.rejects(call(harness, 'session.watch', { session_id: 'ses_1' }), error => error.code === ERROR.LIMIT_EXCEEDED)
  await harness.server.close()
})

test('connection cleanup releases watches', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  for (const cleanup of harness.client.cleanups) cleanup()
  harness.fake.state.messages.set('ses_1', [userRow('user-1')])
  await harness.event('message.updated', { sessionID: 'ses_1', info: message('user-1', 'ses_1', 'user') })
  assert.equal(harness.client.notifications.length, 0)
  await harness.server.close()
})

test('activity watches deliver turn starts, ends and approval inventory changes', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  const watch = await call(harness, 'session.watch_activity', {})
  assert.equal(typeof watch.watch_id, 'string')
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('permission.asked', approvalPayload())
  harness.fake.state.messages.set('ses_1', [userRow('user-1'), assistantRow('asst-1')])
  harness.fake.state.statuses['ses_1'] = { type: 'idle' }
  await harness.event('session.idle', { sessionID: 'ses_1' })
  const activity = notifications(harness, 'session.activity')
  assert.deepEqual(activity.map(entry => entry.kind), ['turn_started', 'questions_changed', 'turn_ended'])
  assert.equal(activity[2].committed, true)
  assert.equal(activity[2].session_id, 'ses_1')
  assert.deepEqual(await call(harness, 'session.unwatch_activity', { watch_id: watch.watch_id }), { ok: true })
  assert.throws(() => call(harness, 'session.unwatch_activity', {}), error => error.code === ERROR.INVALID_PARAMS)
  await harness.server.close()
})

test('session.create creates in the served directory and validates placement', async () => {
  const harness = await createHarness()
  const created = await call(harness, 'session.create', {})
  assert.equal(created.disposition, 'created')
  assert.match(created.session_id, /^ses_created_/)
  assert.deepEqual(harness.fake.state.createCalls, [{}])
  assert.equal(
    (await call(harness, 'session.create', { cwd: harness.fixture.directory })).disposition,
    'created',
  )
  assert.equal(
    (await call(harness, 'session.create', { workspace_id: harness.fixture.directory })).disposition,
    'created',
  )
  await assert.rejects(
    call(harness, 'session.create', { cwd: '/elsewhere' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    call(harness, 'session.create', { workspace_id: '/elsewhere' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    call(harness, 'session.create', { cwd: harness.fixture.directory, workspace_id: harness.fixture.directory }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    call(harness, 'session.create', { preset: 'unknown-agent' }),
    error => error.code === ERROR.CREATE_PRESET_NOT_FOUND,
  )
  await assert.rejects(
    call(harness, 'session.create', { preset: '' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  const preset = await call(harness, 'session.create', { preset: 'plan' })
  assert.equal(preset.disposition, 'created')
  await harness.server.close()
})

test('session.send admits a prompt with the request id as the committed message id', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  const accepted = await call(harness, 'session.send', {
    session_id: 'ses_1',
    content: 'run the tests',
    request_id: 'msg_delivery_1',
    client_request_id: 'key-1',
  })
  assert.deepEqual(accepted, { outcome: 'accepted', message_id: 'msg_delivery_1' })
  const body = harness.fake.state.promptCalls[0].body
  assert.equal(body.messageID, 'msg_delivery_1')
  assert.deepEqual(body.parts, [{ type: 'text', text: 'run the tests' }])
  assert.deepEqual(body.model, { providerID: 'fake', modelID: 'fake-model' })
  assert.equal(Object.hasOwn(body, 'agent'), false)
  assert.equal(harness.fake.state.promptCalls[0].query.directory, harness.fixture.directory)

  const generated = await call(harness, 'session.send', {
    session_id: 'ses_1',
    content: [{ type: 'text', text: 'part one' }, { type: 'text', text: 'part two' }],
  })
  assert.match(generated.message_id, /^msg_[0-9a-f]+$/)
  assert.equal(harness.fake.state.promptCalls[1].body.parts.length, 2)
  await harness.server.close()
})

test('session.send applies the plugin model selection and created agent', async () => {
  const harness = await createHarness({
    fake: {
      providers: {
        providers: [{ id: 'fake', name: 'Fake', models: { 'other-model': { id: 'other-model', name: 'Other' } } }],
        default: { fake: 'other-model' },
      },
    },
  })
  const created = await call(harness, 'session.create', { preset: 'plan' })
  await call(harness, 'model.select', { session_id: created.session_id, provider: 'fake', model: 'other-model' })
  await call(harness, 'session.send', { session_id: created.session_id, content: 'next' })
  const body = harness.fake.state.promptCalls[0].body
  assert.deepEqual(body.model, { providerID: 'fake', modelID: 'other-model' })
  assert.equal(body.agent, 'plan')
  await harness.server.close()
})

test('session.send validates content, mode, request ids and the expected turn', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  const send = params => call(harness, 'session.send', { session_id: 'ses_1', ...params })
  await assert.rejects(send({}), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: '' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: '   ' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: [] }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: [{ type: 'image', data: 'x' }] }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: [{ type: 'text', text: 7 }] }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', attachments: [{ type: 'file' }] }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', attachments: 'x' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', mode: 'steer' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', request_id: '' }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', request_id: 'x'.repeat(200) }), error => error.code === ERROR.INVALID_PARAMS)
  await assert.rejects(send({ content: 'hi', expected_turn: 'nope' }), error => error.code === ERROR.GUARD_MISMATCH)
  await assert.rejects(send({ content: 'hi', expected_turn: 7 }), error => error.code === ERROR.INVALID_PARAMS)
  assert.equal((await send({ content: 'hi', mode: 'queue' })).outcome, 'accepted')

  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('message.part.delta', {
    sessionID: 'ses_1', messageID: 'asst_live', partID: 'p1', field: 'text', delta: 'x',
  })
  assert.equal((await send({ content: 'hi', expected_turn: 'asst_live' })).outcome, 'accepted')
  await assert.rejects(send({ content: 'hi', expected_turn: 'other' }), error => error.code === ERROR.GUARD_MISMATCH)
  await harness.server.close()
})

test('session.send maps native failures and omits an unknown model', async () => {
  const harness = await createHarness({ fake: { providers: { providers: [], default: {} } } })
  addSession(harness.fake, 'ses_1', [])
  const missing = Object.assign(new Error('missing'), { status: 404 })
  harness.fake.state.errors['session.promptAsync'] = missing
  await assert.rejects(
    call(harness, 'session.send', { session_id: 'ses_1', content: 'hi' }),
    error => error.code === ERROR.NOT_FOUND,
  )
  harness.fake.state.errors['session.promptAsync'] = Object.assign(new Error('bad'), { status: 400 })
  await assert.rejects(
    call(harness, 'session.send', { session_id: 'ses_1', content: 'hi' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  delete harness.fake.state.errors['session.promptAsync']
  await call(harness, 'session.send', { session_id: 'ses_1', content: 'hi' })
  assert.equal(Object.hasOwn(harness.fake.state.promptCalls[0].body, 'model'), false)
  await harness.server.close()
})

test('session.cancel maps the native abort result', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  assert.deepEqual(await call(harness, 'session.cancel', { session_id: 'ses_1' }), { outcome: 'accepted' })
  harness.fake.state.abortResult = false
  assert.deepEqual(await call(harness, 'session.cancel', { session_id: 'ses_1' }), { outcome: 'rejected' })
  await harness.server.close()
})

test('session.fork resolves at_seq to the native message id', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [userRow('user-1'), assistantRow('asst-1'), userRow('user-2')])
  const forked = await call(harness, 'session.fork', { session_id: 'ses_1', at_seq: 2 })
  assert.equal(forked.parent_session_id, 'ses_1')
  assert.match(forked.session_id, /^ses_fork_/)
  assert.equal(harness.fake.state.forkCalls[0].body.messageID, 'asst-1')
  const latest = await call(harness, 'session.fork', { session_id: 'ses_1' })
  assert.match(latest.session_id, /^ses_fork_/)
  assert.equal(harness.fake.state.forkCalls[1].body.messageID, 'user-2')
  await assert.rejects(call(harness, 'session.fork', { session_id: 'ses_1', at_seq: 9 }), error => error.code === ERROR.GUARD_MISMATCH)
  await assert.rejects(call(harness, 'session.fork', { session_id: 'ses_1', at_seq: 0 }), error => error.code === ERROR.INVALID_PARAMS)
  addSession(harness.fake, 'empty', [])
  await assert.rejects(call(harness, 'session.fork', { session_id: 'empty' }), error => error.code === ERROR.GUARD_MISMATCH)
  await assert.rejects(call(harness, 'session.fork', { session_id: 'missing' }), error => error.code === ERROR.NOT_FOUND)
  harness.fake.state.errors['session.fork'] = Object.assign(new Error('bad'), { status: 400 })
  await assert.rejects(call(harness, 'session.fork', { session_id: 'ses_1' }), error => error.code === ERROR.GUARD_MISMATCH)
  await harness.server.close()
})

test('session.message_reply reports committed, input_required, pending and uncertain', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [userRow('submitted-1'), assistantRow('asst-1', 'ses_1', { parentID: 'submitted-1' })])
  assert.deepEqual(await call(harness, 'session.message_reply', { session_id: 'ses_1', submitted_message_id: 'submitted-1' }), {
    state: 'committed',
    message_id: 'asst-1',
    source_locator: 'oc:msg:asst-1',
    projection_id: 'whalerein/opencode/v1',
  })
  addSession(harness.fake, 'pending_session', [
    userRow('submitted-2', 'pending_session'),
    { info: message('asst-2', 'pending_session', 'assistant', { parentID: 'submitted-2' }), parts: [] },
  ])
  harness.fake.state.statuses['pending_session'] = { type: 'busy' }
  assert.deepEqual(
    await call(harness, 'session.message_reply', { session_id: 'pending_session', submitted_message_id: 'submitted-2' }),
    { state: 'pending' },
  )
  await harness.event('permission.asked', approvalPayload({ id: 'per_pending', sessionID: 'pending_session' }))
  assert.deepEqual(
    await call(harness, 'session.message_reply', { session_id: 'pending_session', submitted_message_id: 'submitted-2' }),
    { state: 'input_required', kinds: ['approval'] },
  )
  assert.deepEqual(
    await call(harness, 'session.message_reply', { session_id: 'ses_1', submitted_message_id: 'unknown' }),
    { state: 'uncertain' },
  )
  await assert.rejects(
    call(harness, 'session.message_reply', { session_id: 'ses_1' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    call(harness, 'session.message_reply', { session_id: 'missing', submitted_message_id: 'x' }),
    error => error.code === ERROR.NOT_FOUND,
  )
  await harness.server.close()
})

test('the event pump maps a text turn end to committed live.ended then run_phase', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('message.part.delta', {
    sessionID: 'ses_1', messageID: 'asst-1', partID: 'p1', field: 'text', delta: 'Hello ',
  })
  await harness.event('message.part.delta', {
    sessionID: 'ses_1', messageID: 'asst-1', partID: 'p1', field: 'text', delta: 'world',
  })
  await harness.event('message.part.updated', {
    sessionID: 'ses_1', part: { id: 'p1', sessionID: 'ses_1', messageID: 'asst-1', type: 'text', text: 'Hello world' },
  })
  harness.fake.state.messages.set('ses_1', [
    userRow('user-1'),
    assistantRow('asst-1', 'ses_1', { parentID: 'user-1', text: 'Hello world' }),
  ])
  await harness.event('message.updated', {
    sessionID: 'ses_1',
    info: message('asst-1', 'ses_1', 'assistant', { parentID: 'user-1', finish: 'stop', time: { created: 2, completed: 3 } }),
  })
  harness.fake.state.statuses['ses_1'] = { type: 'idle' }
  await harness.event('session.idle', { sessionID: 'ses_1' })
  await harness.event('session.idle', { sessionID: 'ses_1' })
  const methods = harness.client.notifications.map(entry => entry.method)
  assert.deepEqual(methods, [
    'run_phase', 'live.started', 'live.delta', 'live.delta',
    'history.batch', 'live.ended', 'run_phase',
  ])
  assert.equal(harness.client.notifications[0].params.running, true)
  const batch = harness.client.notifications.find(entry => entry.method === 'history.batch')
  assert.equal(batch.params.cursor, 'oc:2:2')
  assert.equal(batch.params.messages[0].message_id, 'asst-1')
  const ended = harness.client.notifications.find(entry => entry.method === 'live.ended')
  assert.equal(ended.params.committed, true)
  assert.equal(ended.params.committed_seq, 2)
  assert.equal(ended.params.attempt, 'asst-1')
  assert.equal(harness.client.notifications.at(-1).params.running, false)
  await harness.server.close()
})

test('a session.status idle event alone ends the turn', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  harness.fake.state.statuses['ses_1'] = { type: 'idle' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'idle' } })
  const methods = harness.client.notifications.map(entry => entry.method)
  assert.deepEqual(methods, ['run_phase', 'live.ended', 'run_phase'])
  assert.equal(harness.client.notifications[1].params.committed, false)
  await harness.server.close()
})

test('the event pump reports a failed turn as not committed', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  const failed = message('asst-1', 'ses_1', 'assistant', {
    parentID: 'user-1', time: { created: 2, completed: 3 }, error: { name: 'MessageAbortedError', data: { message: 'aborted' } },
  })
  harness.fake.state.messages.set('ses_1', [
    userRow('user-1'),
    { info: failed, parts: [] },
  ])
  await harness.event('message.updated', { sessionID: 'ses_1', info: failed })
  harness.fake.state.statuses['ses_1'] = { type: 'idle' }
  await harness.event('session.idle', { sessionID: 'ses_1' })
  const ended = notifications(harness, 'live.ended')[0]
  assert.equal(ended.committed, false)
  assert.equal(Object.hasOwn(ended, 'committed_seq'), false)
  await harness.server.close()
})

test('the event pump deduplicates settled batches and updates session metadata', async () => {
  const harness = await createHarness({ fake: { providers: { providers: [], default: {} } } })
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  await harness.event('session.created', {
    info: { id: 'ses_1', title: 'Updated title', directory: harness.fixture.directory, time: { created: 1, updated: 2 } },
  })
  await harness.event('session.updated', {
    info: {
      id: 'ses_1',
      title: 'Updated title',
      directory: harness.fixture.directory,
      model: { providerID: 'fake', modelID: 'session-model' },
      agent: 'build',
      time: { created: 1, updated: 3 },
    },
  })
  harness.fake.state.messages.set('ses_1', [userRow('user-1')])
  const info = message('user-1', 'ses_1', 'user')
  await harness.event('message.updated', { sessionID: 'ses_1', info })
  await harness.event('message.updated', { sessionID: 'ses_1', info })
  const batches = notifications(harness, 'history.batch')
  assert.equal(batches.length, 1)
  assert.equal(batches[0].messages[0].message_id, 'user-1')
  // The session-updated model becomes the send model when no catalog default
  // exists, and the event agent is not used as a prompt agent.
  await call(harness, 'session.send', { session_id: 'ses_1', content: 'next' })
  assert.deepEqual(harness.fake.state.promptCalls[0].body.model, { providerID: 'fake', modelID: 'session-model' })
  // A resolved project config model is the default for a session without a
  // known native model, beating the bundled provider default.
  harness.server.hooks.config({ model: 'fake/configured-model' })
  addSession(harness.fake, 'ses_2', [])
  await call(harness, 'session.send', { session_id: 'ses_2', content: 'configured' })
  assert.deepEqual(harness.fake.state.promptCalls[1].body.model, { providerID: 'fake', modelID: 'configured-model' })
  await harness.server.close()
})

test('the event pump applies divergence resets and reasoning kinds', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  await harness.event('message.part.updated', {
    sessionID: 'ses_1', part: { id: 'r1', sessionID: 'ses_1', messageID: 'a1', type: 'reasoning', text: '' },
  })
  await harness.event('message.part.delta', { sessionID: 'ses_1', messageID: 'a1', partID: 'r1', field: 'text', delta: 'why' })
  await harness.event('message.part.updated', {
    sessionID: 'ses_1', part: { id: 'r1', sessionID: 'ses_1', messageID: 'a1', type: 'reasoning', text: 'totally different' },
  })
  await harness.event('message.part.delta', { sessionID: 'ses_1', messageID: 'a1', partID: 'r1', field: 'other', delta: 'ignored' })
  await harness.event('message.part.updated', { sessionID: 'ses_1', part: { id: 'x', messageID: 'a1', type: 'tool' } })
  const frames = harness.client.notifications
  assert.deepEqual(frames.map(entry => entry.method), [
    'run_phase', 'live.started', 'live.delta', 'live.reset',
  ])
  assert.equal(frames[2].params.kind, 'reasoning')
  assert.equal(frames[3].params.text, 'totally different')
  await harness.server.close()
})

test('the event pump notifies approval subscribers and ignores unknown events', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  harness.server.methods['approval.subscribe']({ session_id: 'ses_1' }, harness.client)
  await harness.event('permission.asked', approvalPayload())
  const asked = notifications(harness, 'approval.changed')
  assert.equal(asked.length, 1)
  assert.equal(asked[0].kind, 'asked')
  await harness.event('permission.replied', { sessionID: 'ses_1', requestID: 'per_1', reply: 'once' })
  await harness.tick()
  const resolved = notifications(harness, 'approval.changed')
  assert.equal(resolved.length, 1)
  assert.equal(resolved[0].kind, 'resolved')
  assert.equal(resolved[0].winner, 'local')
  await harness.event('some.unknown.event', { sessionID: 'ses_1' })
  await harness.event('message.updated', {})
  await harness.event('session.idle', {})
  await harness.event('message.part.delta', {})
  await harness.event('message.part.updated', {})
  await harness.event('permission.replied', {})
  await harness.event('session.status', {})
  await harness.server.close()
})

test('session.deleted closes session watches and forgets state', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  await harness.event('session.deleted', { sessionID: 'ses_1' })
  await harness.event('session.deleted', { sessionID: 'ses_1' })
  harness.fake.state.messages.set('ses_1', [userRow('user-1')])
  await harness.event('message.updated', { sessionID: 'ses_1', info: message('user-1', 'ses_1', 'user') })
  assert.equal(harness.client.notifications.filter(entry => entry.method === 'history.batch').length, 0)
  await harness.server.close()
})

test('a failed history re-read does not break the event pump', async () => {
  const harness = await createHarness()
  addSession(harness.fake, 'ses_1', [])
  await call(harness, 'session.watch', { session_id: 'ses_1' })
  await harness.tick()
  harness.client.clear()
  harness.fake.state.errors['session.messages'] = new Error('boom')
  await harness.event('message.updated', { sessionID: 'ses_1', info: message('user-1', 'ses_1', 'user') })
  assert.equal(harness.client.notifications.length, 0)
  harness.fake.state.statuses['ses_1'] = { type: 'busy' }
  await harness.event('session.status', { sessionID: 'ses_1', status: { type: 'busy' } })
  harness.fake.state.statuses['ses_1'] = { type: 'idle' }
  await harness.event('session.idle', { sessionID: 'ses_1' })
  assert.ok(notifications(harness, 'live.ended').length === 1)
  await harness.server.close()
})
