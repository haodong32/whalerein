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
