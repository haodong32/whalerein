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

test('local approvals restore the caller signal on success and close', async () => {
  const arbiter = createArbiter()
  const original = new AbortController()
  const success = request(original.signal)
  let observed
  assert.equal(await arbiter.requestApproval(success, () => {
    observed = success.signal
    return 'allowed-once'
  }), 'allowed-once')
  await delay(0)
  assert.notEqual(observed, original.signal)
  assert.equal(success.signal, original.signal)

  const detached = request(original.signal)
  const local = Promise.withResolvers()
  const pending = arbiter.requestApproval(detached, () => {
    detached.signal.addEventListener('abort', () => local.resolve('cancelled'), { once: true })
    return local.promise
  })
  await delay(0)
  const forwarded = detached.signal
  arbiter.close()
  assert.equal(await pending, 'unavailable')
  await delay(0)
  assert.equal(forwarded.aborted, true)
  assert.equal(detached.signal, original.signal)
})

test('local approvals without a caller signal clear it once the local answer settles', async () => {
  const arbiter = createArbiter()
  const requestEvent = request()
  let observed
  assert.equal(await arbiter.requestApproval(requestEvent, () => {
    observed = requestEvent.signal
    return 'allowed-always'
  }), 'allowed-always')
  await delay(0)
  assert.ok(observed instanceof AbortSignal)
  assert.equal(requestEvent.signal, undefined)
  arbiter.close()
})

test('a rejected local approval restores the caller signal', async () => {
  const arbiter = createArbiter({ ttlMs: 20 })
  const original = new AbortController()
  const requestEvent = request(original.signal)
  const result = arbiter.requestApproval(requestEvent, () => {
    throw new Error('fixture local failure')
  })
  assert.equal(await result, 'unavailable')
  assert.equal(requestEvent.signal, original.signal)
  arbiter.close()
})

test('local approvals leave a signal replaced by a later layer untouched', async () => {
  const arbiter = createArbiter()
  const original = new AbortController()
  const replacement = new AbortController()
  const requestEvent = request(original.signal)
  const result = arbiter.requestApproval(requestEvent, () => {
    requestEvent.signal = replacement.signal
    return 'rejected'
  })
  assert.equal(await result, 'rejected')
  await delay(0)
  assert.equal(requestEvent.signal, replacement.signal)
  arbiter.close()
})

test('remote decisions and caller aborts reach the local waiter before restoring', async () => {
  const arbiter = createArbiter()
  const original = new AbortController()
  const decided = request(original.signal)
  const observed = Promise.withResolvers()
  const local = Promise.withResolvers()
  const pending = arbiter.requestApproval(decided, () => {
    observed.resolve(decided.signal)
    return local.promise
  })
  const forwarded = await observed.promise
  await delay(0)
  const [approval] = arbiter.methods['approval.list']({}).items
  assert.equal(arbiter.methods['approval.decide']({ ...approval, decision: 'approve' }).outcome, 'confirmed')
  assert.equal(await pending, 'allowed-once')
  assert.notEqual(forwarded, original.signal)
  await delay(0)
  assert.equal(forwarded.aborted, true)
  assert.equal(decided.signal, forwarded)
  local.resolve('unavailable')
  await delay(0)
  assert.equal(decided.signal, original.signal)
  assert.equal(original.signal.aborted, false)

  const aborted = request(original.signal)
  const caller = Promise.withResolvers()
  const aborting = arbiter.requestApproval(aborted, () => {
    aborted.signal.addEventListener('abort', () => caller.resolve('cancelled'), { once: true })
    return caller.promise
  })
  await delay(0)
  const forwardedByCaller = aborted.signal
  original.abort()
  assert.equal(await aborting, 'cancelled')
  await delay(0)
  assert.equal(forwardedByCaller.aborted, true)
  assert.equal(aborted.signal, original.signal)
  arbiter.close()
})
