import assert from 'node:assert/strict'
import { test } from 'node:test'

import {
  ERROR,
  HISTORY_END_CURSOR,
  HISTORY_START_CURSOR,
  PAGE_BUDGET,
  RpcError,
  addressOf,
  asRpcError,
  boundedItems,
  callSignal,
  cursorFor,
  fingerprint,
  isFingerprint,
  optionalNumber,
  parseSeqCursor,
  readCursor,
  requiredString,
  rpcError,
  seqCursor,
  sessionIdOf,
} from '../index.js'

test('validates required and optional scalar parameters', () => {
  assert.equal(requiredString('value', 'name'), 'value')
  assert.throws(() => requiredString('', 'name'), { code: ERROR.INVALID_PARAMS, message: 'invalid name' })
  assert.throws(() => requiredString(1, 'name'), { code: ERROR.INVALID_PARAMS })
  assert.equal(optionalNumber(undefined, 'limit'), undefined)
  assert.equal(optionalNumber(4, 'limit', { min: 1, max: 5 }), 4)
  for (const value of [-1, 6, 1.5, '1']) {
    assert.throws(() => optionalNumber(value, 'limit', { min: 0, max: 5 }), { code: ERROR.INVALID_PARAMS, message: 'invalid limit' })
  }
  assert.equal(sessionIdOf({ session_id: 's1' }), 's1')
  assert.throws(() => sessionIdOf({}), { code: ERROR.INVALID_PARAMS })
})

test('encodes and decodes canonical opaque cursors', () => {
  const value = ['history', 'session-1', 4, 2]
  const cursor = cursorFor(value)
  assert.equal(Buffer.from(cursor, 'base64url').toString(), JSON.stringify(value))
  assert.deepEqual(readCursor(cursor), value)
  assert.deepEqual(readCursor(cursor, 4), value)
  for (const malformed of [undefined, '', 'not-a-cursor', cursorFor({ kind: 'object' })]) {
    assert.throws(() => readCursor(malformed), { code: ERROR.INVALID_PARAMS, message: 'invalid cursor' })
  }
  assert.throws(() => readCursor(cursor, 3), { code: ERROR.INVALID_PARAMS })
  // A re-encoded but non-canonical base64url string is rejected.
  const padded = cursor.replace(/-/g, '+').replace(/_/g, '/') + '='
  assert.throws(() => readCursor(padded), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => readCursor('a'.repeat(2048)), { code: ERROR.INVALID_PARAMS })
})

test('computes stable fingerprints and page budgets', () => {
  assert.equal(fingerprint({ a: 1 }), fingerprint({ a: 1 }))
  assert.notEqual(fingerprint({ a: 1 }), fingerprint({ a: 2 }))
  assert.equal(isFingerprint(fingerprint({})), true)
  assert.equal(isFingerprint('ABC'), false)
  assert.equal(isFingerprint(undefined), false)
  assert.equal(PAGE_BUDGET, 8 * 1024 * 1024 - 16 * 1024)
  assert.deepEqual(addressOf('s1'), { kind: 'session', sessionId: 's1' })
})

test('trims page items from either end and rejects a single oversized item', () => {
  const items = ['a'.repeat(10), 'b'.repeat(10), 'c'.repeat(10)]
  assert.deepEqual(boundedItems(items, { pageBudget: 25 }), items.slice(0, 1))
  assert.deepEqual(boundedItems(items, { pageBudget: 25, fromEnd: true }), items.slice(2))
  assert.deepEqual(boundedItems([], { pageBudget: 1 }), [])
  assert.throws(
    () => boundedItems(['x'.repeat(100)], { pageBudget: 10, tooLargeCode: ERROR.RESPONSE_TOO_LARGE }),
    { code: ERROR.RESPONSE_TOO_LARGE },
  )
  assert.equal(boundedItems(items).length, 3)
})

test('combines client and per-call abort signals', async () => {
  const client = new AbortController()
  const call = new AbortController()
  const combined = callSignal({ signal: client.signal }, call)
  assert.equal(combined.aborted, false)
  call.abort('cancelled')
  assert.equal(combined.aborted, true)
  assert.equal(client.signal.aborted, false)
  assert.throws(() => callSignal({ signal: client.signal }, call).throwIfAborted(), /cancelled/)
})

test('maps unknown failures to RpcError without hiding protocol errors', () => {
  const protocol = rpcError(ERROR.NOT_FOUND, 'not_found')
  assert.equal(asRpcError(protocol), protocol)
  const mapped = asRpcError(new Error('private detail'))
  assert.ok(mapped instanceof RpcError)
  assert.equal(mapped.code, ERROR.UNAVAILABLE)
  assert.equal(mapped.message, 'unavailable')
})

test('formats and parses protocol-standard sequence cursors', () => {
  assert.equal(seqCursor(0), 'seq:0')
  assert.equal(seqCursor(42), 'seq:42')
  for (const bad of [-1, 1.5, '4', Number.NaN]) {
    assert.throws(() => seqCursor(bad), { code: ERROR.INVALID_PARAMS })
  }
  assert.deepEqual(parseSeqCursor(HISTORY_START_CURSOR), { kind: 'start', seq: 0 })
  assert.deepEqual(parseSeqCursor(HISTORY_END_CURSOR), { kind: 'end', seq: null })
  assert.deepEqual(parseSeqCursor('seq:-1'), { kind: 'seq', seq: 0 })
  assert.deepEqual(parseSeqCursor('seq:7'), { kind: 'seq', seq: 7 })
  assert.equal(parseSeqCursor('oc:5:2'), null)
  assert.equal(parseSeqCursor(42), null)
  assert.throws(() => parseSeqCursor('seq:-2'), { code: ERROR.INVALID_PARAMS })
})
