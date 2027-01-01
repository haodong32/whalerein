import assert from 'node:assert/strict'
import test from 'node:test'

import { ERROR, bulkMethods, bulkQuota } from '../index.js'

const METHODS = ['queue.read', 'queue.update', 'session.send']

function client() {
  const abort = new AbortController()
  return { abort, signal: abort.signal, cleanups: new Set() }
}

test('bulk requests invoke once and keep results scoped to their connection', async () => {
  const quota = bulkQuota()
  const caller = client()
  const size = 5 * 1024 * 1024
  const chunk = 2 * 1024 * 1024
  const text = 'x'.repeat(size)
  const input = Buffer.from(JSON.stringify({ text }))
  let calls = 0
  const bulk = bulkMethods(caller, quota, (method, params) => {
    calls++
    assert.equal(method, 'queue.update')
    assert.equal(params.text.length, size)
    return { text: params.text }
  }, { methods: METHODS })
  await assert.rejects(bulk['bulk.exec']({ method: 'other', params: {} }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => bulk['bulk.open']({ method: 'queue.read', size: 0 }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => bulk['bulk.open']({ method: 'queue.read', size: 100 * 1024 * 1024 + 1 }), { code: ERROR.INVALID_PARAMS })
  const { id } = bulk['bulk.open']({ method: 'queue.update', size: input.length })
  await assert.rejects(bulk['bulk.exec']({ id }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => bulk['bulk.write']({ id, offset: 1, data: '' }), { code: ERROR.INVALID_PARAMS })
  assert.throws(() => bulk['bulk.write']({ id, offset: 0, data: 'YQ==' }), { code: ERROR.INVALID_PARAMS })
  const stranger = bulkMethods(client(), quota, () => assert.fail('unexpected invocation'), { methods: METHODS })
  assert.throws(() => stranger['bulk.write']({ id, offset: 0, data: '' }), { code: ERROR.NOT_FOUND })

  for (let offset = 0; offset < input.length; offset += chunk) {
    const bytes = input.subarray(offset, offset + chunk)
    assert.equal(bulk['bulk.write']({ id, offset, data: bytes.toString('base64') }).offset, offset + bytes.length)
  }
  const reply = await bulk['bulk.exec']({ id })
  assert.equal(calls, 1)
  assert.equal(reply.size, input.length)
  await assert.rejects(bulk['bulk.exec']({ id }), { code: ERROR.NOT_FOUND })
  assert.throws(() => stranger['bulk.read']({ id: reply.id, offset: 0 }), { code: ERROR.NOT_FOUND })
  assert.throws(() => bulk['bulk.read']({ id: reply.id, offset: reply.size }), { code: ERROR.INVALID_PARAMS })
  const parts = []
  for (let offset = 0; offset < reply.size; offset += chunk) {
    parts.push(Buffer.from(bulk['bulk.read']({ id: reply.id, offset }).data, 'base64'))
  }
  assert.deepEqual(Buffer.concat(parts), input)
  bulk['bulk.close']({ id: reply.id })
  assert.throws(() => bulk['bulk.read']({ id: reply.id, offset: 0 }), { code: ERROR.NOT_FOUND })
})

test('inline bulk.exec returns the invoked result and validates its payload', async () => {
  const quota = bulkQuota()
  const caller = client()
  const bulk = bulkMethods(caller, quota, method => ({ echoed: method }), { methods: METHODS })
  assert.deepEqual(await bulk['bulk.exec']({ method: 'session.send', params: {} }), { result: { echoed: 'session.send' } })
  await assert.rejects(bulk['bulk.exec']({ method: 'session.send', params: [] }), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(bulk['bulk.exec']({ method: 'session.send' }), { code: ERROR.INVALID_PARAMS })
  caller.abort.abort()
  await assert.rejects(bulk['bulk.exec']({ method: 'session.send', params: {} }))
})

test('abandoned transfers free the shared staging budget on disconnect', () => {
  const quota = bulkQuota()
  const caller = client()
  const first = bulkMethods(caller, quota, () => {}, { methods: METHODS })
  const second = bulkMethods(client(), quota, () => {}, { methods: METHODS })
  first['bulk.open']({ method: 'session.send', size: 100 * 1024 * 1024 })
  assert.throws(() => second['bulk.open']({ method: 'session.send', size: 1 }), { code: ERROR.LIMIT_EXCEEDED })
  for (const cleanup of caller.cleanups) cleanup()
  const transfer = second['bulk.open']({ method: 'session.send', size: 1 })
  second['bulk.close'](transfer)
  assert.equal(quota.used(), 0)
})

test('bulk quota validates its limit and rejects an oversized response', async () => {
  assert.throws(() => bulkQuota({ limit: 0 }), RangeError)
  const quota = bulkQuota({ limit: 1024 })
  const caller = client()
  const bulk = bulkMethods(caller, quota, () => ({ data: 'z'.repeat(2048) }), {
    methods: METHODS, inlineLimit: 16, maxSize: 1024,
  })
  await assert.rejects(bulk['bulk.exec']({ method: 'session.send', params: {} }), { code: ERROR.RESPONSE_TOO_LARGE })
  assert.throws(() => bulk['bulk.open']({ method: 'session.send', size: 1025 }), { code: ERROR.INVALID_PARAMS })
  const capped = bulkMethods(client(), bulkQuota(), () => {}, { methods: ['session.send'], maxTransfers: 1 })
  capped['bulk.open']({ method: 'session.send', size: 1 })
  assert.throws(() => capped['bulk.open']({ method: 'session.send', size: 1 }), { code: ERROR.LIMIT_EXCEEDED })
  assert.equal(quota.used(), 0)
})

test('bulk idle lease refreshes on write/read progress and still releases idle or closed transfers', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  // Count live timers deterministically while the mock clock is paused.
  const scheduled = new Map()
  const setTimeoutOriginal = globalThis.setTimeout
  const clearTimeoutOriginal = globalThis.clearTimeout
  globalThis.setTimeout = (fn, ms, ...args) => {
    const handle = setTimeoutOriginal(fn, ms, ...args)
    scheduled.set(handle, ms)
    return handle
  }
  globalThis.clearTimeout = (handle) => {
    scheduled.delete(handle)
    return clearTimeoutOriginal(handle)
  }
  t.after(() => {
    globalThis.setTimeout = setTimeoutOriginal
    globalThis.clearTimeout = clearTimeoutOriginal
  })
  const onlyTimer = () => {
    assert.equal(scheduled.size, 1)
    return [...scheduled.keys()][0]
  }

  const leaseMs = 150
  const uploadBody = Buffer.from('{"a":12}')
  const chunk4 = uploadBody.subarray(0, 4).toString('base64')
  const chunk4b = uploadBody.subarray(4, 8).toString('base64')

  // Upload: accepted writes at t=90 and t=180 must keep the transfer alive
  // even though both are past the original open-time deadline (t=150).
  const quota = bulkQuota()
  const uploader = client()
  const uploadBulk = bulkMethods(uploader, quota, async (method, params) => ({ ok: method, got: params }), {
    methods: METHODS, chunkSize: 4, leaseMs, maxSize: 100,
  })
  const upload = uploadBulk['bulk.open']({ method: 'session.send', size: 8 })
  const firstUploadTimer = onlyTimer()
  assert.equal(scheduled.get(firstUploadTimer), leaseMs)
  t.mock.timers.tick(90)
  assert.equal(uploadBulk['bulk.write']({ id: upload.id, offset: 0, data: chunk4 }).offset, 4)
  const secondUploadTimer = onlyTimer()
  t.mock.timers.tick(90)
  // t=180 > original 150 ms lease, but only 90 ms since the accepted write.
  assert.equal(uploadBulk['bulk.write']({ id: upload.id, offset: 4, data: chunk4b }).offset, 8)
  assert.notEqual(secondUploadTimer, firstUploadTimer, 'accepted write must re-arm the lease')
  onlyTimer()
  t.mock.timers.tick(60) // t=240: would have expired at 150 without refresh
  const uploadReply = await uploadBulk['bulk.exec']({ id: upload.id })
  assert.deepEqual(uploadReply, { result: { ok: 'session.send', got: { a: 12 } } })
  assert.equal(scheduled.size, 0, 'complete/exec must clear the upload lease timer')
  assert.equal(quota.used(), 0)

  // Reply download: accepted reads at t=90 and t=180 must keep the staged reply.
  const replyQuota = bulkQuota()
  const replyBulk = bulkMethods(client(), replyQuota, async () => ({ payload: 'abcdefghijklmnop' }), {
    methods: METHODS, chunkSize: 4, leaseMs, inlineLimit: 8, maxSize: 1000,
  })
  const reply = await replyBulk['bulk.exec']({ method: 'queue.read', params: {} })
  assert.ok(reply.id)
  const firstReadTimer = onlyTimer()
  t.mock.timers.tick(90)
  assert.equal(Buffer.from(replyBulk['bulk.read']({ id: reply.id, offset: 0 }).data, 'base64').length, 4)
  const secondReadTimer = onlyTimer()
  t.mock.timers.tick(90)
  assert.equal(Buffer.from(replyBulk['bulk.read']({ id: reply.id, offset: 4 }).data, 'base64').length, 4)
  assert.notEqual(secondReadTimer, firstReadTimer, 'accepted read must re-arm the lease')
  onlyTimer()
  replyBulk['bulk.close']({ id: reply.id })
  assert.equal(scheduled.size, 0, 'bulk.close must clear the lease timer')
  assert.equal(replyQuota.used(), 0)
  assert.throws(() => replyBulk['bulk.read']({ id: reply.id, offset: 0 }), { code: ERROR.NOT_FOUND })

  // Genuinely idle transfer: a rejected write is not progress and cannot
  // extend the lease; after the full 150 ms idle interval it is released.
  const idleQuota = bulkQuota()
  const idleBulk = bulkMethods(client(), idleQuota, () => {}, { methods: METHODS, chunkSize: 4, leaseMs, maxSize: 100 })
  const idle = idleBulk['bulk.open']({ method: 'session.send', size: 8 })
  const idleTimer = onlyTimer()
  t.mock.timers.tick(90)
  assert.throws(() => idleBulk['bulk.write']({ id: idle.id, offset: 4, data: chunk4 }), { code: ERROR.INVALID_PARAMS })
  assert.equal(onlyTimer(), idleTimer, 'a rejected write must not refresh the lease')
  t.mock.timers.tick(60)
  assert.equal(scheduled.size, 0)
  assert.equal(idleQuota.used(), 0)
  assert.throws(() => idleBulk['bulk.write']({ id: idle.id, offset: 0, data: chunk4 }), { code: ERROR.NOT_FOUND })

  // Genuinely idle staged reply: a rejected read is not progress; after the
  // full idle interval the reply is released and its quota returned.
  const idleReplyQuota = bulkQuota()
  const idleReplyBulk = bulkMethods(client(), idleReplyQuota, async () => ({ payload: 'abcdefghijklmnop' }), {
    methods: METHODS, chunkSize: 4, leaseMs, inlineLimit: 8, maxSize: 1000,
  })
  const idleReply = await idleReplyBulk['bulk.exec']({ method: 'queue.read', params: {} })
  const idleReplyTimer = onlyTimer()
  t.mock.timers.tick(90)
  assert.throws(() => idleReplyBulk['bulk.read']({ id: idleReply.id, offset: idleReply.size }), { code: ERROR.INVALID_PARAMS })
  assert.equal(onlyTimer(), idleReplyTimer, 'a rejected read must not refresh the lease')
  t.mock.timers.tick(60)
  assert.equal(scheduled.size, 0)
  assert.equal(idleReplyQuota.used(), 0)
  assert.throws(() => idleReplyBulk['bulk.read']({ id: idleReply.id, offset: 0 }), { code: ERROR.NOT_FOUND })

  // Disconnect cleanup clears any lease timers it owns.
  const disconnecting = client()
  const disconnectQuota = bulkQuota()
  const disconnectBulk = bulkMethods(disconnecting, disconnectQuota, () => {}, { methods: METHODS, leaseMs })
  disconnectBulk['bulk.open']({ method: 'session.send', size: 8 })
  onlyTimer()
  for (const cleanup of disconnecting.cleanups) cleanup()
  assert.equal(scheduled.size, 0, 'disconnect cleanup must clear lease timers')
  assert.equal(disconnectQuota.used(), 0)

  // Advance far past several leases: no stale timer may fire or touch state.
  t.mock.timers.tick(leaseMs * 5)
  assert.equal(scheduled.size, 0)
})
