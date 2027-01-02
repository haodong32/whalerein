import assert from 'node:assert/strict'
import { test } from 'node:test'

import { createLive } from '../src/live.js'

test('streams text and reasoning deltas, reconciles ended text, and emits turn boundaries', () => {
  const live = createLive()
  assert.equal(live.isRunning('s1'), false)

  const started = live.start('s1')
  assert.equal(started.started, true)
  assert.deepEqual(started.frames, [{ method: 'run_phase', params: { session_id: 's1', running: true } }])
  assert.equal(live.start('s1').started, false)

  const d1 = live.delta('s1', { messageID: 'm1', blockID: 'reasoning:0', kind: 'reasoning', text: 'think ' })
  assert.equal(d1.frames[0].method, 'live.started')
  assert.equal(d1.frames[1].method, 'live.delta')
  assert.equal(d1.frames[1].params.kind, 'reasoning')

  const d2 = live.delta('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'hel' })
  assert.equal(d2.frames.length, 1)
  assert.equal(d2.frames[0].params.text, 'hel')

  // Reconcile prefix match emits only the missing tail.
  const r1 = live.reconcile('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'hello' })
  assert.deepEqual(r1.frames, [{
    method: 'live.delta',
    params: { session_id: 's1', attempt: 'm1', block_id: 'text:0', kind: 'text', text: 'lo' },
  }])

  // Divergent final text emits live.reset.
  const r2 = live.reconcile('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'rewritten' })
  assert.deepEqual(r2.frames, [{
    method: 'live.reset',
    params: { session_id: 's1', attempt: 'm1', block_id: 'text:0', kind: 'text', text: 'rewritten' },
  }])

  // Replay emits live.started + current accumulated blocks.
  const replayed = live.replay('s1')
  assert.equal(replayed[0].method, 'live.started')
  assert.equal(replayed.length, 3)

  const ended = live.end('s1', { committed: true, committedSeq: 2 })
  assert.equal(ended.ended, true)
  assert.deepEqual(ended.frames, [
    { method: 'live.ended', params: { session_id: 's1', committed: true, attempt: 'm1', committed_seq: 2 } },
    { method: 'run_phase', params: { session_id: 's1', running: false } },
  ])
  assert.equal(live.end('s1').ended, false)
  assert.deepEqual(live.replay('s1'), [])
})

test('handles implicit turn start on delta, fresh reconcile block, ignore invalid frames, forget/clear', () => {
  const live = createLive()
  assert.deepEqual(live.delta('s1', { messageID: 'm1', blockID: 'text:0', kind: 'invalid', text: 'x' }).frames, [])
  assert.deepEqual(live.delta('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: '' }).frames, [])
  assert.deepEqual(live.reconcile('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'hi' }).frames, [])

  const started = live.delta('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'a' })
  assert.equal(started.started, true)
  assert.equal(started.frames[0].method, 'run_phase')
  assert.equal(live.attemptOf('s1'), 'm1')

  const fresh = live.reconcile('s1', { messageID: 'm1', blockID: 'text:1', kind: 'text', text: 'b' })
  assert.equal(fresh.frames[0].method, 'live.delta')
  assert.equal(fresh.frames[0].params.text, 'b')

  live.forget('s1')
  assert.equal(live.isRunning('s1'), false)
  live.start('s2')
  live.clear()
  assert.equal(live.isRunning('s2'), false)
})


test('end synthesizes a non-empty stable attempt when the turn never produced an assistant attempt', () => {
  const live = createLive()

  // Immediate stop / early failure: execution started, then ended before any
  // assistant delta or step assigned an attempt id.
  assert.equal(live.start('s1').started, true)
  const ended = live.end('s1', { committed: false })
  assert.equal(ended.ended, true)
  assert.equal(ended.frames.length, 2)
  const endedFrame = ended.frames[0]
  assert.equal(endedFrame.method, 'live.ended')
  assert.equal(endedFrame.params.session_id, 's1')
  assert.equal(endedFrame.params.committed, false)
  assert.equal(
    typeof endedFrame.params.attempt,
    'string',
    'live.ended must always name a non-empty attempt',
  )
  assert.ok(endedFrame.params.attempt.length > 0)
  assert.deepEqual(ended.frames[1], {
    method: 'run_phase',
    params: { session_id: 's1', running: false },
  })
  // Nothing is left replayable after a clean end.
  assert.deepEqual(live.replay('s1'), [])

  // A second early-ended turn gets its own stable attempt id, distinct from
  // the previous turn's synthesized id.
  assert.equal(live.start('s1').started, true)
  const second = live.end('s1', { committed: false })
  assert.equal(typeof second.frames[0].params.attempt, 'string')
  assert.ok(second.frames[0].params.attempt.length > 0)
  assert.notEqual(second.frames[0].params.attempt, endedFrame.params.attempt)

  // Normal attempt flow is unchanged: the assistant attempt id is reported.
  assert.equal(live.start('s1').started, true)
  const delta = live.delta('s1', { messageID: 'm1', blockID: 'text:0', kind: 'text', text: 'hi' })
  assert.equal(delta.frames[1].params.attempt, 'm1')
  const normal = live.end('s1', { committed: true })
  assert.equal(normal.frames[0].params.attempt, 'm1')
  assert.equal(normal.frames[0].params.committed, true)
})
