import assert from 'node:assert/strict'
import test from 'node:test'

import { replyEvidence } from '../src/projector.js'
import { createSessions } from '../src/sessions.js'

function peer() {
  const close = new AbortController()
  return { signal: close.signal, close, cleanups: new Set(), notify() {} }
}

function native(seq, type, data) {
  return { type: 'event', event: { type, seq, time: 1_000 + seq, data } }
}

const userEvent = (seq, rpcId, text) => native(seq, 'user/message', {
  id: `native-${rpcId}`,
  source: { kind: 'user', rpcId },
  content: [{ type: 'text', text }],
})

const queuedItem = {
  id: 'msg-queued',
  placement: 'queued',
  rpcId: 'sub-queued',
  content: [{ type: 'text', text: 'also check X' }],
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

function setup({ hasPendingApproval } = {}) {
  const sessionId = 'session-test'
  let state = { cursor: 9, active: true, running: true, queue: [], pendingInput: [] }
  let records = []
  const controller = {
    state: async () => state,
    events: async request => pageReader(records)(request),
  }
  const services = hasPendingApproval ? { hasPendingApproval } : {}
  const api = createSessions({
    get: key => key === 'sessionController' ? controller : undefined,
  }, services)
  const call = (name, params = {}) => api.methods[name](
    { session_id: sessionId, ...params }, peer())
  return {
    api,
    call,
    reply: submitted => call('session.message_reply', { submitted_message_id: submitted }),
    setState: next => { state = next },
    setRecords: next => { records = next },
    state: () => state,
  }
}

function runningTurnRecords() {
  return [
    userEvent(0, 'rpc-1', 'run a long task'),
    native(1, 'turn/start', { turn: 1 }),
    native(2, 'assistant/message', { message: { id: 'a1', content: [{ type: 'text', text: 'working' }] } }),
    native(3, 'tool/call', { callId: 'call-1', name: 'bash', arguments: { command: 'sleep 100' } }),
    native(4, 'agent/inbox/spliced', {
      target: 'next-turn',
      start: 0,
      inserted: [{
        id: 'msg-queued',
        source: { kind: 'user', rpcId: 'sub-queued' },
        content: [{ type: 'text', text: 'also check X' }],
      }],
    }),
  ]
}

test('queued admitted prompt is pending while the running turn has not claimed it', async () => {
  const fixture = setup()
  fixture.setRecords(runningTurnRecords())
  fixture.setState({ running: true, active: true, queue: [queuedItem], pendingInput: [] })
  // The durable inbox splice + native queue carry the exact submission id even
  // though no durable `user/message` exists yet.
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })
  // First running submission and unobserved ids keep their prior semantics.
  assert.deepEqual(await fixture.reply('rpc-1'), { state: 'pending' })
  assert.deepEqual(await fixture.reply('never-submitted'), { state: 'uncertain' })
  // A queue snapshot is authoritative even if the running flag momentarily
  // flips: the admission is still uncommitted.
  fixture.setState({ running: false, active: true, queue: [queuedItem], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })
  fixture.api.close()
})

test('steering / next-step admission is pending and blocked queued input is input_required', async () => {
  const fixture = setup()
  const records = runningTurnRecords()
  records.push(native(5, 'agent/inbox/spliced', {
    target: 'next-step',
    start: 0,
    inserted: [{
      id: 'msg-steered',
      source: { kind: 'user', rpcId: 'sub-steered' },
      content: [{ type: 'text', text: 'change course' }],
    }],
  }))
  fixture.setRecords(records)
  fixture.setState({
    running: true,
    active: true,
    queue: [
      queuedItem,
      { id: 'msg-steered', placement: 'steering', rpcId: 'sub-steered', content: [] },
    ],
    pendingInput: [],
  })
  assert.deepEqual(await fixture.reply('sub-steered'), { state: 'pending' })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })
  // Native approval/question input keeps the queued submission blocked on
  // actionable input instead of being reported as plain pending.
  fixture.setState({
    running: true,
    active: true,
    queue: [queuedItem],
    pendingInput: ['approval'],
  })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'input_required', kinds: ['approval'] })
  fixture.setState({
    running: true,
    active: true,
    queue: [queuedItem],
    pendingInput: ['question', 'approval'],
  })
  assert.deepEqual(await fixture.reply('sub-queued'), {
    state: 'input_required', kinds: ['question', 'approval'],
  })
  fixture.api.close()
})

test('queued admission blocked on App-Server-brokered approval is input_required', async () => {
  const fixture = setup({ hasPendingApproval: sessionId => sessionId === 'session-test' })
  fixture.setRecords(runningTurnRecords())
  fixture.setState({ running: true, active: true, queue: [queuedItem], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), {
    state: 'input_required', kinds: ['approval'],
  })
  // Without the broker approval the same admission is plain pending.
  fixture.api.close()
})

test('queued submission commits only after the claimed prompt and terminal turn are durable', async () => {
  const fixture = setup()
  const records = runningTurnRecords()
  fixture.setRecords(records)
  fixture.setState({ running: true, active: true, queue: [queuedItem], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })

  // Removing the queue occurrence without a durable claim removes the exact
  // evidence: it is no longer known to be admitted or committed.
  fixture.setState({ running: false, active: true, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'uncertain' })

  // Claimed into the next turn: durable user/message carries the rpcId.
  records.push(userEvent(5, 'sub-queued', 'also check X'))
  records.push(native(6, 'turn/start', { turn: 2 }))
  fixture.setState({ running: true, active: true, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })

  // An observed claim in a stopped session is no longer pending.
  fixture.setState({ running: false, active: true, queue: [], pendingInput: [] })
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'uncertain' })
  fixture.setState({ running: true, active: true, queue: [], pendingInput: [] })

  records.push(native(7, 'assistant/message', { message: { id: 'a2', content: [{ type: 'text', text: 'done' }] } }))
  assert.deepEqual(await fixture.reply('sub-queued'), { state: 'pending' })
  records.push(native(8, 'turn/end', { turn: 2, reason: { kind: 'completed' } }))
  assert.deepEqual(await fixture.reply('sub-queued'), {
    state: 'committed',
    message_id: 'a2',
    source_locator: 'dsh:seq:7',
    projection_id: 'whalerein/dsh/v1',
  })
  fixture.api.close()
})

test('reply evidence requires exact queued or observed evidence for pending', () => {
  assert.deepEqual(replyEvidence([], 'sub', { running: true, pendingInput: [], queued: true }),
    { state: 'pending' })
  assert.deepEqual(replyEvidence([], 'sub', {
    running: true, pendingInput: ['approval'], queued: true,
  }), { state: 'input_required', kinds: ['approval'] })
  assert.deepEqual(replyEvidence([], 'sub', { running: false, queued: true }), { state: 'pending' })
  // No matching queue occurrence or observed submission: fail closed.
  assert.deepEqual(replyEvidence([], 'sub', { running: true, pendingInput: [], queued: false }),
    { state: 'uncertain' })
  assert.deepEqual(replyEvidence([], 'sub', { running: true, pendingInput: ['approval'] }),
    { state: 'uncertain' })
})
