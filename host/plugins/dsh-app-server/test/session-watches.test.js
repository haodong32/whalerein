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

const settle = () => new Promise(resolve => setTimeout(resolve, 10))

test('a large opening snapshot keeps only the watch position', async () => {
  const c = client()
  const watches = createSessionWatches(controller({
    type: 'snapshot',
    cursor: 42,
    hasMore: true,
    records: [{ event: { seq: 42, type: 'assistant/message', data: 'x'.repeat(64 * 1024) } }],
  }))
  await watches.watch({ session_id: 'session-1' }, c)
  await settle()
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
  await settle()
  const opening = c.frames.find(frame => frame.payload?.event?.type === 'snapshot')
  assert.ok(opening)
  assert.deepEqual(opening.payload.event.records, [])
  assert.equal(opening.payload.event.hasMore, true)
})
