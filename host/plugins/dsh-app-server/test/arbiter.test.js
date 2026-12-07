import assert from 'node:assert/strict'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { createArbiter } from '../src/arbiter.js'
import { ERROR } from '../src/constants.js'

function consumer() {
  return {
    notices: [],
    cleanups: new Set(),
    notify(method, params) { this.notices.push({ method, ...params }) },
  }
}

function request(signal) {
  return {
    agent: { session: {
      id: 'fixture-session',
      seq: 4,
      snapshotEvents: () => [{ type: 'approval/asked', data: { id: 'audit', toolName: 'fixture-tool' } }],
    } },
    toolName: 'fixture-tool',
    signal,
  }
}

test('rejects invalid approval timers before installing the arbiter', () => {
  for (const ttlMs of [0, 1.5, 2_147_483_648]) {
    assert.throws(() => createArbiter({ ttlMs }), RangeError)
  }
})

test('settles two remote decisions once and reports the correlated audit ID', async () => {
  const arbiter = createArbiter()
  const a = consumer()
  const b = consumer()
  const other = consumer()
  const { methods } = arbiter
  const { subscription_id } = methods['approval.subscribe']({}, a)
  methods['approval.subscribe']({ session_id: 'fixture-session' }, b)
  methods['approval.subscribe']({ session_id: 'a-different-session' }, other)
  const native = arbiter.requestApproval(request(), () => 'unavailable')
  const [approval] = methods['approval.list']({}).items
  assert.equal(approval.audit_id, 'audit')
  assert.equal(a.notices[0].subscription_id, subscription_id)
  assert.equal(b.notices[0].method, 'approval.changed')
  assert.equal(b.notices[0].kind, 'asked')
  assert.equal(other.notices.length, 0)
  assert.throws(() => methods['approval.decide']({ ...approval, guard: 'stale', decision: 'approve' }), { code: ERROR.GUARD_MISMATCH })
  assert.throws(() => methods['approval.decide']({ ...approval, decision: 'unsupported' }), { code: ERROR.INVALID_PARAMS })
  assert.equal(methods['approval.decide']({ ...approval, decision: 'approve' }, a).outcome, 'confirmed')
  assert.equal(methods['approval.decide']({ ...approval, decision: 'reject' }, b).outcome, 'already_resolved')
  assert.equal(await native, 'allowed-once')
  assert.equal(b.notices[1].kind, 'resolved')
  assert.equal(b.notices[1].winner, 'remote')
  assert.equal(methods['approval.list']({}).items.length, 0)
  arbiter.close()
})

test('tracks local wins, subscriber disconnects, aborts and expiry separately', async () => {
  const arbiter = createArbiter({ ttlMs: 50 })
  const a = consumer()
  const b = consumer()
  const { methods } = arbiter
  const { subscription_id } = methods['approval.subscribe']({}, a)
  methods['approval.subscribe']({}, b)
  methods['approval.unsubscribe']({ subscription_id }, b)
  const local = Promise.withResolvers()
  const native = arbiter.requestApproval(request(), () => local.promise)
  for (const cleanup of a.cleanups) cleanup()
  assert.equal(methods['approval.list']({}).items.length, 1)
  local.resolve('allowed-always')
  assert.equal(await native, 'allowed-always')
  assert.equal(a.notices.length, 1)
  assert.equal(b.notices.at(-1).winner, 'local')
  assert.equal(methods['approval.decide']({ ...b.notices[0].approval, decision: 'approve' }).outcome, 'already_resolved')

  const abort = new AbortController()
  const pending = arbiter.requestApproval(request(abort.signal), () => 'unavailable')
  abort.abort()
  assert.equal(await pending, 'cancelled')
  assert.equal(b.notices.at(-1).kind, 'cancelled')
  assert.equal(await arbiter.requestApproval(request(abort.signal), () => 'unavailable'), 'cancelled')

  const expires = arbiter.requestApproval(request(), () => Promise.reject(new Error('no local answer')))
  const [approval] = methods['approval.list']({}).items
  await Promise.all([expires, delay(55)])
  assert.equal(methods['approval.decide']({ ...approval, decision: 'approve' }).outcome, 'expired')
  assert.equal(b.notices.at(-1).kind, 'expired')
  assert.throws(() => methods['approval.decide']({ approval_id: 'missing', decision: 'approve' }), { code: ERROR.NOT_FOUND })
  assert.throws(() => methods['approval.list']({ session_id: '' }), { code: ERROR.INVALID_PARAMS })
  arbiter.close()
  assert.equal(await arbiter.requestApproval(request(), () => 'rejected'), 'rejected')
})

test('expiry closes the downstream local approval without aborting the tool', async () => {
  const arbiter = createArbiter({ ttlMs: 20 })
  const original = new AbortController()
  const requestEvent = request(original.signal)
  const localClosed = Promise.withResolvers()
  const result = arbiter.requestApproval(requestEvent, () => {
    const signal = requestEvent.signal
    assert.notEqual(signal, original.signal)
    return new Promise(resolve => signal.addEventListener('abort', () => {
      localClosed.resolve()
      resolve('cancelled')
    }, { once: true }))
  })
  const [outcome] = await Promise.all([result, localClosed.promise, delay(25)])
  assert.equal(outcome, 'unavailable')
  assert.equal(original.signal.aborted, false)
  assert.equal(requestEvent.signal, original.signal)
  arbiter.close()
})
