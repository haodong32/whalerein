import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR } from '@whalerein/app-server-kit'

import { createSessions } from '../src/sessions.js'
import { createTransportClient } from './fake-opencode.js'
import {
  addSession, assistantRow, createHarness, userRow,
} from './harness.js'

test('session.list sorts by updated time, paginates with cursor, and rejects stale cursor', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_a', [], { title: 'A', updated: 100 })
  addSession(fake, 'ses_b', [], { title: 'B', updated: 300, busy: 300 })
  addSession(fake, 'ses_c', [], { title: 'C', updated: 200, archived: 205 })

  const p1 = await server.methods['session.list']({ limit: 2 })
  assert.deepEqual(p1.items.map(i => i.session_id), ['ses_b', 'ses_c'])
  assert.equal(p1.items[0].running, true)
  assert.equal(p1.items[1].archived, true)
  assert.ok(p1.next_cursor)

  const p2 = await server.methods['session.list']({ limit: 2, cursor: p1.next_cursor })
  assert.deepEqual(p2.items.map(i => i.session_id), ['ses_a'])
  assert.equal(p2.next_cursor, undefined)

  // Mutate updated time -> stale cursor rejects with GUARD_MISMATCH.
  fake.state.sessions.get('ses_a').time.updated = 999
  await assert.rejects(
    server.methods['session.list']({ cursor: p1.next_cursor }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  await assert.rejects(
    server.methods['session.list']({ cursor: 'bad-cursor' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await server.close()
})

test('session.state and session.wait_state reflect running state and hydrated permissions', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [
    userRow('msg_u1', 'hi'),
    assistantRow('msg_a1', { finish: undefined, time: { created: 2 } }),
  ], { busy: 50 })
  fake.state.permissions.set('ses_1', [{
    id: 'per_1',
    sessionID: 'ses_1',
    action: 'bash',
    resources: ['echo hi'],
    source: { type: 'tool', messageID: 'msg_a1', id: 'call_1' },
  }])

  const st = await server.methods['session.state']({ session_id: 'ses_1' })
  assert.equal(st.state.running, true)
  assert.equal(st.state.phase, 'running')
  assert.equal(st.state.turn_id, 'msg_a1')

  const wst = await server.methods['session.wait_state']({ session_id: 'ses_1' })
  assert.equal(wst.state.running, true)
  assert.deepEqual(wst.state.pending_input, ['approval'])

  fake.state.sessions.get('ses_1').time.idle = 60
  const idleSt = await server.methods['session.state']({ session_id: 'ses_1' })
  assert.equal(idleSt.state.running, false)
  assert.equal(idleSt.state.phase, 'idle')
  await server.close()
})

test('wait_state, session.list, and message_reply retire approvals resolved natively without a reply event', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [
    userRow('msg_u1', 'hi'),
    assistantRow('msg_a1', { finish: undefined, time: { created: 2 } }),
  ], { busy: 50 })
  fake.state.permissions.set('ses_1', [{
    id: 'per_1',
    sessionID: 'ses_1',
    action: 'bash',
    resources: ['echo hi'],
    source: { type: 'tool', messageID: 'msg_a1', id: 'call_1' },
  }])

  const waiting = await server.methods['session.wait_state']({ session_id: 'ses_1' })
  assert.deepEqual(waiting.state.pending_input, ['approval'])
  assert.equal((await server.methods['session.list']({})).items.find(item => item.session_id === 'ses_1').needs_confirmation, true)
  assert.deepEqual(
    await server.methods['session.message_reply']({ session_id: 'ses_1', submitted_message_id: 'msg_u1' }),
    { state: 'input_required', kinds: ['approval'] },
  )

  // The native UI resolves the permission without a permission.replied event.
  fake.state.permissions.set('ses_1', [])
  const settled = await server.methods['session.wait_state']({ session_id: 'ses_1' })
  assert.deepEqual(settled.state.pending_input, [])
  assert.equal((await server.methods['session.list']({})).items.find(item => item.session_id === 'ses_1').needs_confirmation, false)
  assert.deepEqual(server.methods['approval.list']({ session_id: 'ses_1' }).items, [])
  assert.deepEqual(
    await server.methods['session.message_reply']({ session_id: 'ses_1', submitted_message_id: 'msg_u1' }),
    { state: 'pending' },
  )
  await server.close()
})

