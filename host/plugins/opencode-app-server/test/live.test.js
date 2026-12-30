import assert from 'node:assert/strict'
import { test } from 'node:test'

import { createLive } from '../src/live.js'

function methods(frames) {
  return frames.map(frame => frame.method)
}

test('starts a turn on busy/retry and is idempotent for repeats', () => {
  const live = createLive()
  assert.equal(live.isRunning('s1'), false)
  const busy = live.status('s1', 'busy')
  assert.equal(busy.started, true)
  assert.deepEqual(methods(busy.frames), ['run_phase'])
  assert.deepEqual(busy.frames[0].params, { session_id: 's1', running: true })
  assert.equal(live.isRunning('s1'), true)
  assert.deepEqual(live.status('s1', 'busy'), { frames: [], started: false })
  assert.deepEqual(live.status('s1', 'retry'), { frames: [], started: false })
  assert.deepEqual(live.status('s1', 'idle'), { frames: [], started: false })
})

test('accumulates deltas and emits live.started once per attempt', () => {
  const live = createLive()
  const first = live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'Hel' })
  assert.equal(first.started, true)
  assert.deepEqual(methods(first.frames), ['run_phase', 'live.started', 'live.delta'])
  assert.deepEqual(first.frames[1].params, { session_id: 's1', attempt: 'a1', turn: 1, step: 1 })
  assert.deepEqual(first.frames[2].params, {
    session_id: 's1', attempt: 'a1', block_id: 'p1', kind: 'text', text: 'Hel',
  })
  const second = live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'lo' })
  assert.equal(second.started, false)
  assert.deepEqual(methods(second.frames), ['live.delta'])
  const otherBlock = live.delta('s1', { messageID: 'a1', partID: 'p2', text: 'world' })
  assert.deepEqual(methods(otherBlock.frames), ['live.delta'])
  assert.equal(otherBlock.frames[0].params.block_id, 'p2')
  assert.equal(live.attemptOf('s1'), 'a1')
})

test('ignores deltas without identifiers and bounds block count', () => {
  const live = createLive()
  assert.deepEqual(live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'x' }).frames.length, 3)
  const noMessage = live.delta('s1', { partID: 'p1', text: 'x' })
  assert.deepEqual(noMessage, { frames: [], started: false })
  const noPart = live.delta('s1', { messageID: 'a1', text: 'x' })
  assert.deepEqual(noPart, { frames: [], started: false })
  for (let index = 0; index < 300; index += 1) {
    live.delta('s1', { messageID: 'a1', partID: `b${index}`, text: 'x' })
  }
  const overflow = live.delta('s1', { messageID: 'a1', partID: 'blocked', text: 'x' })
  assert.equal(overflow.frames.some(frame => frame.method === 'live.delta' && frame.params.block_id === 'blocked'), false)
})

test('reconciles part updates: prefix dedupe, remainder append and divergence reset', () => {
  const live = createLive()
  live.status('s1', 'busy')
  const initial = live.part('s1', { id: 'p1', messageID: 'a1', type: 'text', text: 'Hello' })
  assert.deepEqual(methods(initial.frames), ['live.started', 'live.delta'])
  assert.equal(initial.frames[1].params.text, 'Hello')

  const same = live.part('s1', { id: 'p1', messageID: 'a1', type: 'text', text: 'Hello' })
  assert.deepEqual(same.frames, [])
  const longer = live.part('s1', { id: 'p1', messageID: 'a1', type: 'text', text: 'Hello world' })
  assert.deepEqual(longer.frames, [{
    method: 'live.delta',
    params: { session_id: 's1', attempt: 'a1', block_id: 'p1', kind: 'text', text: ' world' },
  }])
  const diverged = live.part('s1', { id: 'p1', messageID: 'a1', type: 'text', text: 'Totally different' })
  assert.deepEqual(diverged.frames, [{
    method: 'live.reset',
    params: { session_id: 's1', attempt: 'a1', block_id: 'p1', kind: 'text', text: 'Totally different' },
  }])
  const empty = live.part('s1', { id: 'p2', messageID: 'a1', type: 'text', text: '' })
  assert.deepEqual(empty.frames, [])
  const afterEmpty = live.part('s1', { id: 'p2', messageID: 'a1', type: 'text', text: 'later' })
  assert.equal(afterEmpty.frames[0].method, 'live.delta')
})

