import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR, MAX_FRAME_BYTES } from '@whalerein/app-server-kit'

import {
  HISTORY_PROJECTION_ID, buildHistoryPage, decodeHistoryCursor, encodeForwardCursor, encodeHistoryCursor,
} from '../src/history.js'

function messages(count) {
  return Array.from({ length: count }, (_, index) => ({
    message_id: `m${index + 1}`,
    role: index % 2 === 0 ? 'user' : 'assistant',
    authored_at_unix_ms: index,
    text: `text ${index + 1}`,
  }))
}

function largeMessages(count, textLength = 10_000) {
  return Array.from({ length: count }, (_, index) => ({
    message_id: `m${index + 1}`,
    role: index % 2 === 0 ? 'user' : 'assistant',
    authored_at_unix_ms: index,
    text: String.fromCharCode(97 + (index % 26)).repeat(textLength),
  }))
}

function encodedBytes(value) {
  return Buffer.byteLength(JSON.stringify(value))
}

function assertCode(fn, code, label) {
  try {
    fn()
  } catch (error) {
    assert.equal(error.code, code, label)
    return error
  }
  assert.fail(`expected ${label ?? ''} to throw`)
}

test('encodes and decodes opaque history cursors', () => {
  assert.equal(encodeHistoryCursor({ head: 12, before: 4 }), 'oc:12:4')
  assert.deepEqual(decodeHistoryCursor('oc:12:4'), { forward: false, head: 12, before: 4 })
  assert.equal(encodeForwardCursor({ head: 12, after: 6 }), 'ocf:12:6')
  assert.deepEqual(decodeHistoryCursor('ocf:12:6'), { forward: true, head: 12, after: 6 })
  assertCode(() => decodeHistoryCursor('nope'), ERROR.INVALID_PARAMS, 'malformed')
  assertCode(() => decodeHistoryCursor(7), ERROR.INVALID_PARAMS, 'non-string')
  assertCode(() => decodeHistoryCursor('oc:1'), ERROR.INVALID_PARAMS, 'short')
  assertCode(() => decodeHistoryCursor('oc:1:2:3'), ERROR.INVALID_PARAMS, 'long')
})

test('returns the newest page by default and pages backwards with a cursor', () => {
  const all = messages(10)
  const first = buildHistoryPage({ messages: all })
  assert.equal(first.head_seq, 10)
  assert.equal(first.projection_id, HISTORY_PROJECTION_ID)
  assert.equal(first.projection_id, 'whalerein/app-server/v1')
  assert.equal(first.has_more, false)
  assert.equal(first.messages.length, 10)
  assert.equal(Object.hasOwn(first, 'next_cursor'), false)

  const page = buildHistoryPage({ messages: all, params: { limit: 4 } })
  assert.deepEqual(page.messages.map(message => message.message_id), ['m7', 'm8', 'm9', 'm10'])
  assert.equal(page.has_more, true)
  assert.equal(page.next_cursor, 'oc:10:6')

  const older = buildHistoryPage({ messages: all, params: { limit: 4, cursor: page.next_cursor } })
  assert.deepEqual(older.messages.map(message => message.message_id), ['m3', 'm4', 'm5', 'm6'])
  assert.equal(older.has_more, true)
  assert.equal(older.next_cursor, 'oc:10:2')

  const oldest = buildHistoryPage({ messages: all, params: { limit: 4, cursor: older.next_cursor } })
  assert.deepEqual(oldest.messages.map(message => message.message_id), ['m1', 'm2'])
  assert.equal(oldest.has_more, false)
  assert.equal(Object.hasOwn(oldest, 'next_cursor'), false)

  const clamped = buildHistoryPage({ messages: all, params: { limit: 4, through_seq: 10 } })
  assert.equal(clamped.head_seq, 10)
  const before = buildHistoryPage({ messages: all, params: { limit: 2, before_seq: 5 } })
  assert.deepEqual(before.messages.map(message => message.message_id), ['m4', 'm5'])
  assert.equal(before.has_more, true)
})

test('supports forward repair pages and their continuation cursor', () => {
  const all = messages(10)
  const first = buildHistoryPage({ messages: all, params: { after_seq: -1, limit: 3 } })
  assert.deepEqual(first.messages.map(message => message.message_id), ['m1', 'm2', 'm3'])
  assert.equal(first.has_more, true)
  assert.equal(first.next_cursor, 'ocf:10:3')
  const second = buildHistoryPage({ messages: all, params: { cursor: first.next_cursor, limit: 3 } })
  assert.deepEqual(second.messages.map(message => message.message_id), ['m4', 'm5', 'm6'])
  const middle = buildHistoryPage({ messages: all, params: { after_seq: 7, limit: 10 } })
  assert.deepEqual(middle.messages.map(message => message.message_id), ['m8', 'm9', 'm10'])
  assert.equal(middle.has_more, false)
  const atHead = buildHistoryPage({ messages: all, params: { after_seq: 10 } })
  assert.equal(atHead.messages.length, 0)
  assert.equal(atHead.has_more, false)
})

