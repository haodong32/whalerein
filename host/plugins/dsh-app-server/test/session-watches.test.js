import assert from 'node:assert/strict'
import test from 'node:test'

import { createSessionWatches } from '../src/session-watches.js'

const RFC_NOTIFICATIONS = new Set([
  'history.batch', 'history.reset', 'live.started', 'live.delta', 'live.reset', 'live.ended',
  'run_phase', 'session.gap', 'session.activity', 'questions.changed',
])

function client() {
  return {
    cleanups: new Set(),
    signal: new AbortController().signal,
    frames: [],
    notify(topic, payload, onWrite) {
      this.frames.push({ topic, payload, onWrite })
    },
  }
}

function follow(frames, { hold = true, onReturn = () => {} } = {}) {
  return (_request, signal) => {
    let index = 0
    return {
      [Symbol.asyncIterator]() { return this },
      async next() {
        if (index < frames.length) return { done: false, value: frames[index++] }
        if (!hold) return { done: true, value: undefined }
        return await new Promise(resolve => {
          signal.addEventListener('abort', () => resolve({ done: true, value: undefined }), { once: true })
        })
      },
      async return() {
        onReturn()
        return { done: true, value: undefined }
      },
    }
  }
}

async function waitFor(frames, predicate, timeoutMs = 1_000) {
  const deadline = Date.now() + timeoutMs
  while (!frames.some(predicate)) {
    if (Date.now() >= deadline) break
    await new Promise(resolve => setTimeout(resolve, 1))
  }
}

test('the opening snapshot keeps only the watch position and never carries records', async t => {
  const c = client()
  const watches = createSessionWatches({
    follow: follow([
      {
        type: 'snapshot',
        cursor: 42,
        hasMore: true,
        records: [{ event: { seq: 42, type: 'assistant/message', data: 'x'.repeat(64 * 1024) } }],
      },
    ]),
  })
  const reply = await watches.watch({ session_id: 'session-1' }, c)
  assert.equal(reply.baseline_seq, 42)
  assert.equal(typeof reply.watch_id, 'string')
  assert.equal(typeof reply.live_epoch, 'string')
  await waitFor(c.frames, frame => frame.topic === 'history.batch')
  const opening = c.frames.find(frame => frame.topic === 'history.batch')
  assert.deepEqual(opening.payload.messages, [])
  assert.equal(opening.payload.cursor, 'seq:42')
  assert.equal(opening.payload.watch_id, reply.watch_id)
  assert.equal(opening.payload.session_id, 'session-1')
  watches.unwatch({ watch_id: reply.watch_id }, c)
  assert.equal(c.cleanups.size, 0)
})

test('notifyQuestionsChanged reaches only watches with questions interest and waits for the snapshot', async t => {
  const withQuestions = client()
  const withoutQuestions = client()
  const gate = Promise.withResolvers()
  const snapshot = { type: 'snapshot', cursor: 3, hasMore: false, records: [] }
  const watches = createSessionWatches({
    follow(_request, signal) {
      let opened = false
      const iterator = {
        [Symbol.asyncIterator]() { return this },
        async next() {
          if (!opened) {
            opened = true
            return { done: false, value: await gate.promise }
          }
          return await new Promise(resolve => {
            signal.addEventListener('abort', () => resolve({ done: true, value: undefined }), { once: true })
          })
        },
        async return() { return { done: true, value: undefined } },
      }
      return iterator
    },
  })
  const pending = watches.watch({ session_id: 'session-q', interests: { questions: true } }, withQuestions)
  watches.watch({ session_id: 'session-q', interests: { questions: false } }, withoutQuestions)
  watches.notifyQuestionsChanged('session-q')
  assert.equal(withQuestions.frames.filter(frame => frame.topic === 'questions.changed').length, 0)
  gate.resolve(snapshot)
  const reply = await pending
  await waitFor(withQuestions.frames, frame => frame.topic === 'questions.changed')
  const snapshotIndex = withQuestions.frames.findIndex(frame => frame.topic === 'history.batch')
  const changedIndex = withQuestions.frames.findIndex(frame => frame.topic === 'questions.changed')
  assert.ok(snapshotIndex >= 0 && changedIndex > snapshotIndex, JSON.stringify(withQuestions.frames))
  assert.equal(withQuestions.frames[changedIndex].payload.watch_id, reply.watch_id)
  watches.notifyQuestionsChanged('session-q')
  assert.equal(withQuestions.frames.filter(frame => frame.topic === 'questions.changed').length, 2)
  assert.equal(withoutQuestions.frames.filter(frame => frame.topic === 'questions.changed').length, 0)
  watches.notifyQuestionsChanged('other-session')
  assert.equal(withQuestions.frames.filter(frame => frame.topic === 'questions.changed').length, 2)
  watches.unwatch({ watch_id: reply.watch_id }, withQuestions)
})