test('learns the part kind for reasoning deltas and ignores non-live parts', () => {
  const live = createLive()
  live.status('s1', 'busy')
  live.part('s1', { id: 'r1', messageID: 'a1', type: 'reasoning', text: '' })
  const reasoning = live.delta('s1', { messageID: 'a1', partID: 'r1', text: 'why' })
  const deltaFrame = reasoning.frames.find(frame => frame.method === 'live.delta')
  assert.equal(deltaFrame.params.kind, 'reasoning')
  assert.deepEqual(live.part('s1', { id: 'x', messageID: 'a1', type: 'tool' }).frames, [])
  assert.deepEqual(live.part('s1', { id: '', messageID: 'a1', type: 'text', text: 'x' }).frames, [])
  assert.deepEqual(live.part('s1', null).frames, [])
})

test('ignores part updates before the turn is running and handles a new attempt', () => {
  const live = createLive()
  assert.deepEqual(live.part('s1', { id: 'p1', messageID: 'a1', type: 'text', text: 'x' }).frames, [])
  live.status('s1', 'busy')
  assert.deepEqual(methods(live.part('s1', { id: 'p2', messageID: 'a1', type: 'text', text: '' }).frames), ['live.started'])
  const delta = live.delta('s1', { messageID: 'a1', partID: 'p2', text: 'x' })
  assert.deepEqual(methods(delta.frames), ['live.delta'])
  const secondAttempt = live.delta('s1', { messageID: 'a2', partID: 'p3', text: 'y' })
  assert.equal(secondAttempt.frames[0].method, 'live.started')
  assert.equal(secondAttempt.frames[0].params.attempt, 'a2')
  // A part update for a new attempt resets the attempt but not the turn.
  const newAttemptPart = live.part('s1', { id: 'p4', messageID: 'a3', type: 'text', text: 'z' })
  assert.equal(newAttemptPart.frames[0].params.attempt, 'a3')
})

test('replays the in-flight attempt for a new watch', () => {
  const live = createLive()
  assert.deepEqual(live.replay('s1'), [])
  live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'Hello ' })
  live.delta('s1', { messageID: 'a1', partID: 'p2', text: 'world' })
  live.part('s1', { id: 'p3', messageID: 'a1', type: 'reasoning', text: 'empty' })
  const replay = live.replay('s1')
  assert.deepEqual(methods(replay), ['live.started', 'live.delta', 'live.delta', 'live.delta'])
  assert.deepEqual(replay.filter(frame => frame.method === 'live.delta').map(frame => frame.params.text), ['Hello ', 'world', 'empty'])
  assert.deepEqual(live.replay('unknown'), [])
})

test('ends a turn with live.ended immediately before run_phase and is idempotent', () => {
  const live = createLive()
  live.status('s1', 'busy')
  live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'hi' })
  const ended = live.end('s1', { committed: true, committedSeq: 7 })
  assert.equal(ended.ended, true)
  assert.deepEqual(methods(ended.frames), ['live.ended', 'run_phase'])
  assert.deepEqual(ended.frames[0].params, {
    session_id: 's1', committed: true, attempt: 'a1', committed_seq: 7,
  })
  assert.deepEqual(ended.frames[1].params, { session_id: 's1', running: false })
  assert.equal(live.isRunning('s1'), false)
  assert.deepEqual(live.end('s1', { committed: true }), { frames: [], ended: false })
})

test('falls back to the supplied attempt and omits unknown committed details', () => {
  const live = createLive()
  live.status('s1', 'busy')
  const ended = live.end('s1', { attempt: 'a9', committed: false })
  assert.equal(ended.frames[0].params.attempt, 'a9')
  assert.equal(ended.frames[0].params.committed, false)
  assert.equal(Object.hasOwn(ended.frames[0].params, 'committed_seq'), false)
  const bare = createLive()
  bare.status('s1', 'busy')
  const noAttempt = bare.end('s1', {})
  assert.equal(Object.hasOwn(noAttempt.frames[0].params, 'attempt'), false)
  assert.equal(noAttempt.frames[0].params.committed, false)
})

test('starts a turn implicitly from a delta and forgets/clears state', () => {
  const live = createLive()
  const started = live.delta('s1', { messageID: 'a1', partID: 'p1', text: 'x' })
  assert.equal(started.started, true)
  live.forget('s1')
  assert.equal(live.isRunning('s1'), false)
  assert.equal(live.attemptOf('s1'), undefined)
  live.status('s1', 'busy')
  live.clear()
  assert.equal(live.isRunning('s1'), false)
})