test('rejects invalid windows, pins and cut changes', () => {
  const all = messages(5)
  assertCode(() => buildHistoryPage({ messages: all, params: { limit: 0 } }), ERROR.INVALID_PARAMS, 'limit low')
  assertCode(() => buildHistoryPage({ messages: all, params: { limit: 501 } }), ERROR.INVALID_PARAMS, 'limit high')
  assertCode(() => buildHistoryPage({ messages: all, params: { limit: '2' } }), ERROR.INVALID_PARAMS, 'limit type')
  assertCode(() => buildHistoryPage({ messages: all, params: { after_seq: -2 } }), ERROR.INVALID_PARAMS, 'after low')
  assertCode(() => buildHistoryPage({ messages: all, params: { after_seq: 9 } }), ERROR.INVALID_PARAMS, 'after past head')
  assertCode(() => buildHistoryPage({ messages: all, params: { before_seq: 9 } }), ERROR.INVALID_PARAMS, 'before past head')
  assertCode(() => buildHistoryPage({ messages: all, params: { through_seq: 9 } }), ERROR.INVALID_PARAMS, 'through past head')
  const cutPage = buildHistoryPage({ messages: all, params: { through_seq: 4 } })
  assert.equal(cutPage.head_seq, 4)
  assert.deepEqual(cutPage.messages.map(m => m.message_id), ['m1', 'm2', 'm3', 'm4'])
  const fromSeqCursor = buildHistoryPage({ messages: all, params: { cursor: 'seq:3' } })
  assert.deepEqual(fromSeqCursor.messages.map(m => m.message_id), ['m4', 'm5'])
  const fromStart = buildHistoryPage({ messages: all, params: { cursor: 'history-start', limit: 2 } })
  assert.deepEqual(fromStart.messages.map(m => m.message_id), ['m1', 'm2'])
  const fromEnd = buildHistoryPage({ messages: all, params: { cursor: 'history-end', limit: 2 } })
  assert.deepEqual(fromEnd.messages.map(m => m.message_id), ['m4', 'm5'])
  assertCode(() => buildHistoryPage({ messages: all, params: { cursor: 'oc:4:2' } }), ERROR.GUARD_MISMATCH, 'cut changed')
  assertCode(() => buildHistoryPage({ messages: all, params: { cursor: 'oc:5:9' } }), ERROR.INVALID_PARAMS, 'before past head')
  assertCode(
    () => buildHistoryPage({ messages: all, params: { after_seq: 1, through_seq: 1 } }),
    ERROR.INVALID_PARAMS,
    'forward with pin',
  )
  assertCode(
    () => buildHistoryPage({ messages: all, params: { after_seq: 1, before_seq: 1 } }),
    ERROR.INVALID_PARAMS,
    'forward with before',
  )
  assertCode(
    () => buildHistoryPage({ messages: all, params: { after_seq: 1, cursor: 'oc:5:2' } }),
    ERROR.INVALID_PARAMS,
    'forward with cursor',
  )
  assertCode(
    () => buildHistoryPage({ messages: all, params: { cursor: 'ocf:5:2', before_seq: 1 } }),
    ERROR.INVALID_PARAMS,
    'forward cursor with before',
  )
  assertCode(
    () => buildHistoryPage({ messages: all, params: { cursor: 'ocf:4:2' } }),
    ERROR.GUARD_MISMATCH,
    'forward cursor cut changed',
  )
  // `-1` pins "current head" and is accepted with a backward cursor.
  const pinned = buildHistoryPage({ messages: all, params: { cursor: 'oc:5:4', through_seq: -1, limit: 2 } })
  assert.deepEqual(pinned.messages.map(message => message.message_id), ['m3', 'm4'])
})

test('bounds one page to the frame budget and refuses a message that cannot fit', () => {
  const big = { message_id: 'big', role: 'assistant', authored_at_unix_ms: 0, text: 'x'.repeat(MAX_FRAME_BYTES) }
  assertCode(() => buildHistoryPage({ messages: [big] }), ERROR.RESPONSE_TOO_LARGE, 'single oversized reverse')
  assertCode(
    () => buildHistoryPage({ messages: [big], params: { after_seq: -1 } }),
    ERROR.RESPONSE_TOO_LARGE,
    'single oversized forward',
  )

  const large = Array.from({ length: 6 }, (_, index) => ({
    message_id: `l${index}`,
    role: 'assistant',
    authored_at_unix_ms: index,
    text: 'y'.repeat(2 * 1024 * 1024),
  }))
  const page = buildHistoryPage({ messages: large, params: { limit: 6 } })
  assert.ok(page.messages.length < 6)
  assert.equal(page.has_more, true)
  assert.ok(page.next_cursor.startsWith('oc:6:'))
})