test('native events never cross the socket: only RFC v1 notifications are published', async t => {
  const c = client()
  const watches = createSessionWatches({
    follow: follow([
      { type: 'snapshot', cursor: 1, records: [] },
      {
        type: 'event',
        event: {
          type: 'user/message', seq: 2, time: 5,
          data: { id: 'u1', source: { kind: 'user', rpcId: 'rpc-1' }, content: [{ type: 'text', text: 'hi' }] },
        },
      },
      { type: 'assistant-stream', frame: { type: 'chunk', attemptId: 'a', revision: 1, index: 0, chunk: { type: 'text-delta', index: 0, text: 'x' } } },
    ]),
  })
  const reply = await watches.watch({ session_id: 'session-1' }, c)
  await waitFor(c.frames, frame => frame.topic === 'live.delta')
  for (const frame of c.frames) {
    assert.ok(RFC_NOTIFICATIONS.has(frame.topic), frame.topic)
    assert.equal(Object.hasOwn(frame.payload, 'event'), false)
    assert.equal(Object.hasOwn(frame.payload, 'seq'), false)
    assert.equal(frame.payload.watch_id, reply.watch_id)
    assert.equal(frame.payload.session_id, 'session-1')
  }
  const batch = c.frames.find(frame => frame.topic === 'history.batch' && frame.payload.messages.length > 0)
  assert.equal(batch.payload.messages[0].message_id, 'rpc-1')
  watches.unwatch({ watch_id: reply.watch_id }, c)
})

test('resume below the delivered cursor signals a gap instead of dropping the snapshot', async () => {
  for (const fromSeq of [7, 8]) {
    const c = client()
    const watches = createSessionWatches({
      follow: follow([{ type: 'snapshot', cursor: 9, records: [] }]),
    })
    const reply = await watches.watch({ session_id: 'session-1', from_seq: fromSeq }, c)
    await waitFor(c.frames, frame => frame.topic === 'session.gap')
    const gap = c.frames.find(frame => frame.topic === 'session.gap')
    assert.equal(gap.payload.reason, 'resume_unavailable')
    assert.equal(gap.payload.latest_seq, 9)
    assert.ok(c.frames.some(frame => frame.topic === 'history.batch'))
    watches.unwatch({ watch_id: reply.watch_id }, c)
  }
})

test('unwatch releases the native iterator and disconnect cleanup removes the watch', async t => {
  let returned = 0
  const c = client()
  const watches = createSessionWatches({
    follow: follow([{ type: 'snapshot', cursor: 1, records: [] }], { onReturn: () => { returned += 1 } }),
  })
  const first = await watches.watch({ session_id: 'session-1' }, c)
  assert.equal(c.cleanups.size, 1)
  watches.unwatch({ watch_id: 'unknown' }, c)
  assert.equal(c.cleanups.size, 1)
  watches.unwatch({ watch_id: first.watch_id }, c)
  assert.equal(c.cleanups.size, 0)
  await waitFor({ some: () => returned > 0 }, () => returned > 0)
  const second = await watches.watch({ session_id: 'session-1' }, c)
  assert.equal(c.cleanups.size, 1)
  // Simulate the transport closing the connection: every cleanup runs.
  for (const cleanup of [...c.cleanups]) cleanup()
  assert.equal(c.cleanups.size, 0)
  void second
})

test('a missing native opening fails the watch and releases the client cleanup', async t => {
  const c = client()
  const watches = createSessionWatches({
    follow: follow([{ type: 'event', event: { type: 'turn/start', seq: 1, data: {} } }], { hold: false }),
  })
  await assert.rejects(watches.watch({ session_id: 'session-1' }, c), { code: -32012 })
  assert.equal(c.cleanups.size, 0)
})

test('the settlement hold flushes on its own deadline and unknown frames are ignored', async () => {
  const c = client()
  const watches = createSessionWatches({
    follow: follow([
      { type: 'snapshot', cursor: 0, records: [] },
      { type: 'assistant-stream', frame: {
        type: 'chunk', attemptId: 'attempt', revision: 1, index: 0,
        chunk: { type: 'text-delta', index: 0, text: 'held' },
      } },
      { type: 'event', event: {
        type: 'assistant/message', seq: 1, time: 10,
        data: { message: { id: 'a1', content: [{ type: 'text', text: 'held' }] } },
      } },
      { type: 'unknown-native-frame' },
    ]),
  })
  const reply = await watches.watch({ session_id: 'session-1' }, c)
  // No committed stream end arrives, so the bridge's 70 ms timer must flush the
  // held durable message without an attempt annotation.
  await waitFor(c.frames, frame => frame.topic === 'history.batch' && frame.payload.messages.length > 0, 1_000)
  const batch = c.frames.find(frame => frame.topic === 'history.batch' && frame.payload.messages.length > 0)
  assert.equal(batch.payload.messages[0].message_id, 'a1')
  assert.equal(batch.payload.messages[0].origin_attempt, undefined)
  assert.ok(c.frames.every(frame => RFC_NOTIFICATIONS.has(frame.topic)))
  watches.unwatch({ watch_id: reply.watch_id }, c)
})
