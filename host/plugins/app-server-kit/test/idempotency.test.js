import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR, createRequestDedupe } from '../index.js'

function digestOf(value) {
  return JSON.stringify(value)
}

test('replays an identical request without executing it twice', async () => {
  const dedupe = createRequestDedupe()
  let calls = 0
  const execute = async () => ({ outcome: 'accepted', message_id: `m${++calls}` })
  const first = await dedupe.run('key-1', digestOf({ a: 1 }), execute)
  assert.deepEqual(first, { result: { outcome: 'accepted', message_id: 'm1' }, replayed: false })
  const replay = await dedupe.run('key-1', digestOf({ a: 1 }), execute)
  assert.deepEqual(replay, { result: { outcome: 'accepted', message_id: 'm1' }, replayed: true })
  assert.equal(calls, 1)
  dedupe.close()
})

test('rejects the same key with a different digest', async () => {
  const dedupe = createRequestDedupe()
  await dedupe.run('key-1', digestOf({ a: 1 }), async () => 'first')
  await assert.rejects(dedupe.run('key-1', digestOf({ a: 2 }), async () => 'second'), (error) => {
    assert.equal(error.code, ERROR.GUARD_MISMATCH)
    assert.deepEqual(error.data, { reason: 'client_request_id_reused' })
    return true
  })
  dedupe.close()
})

test('coalesces concurrent duplicates into one execution', async () => {
  const dedupe = createRequestDedupe()
  let calls = 0
  let release
  const gate = new Promise(resolve => { release = resolve })
  const execute = async () => {
    calls++
    await gate
    return { outcome: 'accepted', value: calls }
  }
  const first = dedupe.run('key-1', 'digest', execute)
  const second = dedupe.run('key-1', 'digest', execute)
  release()
  const [a, b] = await Promise.all([first, second])
  assert.equal(calls, 1)
  assert.deepEqual(a, { result: { outcome: 'accepted', value: 1 }, replayed: false })
  assert.deepEqual(b, { result: { outcome: 'accepted', value: 1 }, replayed: true })
  dedupe.close()
})

test('never caches thrown errors or rejected outcomes', async () => {
  const dedupe = createRequestDedupe({ cacheable: result => result.outcome === 'accepted' })
  let calls = 0
  await assert.rejects(dedupe.run('boom', 'digest', async () => {
    calls++
    throw new Error('fixture failure')
  }), /fixture failure/)
  await assert.rejects(dedupe.run('boom', 'digest', async () => {
    calls++
    throw new Error('fixture failure')
  }), /fixture failure/)
  assert.equal(calls, 2)
  assert.equal(dedupe.size(), 0)

  const unknown = await dedupe.run('uncertain', 'digest', async () => { calls++; return { outcome: 'unknown' } })
  assert.deepEqual(unknown, { result: { outcome: 'unknown' }, replayed: false })
  const retried = await dedupe.run('uncertain', 'digest', async () => { calls++; return { outcome: 'accepted' } })
  assert.deepEqual(retried, { result: { outcome: 'accepted' }, replayed: false })
  assert.equal(calls, 4)
  dedupe.close()
})

test('evicts expired entries and bounds the cache size', async () => {
  let clock = 1000
  const dedupe = createRequestDedupe({ ttlMs: 50, maxEntries: 2, now: () => clock })
  let calls = 0
  const execute = async () => ++calls
  await dedupe.run('a', 'd', execute)
  clock = 1040
  assert.deepEqual(await dedupe.run('a', 'd', execute), { result: 1, replayed: true })
  clock = 1051
  assert.deepEqual(await dedupe.run('a', 'd', execute), { result: 2, replayed: false })
  await dedupe.run('b', 'd', execute)
  await dedupe.run('c', 'd', execute)
  assert.equal(dedupe.size(), 2)
  // The oldest entry was evicted, so it executes again.
  assert.deepEqual(await dedupe.run('a', 'd', execute), { result: 5, replayed: false })
  dedupe.close()
})

test('rejects in-flight waiters when closed and validates arguments', async () => {
  const dedupe = createRequestDedupe()
  let release
  const gate = new Promise(resolve => { release = resolve })
  const first = dedupe.run('key-1', 'digest', async () => { await gate; return { outcome: 'accepted' } })
  const second = dedupe.run('key-1', 'digest', async () => ({ outcome: 'accepted' }))
  dedupe.close()
  release()
  assert.deepEqual(await first, { result: { outcome: 'accepted' }, replayed: false })
  await assert.rejects(second, /closed/)
  assert.equal(dedupe.size(), 0)
  await assert.rejects(dedupe.run('', 'digest', async () => 'x'), TypeError)
  await assert.rejects(dedupe.run('key', '', async () => 'x'), TypeError)
  await assert.rejects(dedupe.run('key', 'digest', 'not a function'), TypeError)
  assert.throws(() => createRequestDedupe({ ttlMs: 0 }), RangeError)
  assert.throws(() => createRequestDedupe({ maxEntries: 0 }), RangeError)
  assert.throws(() => createRequestDedupe({ cacheable: 'nope' }), TypeError)
  assert.throws(() => createRequestDedupe({ now: 'nope' }), TypeError)
  const defaults = createRequestDedupe()
  assert.deepEqual(await defaults.run('x', 'd', async () => 'value'), { result: 'value', replayed: false })
  defaults.clear()
  assert.equal(defaults.size(), 0)
})