test('max_bytes trims backward pages from the oldest end and resumes without gaps or duplicates', () => {
  const all = largeMessages(10)
  const maxBytes = 64 * 1024
  const budget = Math.max(Math.floor(maxBytes * 4 / 5), 4 * 1024)
  const first = buildHistoryPage({ messages: all, params: { limit: 100, max_bytes: maxBytes } })
  assert.deepEqual(first.messages.map(message => message.message_id), ['m6', 'm7', 'm8', 'm9', 'm10'])
  assert.equal(first.head_seq, 10)
  assert.equal(first.has_more, true)
  assert.equal(first.next_cursor, 'oc:10:5')
  assert.ok(encodedBytes(first.messages) <= budget)
  assert.ok(encodedBytes(first) <= maxBytes)

  const second = buildHistoryPage({ messages: all, params: { limit: 100, max_bytes: maxBytes, cursor: first.next_cursor } })
  assert.deepEqual(second.messages.map(message => message.message_id), ['m1', 'm2', 'm3', 'm4', 'm5'])
  assert.equal(second.head_seq, 10)
  assert.equal(second.has_more, false)
  assert.equal(Object.hasOwn(second, 'next_cursor'), false)
  assert.ok(encodedBytes(second.messages) <= budget)
  assert.ok(encodedBytes(second) <= maxBytes)
  assert.deepEqual(
    [...second.messages, ...first.messages].map(message => message.message_id),
    all.map(message => message.message_id),
  )

  // `limit` still applies when it is tighter than the byte budget.
  const limited = buildHistoryPage({ messages: all, params: { limit: 2, max_bytes: maxBytes } })
  assert.deepEqual(limited.messages.map(message => message.message_id), ['m9', 'm10'])
  assert.equal(limited.next_cursor, 'oc:10:8')
})

test('max_bytes validation rejects invalid values and leaves unbounded/forward pages unchanged', () => {
  const all = largeMessages(10)
  for (const invalid of [-1, -5, 1.5, 'not-a-number', '1024', true, Number.MAX_SAFE_INTEGER + 1]) {
    assertCode(
      () => buildHistoryPage({ messages: all, params: { max_bytes: invalid } }),
      ERROR.INVALID_PARAMS,
      `max_bytes=${String(invalid)}`,
    )
  }
  for (const params of [{}, { max_bytes: null }, { max_bytes: 0 }]) {
    const page = buildHistoryPage({ messages: all, params })
    assert.equal(page.messages.length, 10)
    assert.equal(page.has_more, false)
  }
  const generous = buildHistoryPage({ messages: all, params: { max_bytes: 10 * 1024 * 1024 } })
  assert.equal(generous.messages.length, 10)
  assert.equal(generous.has_more, false)

  // Forward repair ignores the caller's byte budget.
  const forward = buildHistoryPage({ messages: all, params: { after_seq: -1, limit: 100, max_bytes: 16 * 1024 } })
  assert.equal(forward.messages.length, 10)
  assert.equal(forward.has_more, false)
  const forwardLimited = buildHistoryPage({ messages: all, params: { after_seq: -1, limit: 3, max_bytes: 16 * 1024 } })
  assert.deepEqual(forwardLimited.messages.map(message => message.message_id), ['m1', 'm2', 'm3'])
  assert.equal(forwardLimited.has_more, true)
  assert.equal(forwardLimited.next_cursor, 'ocf:10:3')
})

test('max_bytes keeps the newest message when it alone exceeds the caller budget but still enforces the frame budget', () => {
  const all = [
    { message_id: 'm1', role: 'user', authored_at_unix_ms: 0, text: 'small older' },
    { message_id: 'm2', role: 'assistant', authored_at_unix_ms: 1, text: 'x'.repeat(20_000) },
  ]
  const maxBytes = 8 * 1024
  const first = buildHistoryPage({ messages: all, params: { limit: 100, max_bytes: maxBytes } })
  assert.deepEqual(first.messages.map(message => message.message_id), ['m2'])
  assert.equal(first.has_more, true)
  assert.equal(first.next_cursor, 'oc:2:1')
  const older = buildHistoryPage({
    messages: all,
    params: { limit: 100, max_bytes: maxBytes, cursor: first.next_cursor },
  })
  assert.deepEqual(older.messages.map(message => message.message_id), ['m1'])
  assert.equal(older.has_more, false)

  const oversized = { message_id: 'big', role: 'assistant', authored_at_unix_ms: 0, text: 'x'.repeat(MAX_FRAME_BYTES) }
  assertCode(
    () => buildHistoryPage({ messages: [oversized], params: { max_bytes: maxBytes } }),
    ERROR.RESPONSE_TOO_LARGE,
    'oversized frame with max_bytes',
  )
})
