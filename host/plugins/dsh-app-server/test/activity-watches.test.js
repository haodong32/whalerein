import assert from 'node:assert/strict'
import test from 'node:test'

import { createActivityWatches } from '../src/activity-watches.js'
import { ERROR } from '../src/constants.js'

function createEventContext() {
  const listeners = new Set()
  return {
    listeners,
    on(event, listener) {
      assert.equal(event, 'session/event')
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
    emit(session, event) {
      for (const listener of listeners) listener(session, event)
    },
  }
}

function client() {
  const abort = new AbortController()
  return {
    abort,
    cleanups: new Set(),
    signal: abort.signal,
    frames: [],
    notify(topic, payload) {
      this.frames.push({ topic, payload })
    },
  }
}

test('session.watch_activity streams turn boundaries and question changes for top-level sessions', () => {
  const ctx = createEventContext()
  const activity = createActivityWatches(ctx)
  const c = client()

  // Events before any client subscribes are ignored cleanly.
  ctx.emit({ id: 'session-1' }, { type: 'turn/start' })
  activity.notifyQuestionsChanged('session-1')
  assert.equal(c.frames.length, 0)

  const { watch_id } = activity.watch({}, c)
  assert.equal(typeof watch_id, 'string')
  assert.equal(c.cleanups.size, 1)

  ctx.emit({ id: 'session-1', header: { origin: 'ordinary' } }, { type: 'turn/start' })
  ctx.emit({ id: 'session-1' }, { type: 'assistant/message' })
  ctx.emit({ id: 'session-1' }, { type: 'turn/end', data: { reason: { kind: 'completed' } } })
  ctx.emit({ id: 'session-2' }, { type: 'turn/end', data: { reason: { kind: 'max-tokens' } } })
  ctx.emit({ id: 'session-3' }, { type: 'turn/end', data: { reason: { kind: 'error' } } })
  ctx.emit({ id: 'session-4' }, { type: 'session/interrupted' })
  ctx.emit({ id: 'sub-1', header: { origin: 'subagent' } }, { type: 'turn/start' })
  ctx.emit({ id: 'side-1', header: { origin: 'side' } }, { type: 'turn/start' })
  activity.notifyQuestionsChanged('session-1')

  assert.deepEqual(c.frames, [
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-1', kind: 'turn_started' } },
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-1', kind: 'turn_ended', committed: true } },
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-2', kind: 'turn_ended', committed: true } },
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-3', kind: 'turn_ended', committed: false } },
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-4', kind: 'turn_ended', committed: false } },
    { topic: 'session.activity', payload: { watch_id, session_id: 'session-1', kind: 'questions_changed' } },
  ])

  const other = client()
  activity.unwatch({ watch_id }, other)
  assert.equal(c.cleanups.size, 1)

  assert.deepEqual(activity.unwatch({ watch_id }, c), { ok: true })
  assert.equal(c.cleanups.size, 0)
  ctx.emit({ id: 'session-1' }, { type: 'turn/start' })
  assert.equal(c.frames.length, 6)

  activity.close()
  assert.equal(ctx.listeners.size, 0)
})

test('session.watch_activity enforces per-client limit, skips aborted clients, and cleans up on close', () => {
  const ctx = createEventContext()
  const activity = createActivityWatches(ctx)
  const c1 = client()
  const c2 = client()

  for (let i = 0; i < 4; i += 1) activity.watch({}, c1)
  assert.throws(() => activity.watch({}, c1), error => error.code === ERROR.LIMIT_EXCEEDED)

  const { watch_id: w2 } = activity.watch({}, c2)
  c1.abort.abort()
  ctx.emit({ id: 'session-9' }, { type: 'turn/start' })
  assert.equal(c1.frames.length, 0)
  assert.deepEqual(c2.frames, [
    { topic: 'session.activity', payload: { watch_id: w2, session_id: 'session-9', kind: 'turn_started' } },
  ])

  activity.close()
  assert.equal(c1.cleanups.size, 0)
  assert.equal(c2.cleanups.size, 0)
  assert.equal(ctx.listeners.size, 0)
})
