import assert from 'node:assert/strict'
import test from 'node:test'

import { createSessionWatches } from '../src/session-watches.js'

function client() {
  return {
    cleanups: new Set(),
    signal: new AbortController().signal,
    frames: [],
    notify(topic, payload) {
      this.frames.push({ topic, payload })
    },
  }
}

function controller(snapshot) {
  return {
    follow() {
      let opened = false
      return {
        [Symbol.asyncIterator]() {
          return {
            async next() {
              if (opened) return { done: true, value: undefined }
              opened = true
              return { done: false, value: snapshot }
            },
            async return() { return { done: true, value: undefined } },
          }
        },
      }
    },
  }
}

async function waitForFrame(frames, predicate, timeoutMs = 1000) {
  const deadline = Date.now() + timeoutMs
  while (!frames.some(predicate)) {
    if (Date.now() >= deadline) break
    await new Promise(resolve => setTimeout(resolve, 1))
  }
}

test('a large opening snapshot keeps only the watch position', async () => {
  const c = client()
  const watches = createSessionWatches(controller({
    type: 'snapshot',
    cursor: 42,
    hasMore: true,
    records: [{ event: { seq: 42, type: 'assistant/message', data: 'x'.repeat(64 * 1024) } }],
  }))
  await watches.watch({ session_id: 'session-1' }, c)
  await waitForFrame(c.frames, frame => frame.payload?.event?.type === 'snapshot')
  const opening = c.frames.find(frame => frame.payload?.event?.type === 'snapshot')
  assert.ok(opening)
  assert.equal(opening.payload.event.cursor, 42)
  assert.deepEqual(opening.payload.event.records, [])
  assert.equal(opening.payload.event.hasMore, true)
})

test('a small opening snapshot is metadata only too', async () => {
  const c = client()
  const watches = createSessionWatches(controller({
    type: 'snapshot',
    cursor: 7,
    hasMore: false,
    records: [{ event: { seq: 7, type: 'assistant/message' } }],
  }))
  await watches.watch({ session_id: 'session-1' }, c)
  await waitForFrame(c.frames, frame => frame.payload?.event?.type === 'snapshot')
  const opening = c.frames.find(frame => frame.payload?.event?.type === 'snapshot')
  assert.ok(opening)
  assert.deepEqual(opening.payload.event.records, [])
  assert.equal(opening.payload.event.hasMore, true)
})

test('notifyQuestionsChanged notifies only watches with questions interest', async () => {
  const withQuestions = client()
  const withoutQuestions = client()
  const watches = createSessionWatches({
    follow(_params, signal) {
      let opened = false
      return {
        [Symbol.asyncIterator]() {
          return {
            async next() {
              if (!opened) {
                opened = true
                return { done: false, value: { type: 'snapshot', cursor: 1, hasMore: false, records: [] } }
              }
              return await new Promise(resolve => {
                signal.addEventListener('abort', () => resolve({ done: true, value: undefined }), { once: true })
              })
            },
            async return() { return { done: true, value: undefined } },
          }
        },
      }
    },
  })
  const { watch_id } = await watches.watch({ session_id: 'session-q', interests: { questions: true } }, withQuestions)
  await watches.watch({ session_id: 'session-q', interests: { questions: false } }, withoutQuestions)
  watches.notifyQuestionsChanged('session-q')
  watches.notifyQuestionsChanged('other-session')
  const notices = withQuestions.frames.filter(frame => frame.topic === 'question.changed')
  assert.deepEqual(notices, [{ topic: 'question.changed', payload: { watch_id, session_id: 'session-q' } }])
  assert.equal(withoutQuestions.frames.filter(frame => frame.topic === 'question.changed').length, 0)
  watches.unwatch({ watch_id }, withQuestions)
  watches.notifyQuestionsChanged('session-q')
  assert.equal(withQuestions.frames.filter(frame => frame.topic === 'question.changed').length, 1)
})