test('session.history normalizes v2 context messages and drops internal plumbing', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [
    { id: 'msg_p1', type: 'model-switched', time: { created: 1 } },
    userRow('msg_u1', 'hello'),
    assistantRow('msg_a1', { text: 'world' }),
    { id: 'msg_p2', type: 'idle', time: { created: 4 } },
  ])

  const page = await server.methods['session.history']({ session_id: 'ses_1' })
  assert.equal(page.head_seq, 2)
  assert.deepEqual(page.messages.map(m => m.message_id), ['msg_u1', 'msg_a1'])
  assert.equal(page.messages[0].text, 'hello')
  assert.equal(page.messages[1].text, 'world')
  await server.close()
})

test('session.watch delivers opening batch, gap on stale from_seq, live stream, settled batch, and turn end', async () => {
  const { fake, server, client, event, tick } = await createHarness()
  addSession(fake, 'ses_1', [userRow('msg_u1', 'hi')])

  const activityWatch = server.methods['session.watch_activity']({}, client)
  const watched = await server.methods['session.watch']({ session_id: 'ses_1', from_seq: 0 }, client)
  await tick()
  const openingBatches = client.take('history.batch')
  assert.equal(openingBatches.length, 1)
  assert.equal(openingBatches[0].session_id, 'ses_1')
  const gaps = client.take('session.gap')
  assert.equal(gaps.length, 1)
  assert.equal(gaps[0].reason, 'resume_unavailable')

  // Stream a full OpenCode v2 turn.
  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.step.started', { sessionID: 'ses_1', assistantMessageID: 'msg_a1' })
  await event('session.reasoning.delta', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, delta: 'hmm' })
  await event('session.reasoning.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, text: 'hmm!' })
  await event('session.text.delta', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, delta: 'hel' })
  await event('session.text.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, text: 'hello' })

  // Commit assistant message in fake context before step/execution end.
  fake.appendMessage('ses_1', assistantRow('msg_a1', { text: 'hello' }))
  await event('session.step.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', finish: 'stop' })
  await event('session.execution.succeeded', { sessionID: 'ses_1' })

  const methods = client.notifications.map(n => n.method)
  assert.ok(methods.includes('run_phase'))
  assert.ok(methods.includes('live.started'))
  assert.ok(methods.includes('live.delta'))
  assert.ok(methods.includes('history.batch'))
  assert.ok(methods.includes('live.ended'))
  const ended = client.notifications.find(n => n.method === 'live.ended').params
  assert.equal(ended.committed, true)
  assert.equal(ended.attempt, 'msg_a1')
  assert.equal(ended.committed_seq, 2)

  // Activity watch saw turn_started and turn_ended.
  const activities = client.take('session.activity')
  assert.ok(activities.some(a => a.kind === 'turn_started'))
  assert.ok(activities.some(a => a.kind === 'turn_ended' && a.committed === true))

  server.methods['session.unwatch']({ watch_id: watched.watch_id }, client)
  server.methods['session.unwatch_activity']({ watch_id: activityWatch.watch_id }, client)
  await server.close()
})

// RFC v1 §10.3: `live.ended` MUST immediately precede that watch's
// `run_phase:false` for the same session, with no other same-session
// notification interleaved. Two watches on one connection previously received
// ended(w1), ended(w2), run_phase(w1), run_phase(w2), so an adjacency-keyed
// client could mis-attribute the turn outcome.
test('two watches on one connection keep live.ended adjacent to run_phase', async () => {
  const { fake, server, client, event, tick } = await createHarness()
  addSession(fake, 'ses_1', [userRow('msg_u1', 'hi')])
  const first = await server.methods['session.watch']({ session_id: 'ses_1', from_seq: 0 }, client)
  const second = await server.methods['session.watch']({ session_id: 'ses_1', from_seq: 0 }, client)
  await tick()
  client.clear()

  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.step.started', { sessionID: 'ses_1', assistantMessageID: 'msg_a1' })
  await event('session.text.delta', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, delta: 'hel' })
  await event('session.text.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', ordinal: 0, text: 'hello' })
  fake.appendMessage('ses_1', assistantRow('msg_a1', { text: 'hello' }))
  await event('session.step.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a1', finish: 'stop' })
  await event('session.execution.succeeded', { sessionID: 'ses_1' })

  const observed = client.notifications
    .map((entry, index) => ({ ...entry, index }))
    .filter(entry => entry.method === 'live.ended'
      || (entry.method === 'run_phase' && entry.params.running === false))
  for (const watchId of [first.watch_id, second.watch_id]) {
    const ended = observed.find(entry => entry.method === 'live.ended' && entry.params.watch_id === watchId)
    assert.ok(ended, `watch ${watchId} received live.ended`)
    const next = client.notifications[ended.index + 1]
    assert.equal(
      next?.method,
      'run_phase',
      `watch ${watchId} boundary order: ${JSON.stringify(observed.map(entry => [entry.method, entry.params.watch_id]))}`,
    )
    assert.equal(next.params.watch_id, watchId)
    assert.equal(next.params.running, false)
  }
  await server.close()
})

