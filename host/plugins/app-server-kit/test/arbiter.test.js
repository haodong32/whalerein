import assert from 'node:assert/strict'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'

import { ERROR, createApprovalArbiter } from '../index.js'

function consumer() {
  return {
    notices: [],
    cleanups: new Set(),
    notify(method, params) { this.notices.push({ method, ...params }) },
  }
}

function capture({ session, request, hasItem }) {
  const events = session.snapshotEvents?.(Math.max(0, session.seq - 8)) ?? []
  const event = events.findLast(candidate => {
    const data = candidate.data
    const alreadyAssigned = item => item.session_id === session.id && item.audit_id === data?.id
    return candidate.type === 'approval/asked' && data?.toolName === request.toolName
      && (data.callId ?? '') === (request.callId ?? '') && (data.reason ?? '') === (request.reason ?? '')
      && !hasItem(alreadyAssigned)
  })
  return {
    session_id: session.id,
    tool_name: String(request.toolName ?? '').slice(0, 128),
    call_id: String(request.callId ?? '').slice(0, 128),
    reason: String(request.reason ?? '').slice(0, 512),
    audit_id: event?.data?.id,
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
    assert.throws(() => createApprovalArbiter({ ttlMs }), RangeError)
  }
  assert.throws(() => createApprovalArbiter({ capture: 'nope' }), TypeError)
})

test('settles two remote decisions once and reports the correlated audit ID', async () => {
  const arbiter = createApprovalArbiter({ capture })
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
  assert.equal(approval.session_id, 'fixture-session')
  assert.equal(approval.tool_name, 'fixture-tool')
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

test('capture fields override defaults but never the kit-owned arbitration fields', async () => {
  const arbiter = createApprovalArbiter({
    capture: () => ({ session_id: 'captured', approval_id: 'spoofed', guard: 'spoofed', version: 99 }),
  })
  const pending = arbiter.requestApproval(request(), () => 'unavailable')
  const [item] = arbiter.methods['approval.list']({}).items
  assert.equal(item.session_id, 'captured')
  assert.notEqual(item.approval_id, 'spoofed')
  assert.notEqual(item.guard, 'spoofed')
  assert.equal(item.version, 1)
  arbiter.close()
  assert.equal(await pending, 'unavailable')
  await assert.rejects(async () => {
    const broken = createApprovalArbiter({ capture: () => 'nope' })
    try {
      await broken.requestApproval(request(), () => 'rejected')
    } finally {
      broken.close()
    }
  }, TypeError)
})

test('tracks local wins, subscriber disconnects, aborts and expiry separately', async () => {
  const arbiter = createApprovalArbiter({ ttlMs: 50, capture })
  const a = consumer()
  const b = consumer()
  const { methods } = arbiter
  const { subscription_id } = methods['approval.subscribe']({}, a)
  methods['approval.subscribe']({}, b)
  methods['approval.unsubscribe']({ subscription_id }, b)
  let resolveLocal
  const local = new Promise(resolve => { resolveLocal = resolve })
  const native = arbiter.requestApproval(request(), () => local)
  for (const cleanup of a.cleanups) cleanup()
  assert.equal(methods['approval.list']({}).items.length, 1)
  resolveLocal('allowed-always')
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
  const arbiter = createApprovalArbiter({ ttlMs: 20 })
  const original = new AbortController()
  const requestEvent = request(original.signal)
  let resolveClosed
  const localClosed = new Promise(resolve => { resolveClosed = resolve })
  const result = arbiter.requestApproval(requestEvent, () => {
    const signal = requestEvent.signal
    assert.notEqual(signal, original.signal)
    return new Promise(resolve => signal.addEventListener('abort', () => {
      resolveClosed()
      resolve('cancelled')
    }, { once: true }))
  })
  const [outcome] = await Promise.all([result, localClosed, delay(25)])
  assert.equal(outcome, 'unavailable')
  assert.equal(original.signal.aborted, false)
  assert.equal(requestEvent.signal, original.signal)
  arbiter.close()
})

test('local approvals restore the caller signal on success and close', async () => {
  const arbiter = createApprovalArbiter()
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
  let resolveLocal
  const local = new Promise(resolve => { resolveLocal = resolve })
  const pending = arbiter.requestApproval(detached, () => {
    detached.signal.addEventListener('abort', () => resolveLocal('cancelled'), { once: true })
    return local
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
  const arbiter = createApprovalArbiter()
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
  const arbiter = createApprovalArbiter({ ttlMs: 20 })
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
  const arbiter = createApprovalArbiter()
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
  const arbiter = createApprovalArbiter()
  const original = new AbortController()
  const decided = request(original.signal)
  let resolveObserved
  const observed = new Promise(resolve => { resolveObserved = resolve })
  let resolveLocal
  const local = new Promise(resolve => { resolveLocal = resolve })
  const pending = arbiter.requestApproval(decided, () => {
    resolveObserved(decided.signal)
    return local
  })
  const forwarded = await observed
  await delay(0)
  const [approval] = arbiter.methods['approval.list']({}).items
  assert.equal(arbiter.methods['approval.decide']({ ...approval, decision: 'approve' }).outcome, 'confirmed')
  assert.equal(await pending, 'allowed-once')
  assert.notEqual(forwarded, original.signal)
  await delay(0)
  assert.equal(forwarded.aborted, true)
  assert.equal(decided.signal, forwarded)
  resolveLocal('unavailable')
  await delay(0)
  assert.equal(decided.signal, original.signal)
  assert.equal(original.signal.aborted, false)

  const aborted = request(original.signal)
  let resolveCaller
  const caller = new Promise(resolve => { resolveCaller = resolve })
  const aborting = arbiter.requestApproval(aborted, () => {
    aborted.signal.addEventListener('abort', () => resolveCaller('cancelled'), { once: true })
    return caller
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

test('enforces subscription and pending limits and keeps hasPending scoped to sessions', async () => {
  const arbiter = createApprovalArbiter({ maxSubscriptions: 1, maxPending: 1, capture })
  const client = consumer()
  arbiter.methods['approval.subscribe']({}, client)
  assert.throws(() => arbiter.methods['approval.subscribe']({}, client), { code: ERROR.LIMIT_EXCEEDED })
  const first = arbiter.requestApproval(request(), () => 'unavailable')
  assert.equal(arbiter.hasPending('fixture-session'), true)
  assert.equal(arbiter.hasPending('other-session'), false)
  // Pending cap falls through to the downstream local handler.
  assert.equal(await arbiter.requestApproval(request(), () => 'rejected'), 'rejected')
  arbiter.close()
  assert.equal(await first, 'unavailable')
})