function gatePermissionList(fake, state, wait) {
  const original = fake.ctx.permission.list
  fake.ctx.permission.list = async (args) => {
    state.entered = true
    await wait
    return original.call(fake.ctx.permission, args)
  }
}

function gateFormList(fake, state, wait) {
  fake.ctx.form = {
    list: async () => {
      state.entered = true
      await wait
      return []
    },
  }
}

async function runWatchSetupRace({ priorRows, installGate, baseline, settledSeq }) {
  const { fake, server, client, event, tick } = await createHarness()
  addSession(fake, 'ses_1', priorRows)
  const snapshot = await server.methods['session.history']({ session_id: 'ses_1' })
  assert.equal(snapshot.head_seq, baseline)

  let releaseGate
  const gate = new Promise(resolve => { releaseGate = resolve })
  const state = { entered: false }
  installGate(fake, state, gate)

  // The client opens a live watch; watch setup snapshots messages and then
  // pauses in a slow native hydration call (permission.list / form.list).
  const watching = server.methods['session.watch']({ session_id: 'ses_1' }, client)
  for (let index = 0; index < 100 && !state.entered; index += 1) await tick()
  assert.equal(state.entered, true, 'watch setup paused in native hydration')

  // A complete turn commits while watch setup is still waiting.
  const pendingEvents = [
    server.handleEvent({ type: 'session.execution.started', data: { sessionID: 'ses_1' } }),
    server.handleEvent({ type: 'session.step.started', data: { sessionID: 'ses_1', assistantMessageID: 'msg_a1' } }),
  ]
  fake.appendMessage('ses_1', assistantRow('msg_a1', { text: 'final answer' }))
  pendingEvents.push(
    server.handleEvent({ type: 'session.step.ended', data: { sessionID: 'ses_1', assistantMessageID: 'msg_a1', finish: 'stop' } }),
    server.handleEvent({ type: 'session.execution.succeeded', data: { sessionID: 'ses_1' } }),
  )
  await tick()
  releaseGate()
  const watched = await watching
  await Promise.all(pendingEvents)
  await tick()

  assert.equal(watched.baseline_seq, baseline)
  const scoped = client.notifications.filter(entry => entry.params.watch_id === watched.watch_id)
  const batches = scoped.filter(entry => entry.method === 'history.batch')
  assert.equal(batches[0].params.cursor, `seq:${baseline}`)
  assert.deepEqual(batches[0].params.messages, [])
  const settled = batches.slice(1).flatMap(entry => entry.params.messages ?? [])
  assert.deepEqual(settled.map(message => message.message_id), ['msg_a1'])
  assert.equal(batches[1].params.cursor, `seq:${settledSeq}`)
  assert.ok(!scoped.some(entry => entry.method === 'session.gap'))

  const endedIndex = scoped.findIndex(entry => entry.method === 'live.ended')
  assert.ok(endedIndex >= 0, 'watch receives the turn end committed during setup')
  const ended = scoped[endedIndex].params
  assert.equal(ended.committed, true)
  assert.equal(ended.attempt, 'msg_a1')
  assert.equal(ended.committed_seq, settledSeq)
  assert.equal(scoped[endedIndex + 1]?.method, 'run_phase')
  assert.equal(scoped[endedIndex + 1].params.running, false)

  // The next turn continues from the previous cursor without duplicates.
  client.clear()
  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.step.started', { sessionID: 'ses_1', assistantMessageID: 'msg_a2' })
  fake.appendMessage('ses_1', assistantRow('msg_a2', { text: 'second answer' }))
  await event('session.step.ended', { sessionID: 'ses_1', assistantMessageID: 'msg_a2', finish: 'stop' })
  await event('session.execution.succeeded', { sessionID: 'ses_1' })
  await tick()
  const nextBatches = client.notifications.filter(entry => entry.method === 'history.batch')
  assert.equal(nextBatches.length, 1)
  assert.equal(nextBatches[0].params.from, `seq:${settledSeq}`)
  assert.equal(nextBatches[0].params.cursor, `seq:${settledSeq + 1}`)
  assert.deepEqual(nextBatches[0].params.messages.map(message => message.message_id), ['msg_a2'])
  const nextEnded = client.notifications.find(entry => entry.method === 'live.ended')
  assert.equal(nextEnded?.params.committed, true)
  assert.equal(nextEnded?.params.attempt, 'msg_a2')
  await server.close()
}

test('watch setup race with prior history preserves a turn committed during permission hydration', async () => {
  await runWatchSetupRace({
    priorRows: [userRow('msg_u1', 'hi')],
    installGate: gatePermissionList,
    baseline: 1,
    settledSeq: 2,
  })
})

test('watch setup race with empty history preserves a turn committed during form hydration', async () => {
  await runWatchSetupRace({
    priorRows: [],
    installGate: gateFormList,
    baseline: 0,
    settledSeq: 1,
  })
})

test('session.create validates cwd/workspace_id/preset and switches agent', async () => {
  const { fixture, fake, server } = await createHarness()
  const created = await server.methods['session.create']({ cwd: fixture.directory, preset: 'plan' })
  assert.equal(created.disposition, 'created')
  assert.deepEqual(fake.state.switchAgentCalls, [{ sessionID: created.session_id, agent: 'plan' }])

  await assert.rejects(
    server.methods['session.create']({ cwd: '/elsewhere' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    server.methods['session.create']({ cwd: fixture.directory, workspace_id: fixture.directory }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    server.methods['session.create']({ preset: 'missing-agent' }),
    error => error.code === ERROR.CREATE_PRESET_NOT_FOUND,
  )
  await server.close()
})

test('direct createSessions create validates explicit cwd without hasDirectory using the client default directory', async () => {
  const createCalls = []
  const sessions = createSessions({
    client: {
      directory: '/work/default',
      sessionCreate: async (body, options) => {
        createCalls.push({ body, options })
        return { id: 'ses_direct', location: { directory: options?.cwd ?? '/work/default' } }
      },
    },
  })
  try {
    const created = await sessions.methods['session.create']({ cwd: '/work/default' })
    assert.deepEqual(created, { session_id: 'ses_direct', disposition: 'created' })
    assert.deepEqual(createCalls[0], { body: {}, options: { cwd: '/work/default' } })

    await assert.rejects(
      sessions.methods['session.create']({ cwd: '/work/other' }),
      error => error.code === ERROR.INVALID_PARAMS,
    )
    assert.equal(createCalls.length, 1)

    const defaulted = await sessions.methods['session.create']({})
    assert.deepEqual(defaulted, { session_id: 'ses_direct', disposition: 'created' })
    assert.deepEqual(createCalls[1], { body: {}, options: undefined })
  } finally {
    sessions.close()
  }
})

test('session.history enforces max_bytes on real large pages and continues without gaps or duplicates', async () => {
  const { fake, server } = await createHarness()
  const rows = []
  for (let index = 0; index < 6; index += 1) {
    rows.push(userRow(`msg_u${index}`, `question ${index}`))
    rows.push(assistantRow(`msg_a${index}`, { text: `answer ${index} ` + 'x'.repeat(100_000) }))
  }
  addSession(fake, 'ses_large', rows)
  addSession(fake, 'ses_small', [userRow('msg_su1', 'hi'), assistantRow('msg_sa1', { text: 'hello' })])
  const maxBytes = 384 * 1024
  const budget = Math.max(Math.floor(maxBytes * 4 / 5), 4 * 1024)
  try {
    const chunks = []
    let cursor
    let pages = 0
    for (;;) {
      const page = await server.methods['session.history']({
        session_id: 'ses_large',
        limit: 100,
        ...(cursor === undefined ? {} : { cursor }),
        max_bytes: maxBytes,
      })
      pages += 1
      assert.ok(Buffer.byteLength(JSON.stringify(page.messages)) <= budget, `page ${pages} messages within budget`)
      assert.ok(Buffer.byteLength(JSON.stringify(page)) <= maxBytes, `page ${pages} response within max_bytes`)
      assert.equal(page.head_seq, 12)
      assert.ok(page.messages.length > 0)
      chunks.push(page.messages.map(message => message.message_id))
      if (!page.has_more) {
        assert.equal(Object.hasOwn(page, 'next_cursor'), false)
        break
      }
      assert.equal(typeof page.next_cursor, 'string')
      cursor = page.next_cursor
      assert.ok(pages < 20, 'pagination must advance')
    }
    assert.ok(pages > 1)
    assert.deepEqual(chunks.reverse().flat(), rows.map(row => row.id))

    for (const invalid of [-5, 'not-a-number', 1.5]) {
      await assert.rejects(
        server.methods['session.history']({ session_id: 'ses_large', max_bytes: invalid }),
        error => error.code === ERROR.INVALID_PARAMS,
      )
    }

    // max_bytes=0 means no caller byte trim; small histories are unchanged by a budget.
    const unbounded = await server.methods['session.history']({ session_id: 'ses_large', limit: 100, max_bytes: 0 })
    assert.equal(unbounded.messages.length, 12)
    assert.equal(unbounded.has_more, false)
    const plainSmall = await server.methods['session.history']({ session_id: 'ses_small', limit: 100 })
    const budgetSmall = await server.methods['session.history']({ session_id: 'ses_small', limit: 100, max_bytes: maxBytes })
    assert.deepEqual(budgetSmall, plainSmall)
    assert.deepEqual(budgetSmall.messages.map(message => message.message_id), ['msg_su1', 'msg_sa1'])
    assert.equal(budgetSmall.has_more, false)
  } finally {
    await server.close()
  }
})

test('session.send validates content/mode/expected_turn, calls ctx.session.prompt, and session.cancel interrupts', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [assistantRow('msg_a1', { finish: undefined, time: { created: 2 } })], { busy: 10 })

  const sent = await server.methods['session.send']({
    session_id: 'ses_1',
    content: [{ type: 'text', text: 'line1' }, { type: 'text', text: 'line2' }],
    request_id: 'msg_custom123',
    expected_turn: 'msg_a1',
  })
  assert.equal(sent.outcome, 'accepted')
  assert.equal(sent.message_id, 'msg_custom123')
  assert.deepEqual(fake.state.promptCalls[0], { sessionID: 'ses_1', id: 'msg_custom123', text: 'line1\nline2' })

  const sentStr = await server.methods['session.send']({ session_id: 'ses_1', content: 'plain text' })
  assert.equal(sentStr.outcome, 'accepted')

  await assert.rejects(
    server.methods['session.send']({ session_id: 'ses_1', content: '   ' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    server.methods['session.send']({ session_id: 'ses_1', content: 'hi', attachments: [{ id: 'a1' }] }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await server.methods['session.send']({ session_id: 'ses_1', content: 'steer now', mode: 'steer' })
  assert.equal(fake.state.promptCalls.at(-1).delivery, 'steer')
  await assert.rejects(
    server.methods['session.send']({ session_id: 'ses_1', content: 'hi', mode: 'invalid' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )
  await assert.rejects(
    server.methods['session.send']({ session_id: 'ses_1', content: 'hi', expected_turn: 'wrong' }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )

  const cancelled = await server.methods['session.cancel']({ session_id: 'ses_1' })
  assert.deepEqual(cancelled, { outcome: 'accepted' })
  assert.deepEqual(fake.state.interruptCalls, ['ses_1'])
  await server.close()
})

test('session.cancel fences expected_turn against the running turn without interrupting a newer turn', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [
    userRow('msg_u7', 'turn seven'),
    assistantRow('msg_t7', { finish: 'stop' }),
    userRow('msg_u8', 'turn eight'),
    assistantRow('msg_t8', { finish: undefined, time: { created: 3 } }),
  ], { busy: 10 })

  await assert.rejects(
    server.methods['session.cancel']({ session_id: 'ses_1', expected_turn: 'msg_t7' }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  await assert.rejects(
    server.methods['session.cancel']({ session_id: 'ses_1', expected_turn: 'msg_missing' }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  for (const invalid of ['', 8, null]) {
    await assert.rejects(
      server.methods['session.cancel']({ session_id: 'ses_1', expected_turn: invalid }),
      error => error.code === ERROR.INVALID_PARAMS,
    )
  }
  // Rejected fences never reach the native interrupt.
  assert.deepEqual(fake.state.interruptCalls, [])

  assert.deepEqual(
    await server.methods['session.cancel']({ session_id: 'ses_1', expected_turn: 'msg_t8' }),
    { outcome: 'accepted' },
  )
  assert.deepEqual(fake.state.interruptCalls, ['ses_1'])

  // Absent expected_turn keeps the existing unconditional cancel behavior.
  assert.deepEqual(await server.methods['session.cancel']({ session_id: 'ses_1' }), { outcome: 'accepted' })
  assert.deepEqual(fake.state.interruptCalls, ['ses_1', 'ses_1'])
  await server.close()
})

test('session.cancel with expected_turn follows the live attempt and fails closed when idle', async () => {
  const { fake, server, event } = await createHarness()
  addSession(fake, 'ses_live', [userRow('msg_u7', 'turn seven'), assistantRow('msg_t7', { finish: 'stop' })])
  await event('session.execution.started', { sessionID: 'ses_live' })
  await event('session.step.started', { sessionID: 'ses_live', assistantMessageID: 'msg_t8' })

  // The completed previous turn is not the live target.
  await assert.rejects(
    server.methods['session.cancel']({ session_id: 'ses_live', expected_turn: 'msg_t7' }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  assert.deepEqual(fake.state.interruptCalls, [])
  assert.deepEqual(
    await server.methods['session.cancel']({ session_id: 'ses_live', expected_turn: 'msg_t8' }),
    { outcome: 'accepted' },
  )
  assert.deepEqual(fake.state.interruptCalls, ['ses_live'])

  addSession(fake, 'ses_idle', [userRow('msg_u1', 'question'), assistantRow('msg_a1', { text: 'answer' })])
  await assert.rejects(
    server.methods['session.cancel']({ session_id: 'ses_idle', expected_turn: 'msg_a1' }),
    error => error.code === ERROR.GUARD_MISMATCH,
  )
  assert.deepEqual(fake.state.interruptCalls, ['ses_live'])
  // Absent expected_turn still interrupts natively even when no turn is running.
  assert.deepEqual(await server.methods['session.cancel']({ session_id: 'ses_idle' }), { outcome: 'accepted' })
  assert.deepEqual(fake.state.interruptCalls, ['ses_live', 'ses_idle'])
  await server.close()
})

test('session.message_reply reports committed, input_required, pending, and uncertain states', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [
    userRow('msg_u1', 'question'),
    assistantRow('msg_a1', { text: 'answer' }),
  ])

  const committed = await server.methods['session.message_reply']({
    session_id: 'ses_1',
    submitted_message_id: 'msg_u1',
  })
  assert.deepEqual(committed, {
    state: 'committed',
    message_id: 'msg_a1',
    source_locator: 'oc:msg:msg_a1',
    projection_id: 'whalerein/opencode/v1',
  })

  addSession(fake, 'ses_2', [userRow('msg_u2', 'q2')], { busy: 10 })
  assert.deepEqual(
    await server.methods['session.message_reply']({ session_id: 'ses_2', submitted_message_id: 'msg_u2' }),
    { state: 'pending' },
  )

  fake.state.permissions.set('ses_2', [{
    id: 'per_1', sessionID: 'ses_2', action: 'bash', resources: ['ls'],
  }])
  assert.deepEqual(
    await server.methods['session.message_reply']({ session_id: 'ses_2', submitted_message_id: 'msg_u2' }),
    { state: 'input_required', kinds: ['approval'] },
  )

  addSession(fake, 'ses_3', [userRow('msg_u3', 'q3')])
  assert.deepEqual(
    await server.methods['session.message_reply']({ session_id: 'ses_3', submitted_message_id: 'msg_u3' }),
    { state: 'uncertain' },
  )
  await server.close()
})

test('handles permission, failure/interrupt, deletion, and model catalog invalidation events', async () => {
  const { fake, server, client, event } = await createHarness()
  addSession(fake, 'ses_1', [])
  server.methods['session.watch_activity']({}, client)
  await server.methods['session.watch']({ session_id: 'ses_1' }, client)

  await event('session.renamed', { sessionID: 'ses_1', title: 'Renamed' })
  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('permission.asked', { id: 'per_x', sessionID: 'ses_1', action: 'bash', resources: ['rm'] })
  await event('permission.replied', { sessionID: 'ses_1', requestID: 'per_x', reply: 'once' })
  await event('session.execution.failed', { sessionID: 'ses_1', error: { message: 'err' } })
  const endedFailed = client.take('live.ended')
  assert.equal(endedFailed[0].committed, false)

  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.execution.interrupted', { sessionID: 'ses_1', reason: 'user' })
  assert.equal(client.take('live.ended')[0].committed, false)

  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.idle', { sessionID: 'ses_1' })
  assert.equal(client.take('live.ended')[0].committed, false)

  await event('model.updated', {})
  await event('provider.updated', {})
  await event('session.deleted', { sessionID: 'ses_1' })
  await event('unknown.event', { foo: 'bar' })
  await server.close()
})

test('early stop and failure turns emit live.ended with a non-empty attempt', async () => {
  const { fake, server, client, event } = await createHarness()
  addSession(fake, 'ses_1', [])
  server.methods['session.watch_activity']({}, client)
  await server.methods['session.watch']({ session_id: 'ses_1' }, client)

  // User stops immediately after send: no assistant message or delta exists.
  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.execution.interrupted', { sessionID: 'ses_1', reason: 'user' })
  const interrupted = client.take('live.ended')
  assert.equal(interrupted.length, 1)
  assert.equal(interrupted[0].session_id, 'ses_1')
  assert.equal(interrupted[0].committed, false)
  assert.equal(typeof interrupted[0].attempt, 'string')
  assert.ok(interrupted[0].attempt.length > 0, 'interrupted live.ended must carry an attempt')

  // Early model failure before any assistant attempt was streamed.
  await event('session.execution.started', { sessionID: 'ses_1' })
  await event('session.execution.failed', { sessionID: 'ses_1', error: { message: 'boom' } })
  const failed = client.take('live.ended')
  assert.equal(failed.length, 1)
  assert.equal(failed[0].committed, false)
  assert.equal(typeof failed[0].attempt, 'string')
  assert.ok(failed[0].attempt.length > 0, 'failed live.ended must carry an attempt')
  assert.notEqual(failed[0].attempt, interrupted[0].attempt)

  // The authoritative turn end still follows the previous turn boundary.
  const phases = client.notifications
    .filter(entry => entry.method === 'run_phase')
    .map(entry => entry.params.running)
  assert.deepEqual(phases, [true, false, true, false])
  await server.close()
})

test('commands.list aggregates OpenCode v2 commands and skills and gates unknown sessions', async () => {
  const { fake, server } = await createHarness({
    fake: {
      commands: [
        { name: 'compact', description: 'Compact session history' },
        { name: '/compact', description: 'Duplicate command' },
        { name: '   ', description: 'Blank ignored' },
      ],
      skills: [
        { id: 'sk_1', name: 'review', description: 'Review current diff', path: '/tmp/SKILL.md', content: '' },
        { name: 'review', description: 'Duplicate skill', path: '/tmp/SKILL2.md', content: '' },
        { name: '', description: 'Empty ignored' },
      ],
    },
  })
  addSession(fake, 'ses_1', [])
  assert.equal(server.capabilities.includes('commands.list'), true)
  assert.equal(server.capabilities.includes('session.send.staged_file'), true)
  assert.equal(server.capabilities.includes('session.send.remote_ref'), true)

  const res = await server.methods['commands.list']({ session_id: 'ses_1' })
  assert.deepEqual(res, {
    entries: [
      { id: 'command:compact', triggerName: 'compact', description: 'Compact session history', kind: 'command', instant: false },
      { id: 'skill:sk_1', triggerName: 'review', description: 'Review current diff', kind: 'skill', instant: false },
    ],
  })
  assert.deepEqual(await server.methods['commands.list']({}), res)
  await assert.rejects(
    server.methods['commands.list']({ session_id: 'ses_missing' }),
    { code: ERROR.NOT_FOUND },
  )
  await server.close()
})

test('session.send forwards staged_file as inline data URI and remote_ref as file URI or @dir/', async t => {
  const { mkdtemp, rm, writeFile } = await import('node:fs/promises')
  const { tmpdir } = await import('node:os')
  const { join } = await import('node:path')
  const { pathToFileURL } = await import('node:url')

  const dir = await mkdtemp(join(tmpdir(), 'oc-send-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  const staged = join(dir, 'notes.txt')
  await writeFile(staged, 'hello-bytes')

  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [])

  await server.methods['session.send']({
    session_id: 'ses_1',
    content: 'inspect',
    attachments: [
      { type: 'image', mediaType: 'image/png', name: 'shot.png', data: Buffer.from('png').toString('base64') },
      { type: 'staged_file', path: staged, mediaType: 'text/plain', name: 'notes.txt' },
      { type: 'staged_file', path: staged, mediaType: '', name: '' },
      { type: 'remote_ref', path: '/host/src/main.rs', kind: 'file' },
      { type: 'remote_ref', path: '/host/docs', kind: 'directory' },
      { type: 'remote_ref', path: '/host/my docs', kind: 'directory' },
    ],
  })
  const call = fake.state.promptCalls.at(-1)
  assert.equal(call.text, 'inspect\n@/host/docs/\n@"/host/my docs/"')
  assert.deepEqual(call.files, [
    {
      uri: `data:image/png;base64,${Buffer.from('png').toString('base64')}`,
      source: { type: 'inline' },
      name: 'shot.png',
    },
    {
      uri: `data:text/plain;base64,${Buffer.from('hello-bytes').toString('base64')}`,
      source: { type: 'inline' },
      name: 'notes.txt',
    },
    {
      uri: `data:application/octet-stream;base64,${Buffer.from('hello-bytes').toString('base64')}`,
      source: { type: 'inline' },
      name: 'notes.txt',
    },
    {
      uri: pathToFileURL('/host/src/main.rs').href,
      source: { type: 'uri', uri: pathToFileURL('/host/src/main.rs').href },
      name: 'main.rs',
    },
  ])

  for (const bad of [
    { type: 'staged_file', path: 'relative.txt', mediaType: 'text/plain', name: 'relative.txt' },
    { type: 'staged_file', path: dir, mediaType: 'text/plain', name: 'dir' },
    { type: 'remote_ref', path: 'relative/path', kind: 'file' },
    { type: 'remote_ref', path: '/host/a"b', kind: 'file' },
    { type: 'remote_ref', path: '/host/x', kind: 'socket' },
  ]) {
    await assert.rejects(
      server.methods['session.send']({ session_id: 'ses_1', content: [bad] }),
      { code: ERROR.INVALID_PARAMS },
    )
  }
  await server.close()
})

test('session.watch fails closed without leaking when the client disconnects while sessionContext is pending', async () => {
  const { fake, server } = await createHarness()
  addSession(fake, 'ses_1', [])

  let enteredContext
  let releaseContext
  const contextEntered = new Promise(resolve => { enteredContext = resolve })
  const contextGate = new Promise(resolve => { releaseContext = resolve })
  const origContext = fake.ctx.session.context
  fake.ctx.session.context = async params => {
    enteredContext()
    await contextGate
    return origContext.call(fake.ctx.session, params)
  }

  const abort = new AbortController()
  const transport = {
    ...createTransportClient(),
    signal: abort.signal,
    cleanups: new Set(),
  }

  const watching = server.methods['session.watch']({ session_id: 'ses_1' }, transport)
  await contextEntered
  // Simulate transport disconnect while sessionContext is still pending.
  abort.abort()
  for (const cleanup of [...transport.cleanups]) cleanup()
  transport.cleanups.clear()
  releaseContext()

  await assert.rejects(watching, { code: ERROR.UNAVAILABLE })
  assert.equal(transport.cleanups.size, 0, 'no watch cleanup leaked onto disconnected client')
  assert.equal(transport.notifications.length, 0, 'disconnected client receives no opening frames')
  // Subsequent session events must not reach the disconnected client either.
  await server.handleEvent({ type: 'session.execution.started', data: { sessionID: 'ses_1' } })
  assert.equal(transport.notifications.length, 0, 'disconnected watch is not retained in bySession')
  await server.close()
})
