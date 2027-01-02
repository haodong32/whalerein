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

function heldApproval(overrides = {}) {
  return {
    approval_id: 'ext-permission-1',
    session_id: 'fixture-session',
    tool_name: 'bash',
    call_id: 'call-7',
    reason: 'run tests',
    audit_id: 'audit-9',
    ...overrides,
  }
}

test('holds an externally discovered approval and lets a remote decision win', async () => {
  const arbiter = createApprovalArbiter()
  const subscriber = consumer()
  const { subscription_id } = arbiter.methods['approval.subscribe']({}, subscriber)
  const expires = Date.now() + 60_000
  const held = arbiter.hold({
    approval: heldApproval({ expires_at_unix_ms: expires }),
    next: () => new Promise(() => {}),
  })
  const [item] = arbiter.methods['approval.list']({ session_id: 'fixture-session' }).items
  assert.equal(item.approval_id, 'ext-permission-1')
  assert.equal(item.session_id, 'fixture-session')
  assert.equal(item.tool_name, 'bash')
  assert.equal(item.call_id, 'call-7')
  assert.equal(item.reason, 'run tests')
  assert.equal(item.audit_id, 'audit-9')
  assert.equal(item.version, 1)
  assert.match(item.guard, /^[a-f0-9]{32}$/)
  assert.equal(item.expires_at_unix_ms, expires)
  // `hold` stamps `created_at_unix_ms` at registration, which can be a hair
  // after the caller computed the deadline; accept the one-millisecond skew.
  const ttl = item.expires_at_unix_ms - item.created_at_unix_ms
  assert.ok(ttl >= 59_999 && ttl <= 60_000, `unexpected approval TTL ${ttl}`)
  assert.equal(arbiter.hasPending('fixture-session'), true)
  assert.equal(arbiter.hasPending('other-session'), false)
  // The asked notification keeps the frozen payload shape.
  assert.deepEqual(subscriber.notices[0], {
    method: 'approval.changed',
    subscription_id,
    kind: 'asked',
    approval: item,
  })
  // A late subscriber sees the held item in its pending page.
  const late = consumer()
  assert.deepEqual(
    arbiter.methods['approval.subscribe']({ session_id: 'fixture-session' }, late).pending,
    [item],
  )
  const decision = arbiter.methods['approval.decide']({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
  })
  assert.equal(decision.outcome, 'confirmed')
  assert.equal(decision.winner, 'remote')
  assert.equal(decision.decision, 'approve')
  assert.equal(typeof decision.settled_at_unix_ms, 'number')
  assert.equal(await held, 'allowed-once')
  const resolved = subscriber.notices[1]
  assert.deepEqual(Object.keys(resolved).sort(), [
    'approval', 'decision', 'kind', 'method', 'settled_at_unix_ms', 'subscription_id', 'winner',
  ])
  assert.equal(resolved.kind, 'resolved')
  assert.equal(resolved.winner, 'remote')
  assert.equal(resolved.decision, 'approve')
  assert.equal(resolved.settled_at_unix_ms, decision.settled_at_unix_ms)
  // A duplicate decision replays the stored terminal receipt.
  const replay = arbiter.methods['approval.decide']({ ...item, decision: 'reject' })
  assert.equal(replay.outcome, 'already_resolved')
  assert.equal(replay.winner, 'remote')
  assert.equal(replay.decision, 'approve')
  assert.equal(replay.settled_at_unix_ms, decision.settled_at_unix_ms)
  assert.equal(arbiter.methods['approval.list']({}).items.length, 0)
  arbiter.close()
})

test('settles a held approval from the local answerer with supplied guard and version', async () => {
  const arbiter = createApprovalArbiter()
  const subscriber = consumer()
  arbiter.methods['approval.subscribe']({}, subscriber)
  const original = new AbortController()
  const request = { signal: original.signal }
  let observed
  const held = arbiter.hold({
    approval: heldApproval({ guard: 'fixed-guard', version: 2 }),
    request,
    next: () => {
      observed = request.signal
      return 'allowed-always'
    },
  })
  assert.equal(await held, 'allowed-always')
  assert.notEqual(observed, original.signal)
  assert.equal(original.signal.aborted, false)
  await delay(0)
  assert.equal(request.signal, original.signal)
  const asked = subscriber.notices[0].approval
  assert.equal(asked.guard, 'fixed-guard')
  assert.equal(asked.version, 2)
  assert.equal(subscriber.notices[1].kind, 'resolved')
  assert.equal(subscriber.notices[1].winner, 'local')
  assert.equal(subscriber.notices[1].decision, 'approve')
  assert.throws(
    () => arbiter.methods['approval.decide']({ ...asked, guard: 'fixed-guard', version: 1, decision: 'approve' }),
    { code: ERROR.GUARD_MISMATCH },
  )
  const replay = arbiter.methods['approval.decide']({ ...asked, decision: 'reject' })
  assert.equal(replay.outcome, 'already_resolved')
  assert.equal(replay.winner, 'local')
  assert.equal(replay.decision, 'approve')
  arbiter.close()
})

test('cancels held approvals from the caller signal and reports the receipt', async () => {
  const arbiter = createApprovalArbiter()
  const subscriber = consumer()
  arbiter.methods['approval.subscribe']({}, subscriber)
  const abort = new AbortController()
  const pending = arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-abort' }),
    signal: abort.signal,
    next: () => new Promise(() => {}),
  })
  const [item] = arbiter.methods['approval.list']({}).items
  abort.abort()
  assert.equal(await pending, 'cancelled')
  const cancelled = subscriber.notices.at(-1)
  assert.equal(cancelled.kind, 'cancelled')
  assert.equal(cancelled.winner, null)
  assert.equal(cancelled.decision, 'reject')
  assert.equal(typeof cancelled.settled_at_unix_ms, 'number')
  const replay = arbiter.methods['approval.decide']({ ...item, decision: 'approve' })
  assert.equal(replay.outcome, 'already_resolved')
  assert.equal(replay.winner, null)
  // An already-aborted caller never registers an item.
  const early = new AbortController()
  early.abort()
  assert.equal(arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-early' }),
    signal: early.signal,
    next: () => 'allowed-once',
  }), 'cancelled')
  assert.equal(arbiter.methods['approval.list']({}).items.length, 0)
  arbiter.close()
})

test('expires held approvals at the supplied instant or the arbiter TTL', async () => {
  const arbiter = createApprovalArbiter({ ttlMs: 5_000 })
  const supplied = Date.now() + 30
  const held = arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-expires', expires_at_unix_ms: supplied }),
    next: () => new Promise(() => {}),
  })
  const [item] = arbiter.methods['approval.list']({}).items
  assert.equal(item.expires_at_unix_ms, supplied)
  assert.equal(await held, 'unavailable')
  const decision = arbiter.methods['approval.decide']({ ...item, decision: 'approve' })
  assert.equal(decision.outcome, 'expired')
  assert.equal(decision.winner, null)
  assert.equal(decision.decision, 'reject')

  const ttlArbiter = createApprovalArbiter({ ttlMs: 30 })
  const ttlHeld = ttlArbiter.hold({
    approval: heldApproval({ approval_id: 'ext-ttl' }),
    next: () => new Promise(() => {}),
  })
  const [ttlItem] = ttlArbiter.methods['approval.list']({}).items
  assert.equal(ttlItem.expires_at_unix_ms - ttlItem.created_at_unix_ms, 30)
  assert.equal(await ttlHeld, 'unavailable')
  // A supplied instant in the past expires immediately.
  const stale = ttlArbiter.hold({
    approval: heldApproval({ approval_id: 'ext-stale', expires_at_unix_ms: Date.now() - 1 }),
    next: () => new Promise(() => {}),
  })
  assert.equal(await stale, 'unavailable')
  // A far-future instant is clamped into the Node timer range.
  const far = ttlArbiter.hold({
    approval: heldApproval({ approval_id: 'ext-far', expires_at_unix_ms: Number.MAX_SAFE_INTEGER }),
    next: () => new Promise(() => {}),
  })
  ttlArbiter.close()
  assert.equal(await far, 'unavailable')
  arbiter.close()
})

test('closes held approvals and delegates when the arbiter cannot hold', async () => {
  const arbiter = createApprovalArbiter({ maxPending: 1 })
  const subscriber = consumer()
  arbiter.methods['approval.subscribe']({}, subscriber)
  const held = arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-close' }),
    next: () => new Promise(() => {}),
  })
  // At the pending cap the local waterfall answers instead.
  assert.equal(await arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-overflow' }),
    next: () => 'rejected',
  }), 'rejected')
  arbiter.close()
  assert.equal(await held, 'unavailable')
  assert.equal(subscriber.notices.at(-1).kind, 'cancelled')
  // After close every hold falls through to the local answerer.
  assert.equal(await arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-after-close' }),
    next: async () => 'allowed-once',
  }), 'allowed-once')
})

test('validates held approval fields and refuses reused approval IDs', async () => {
  const arbiter = createApprovalArbiter()
  assert.throws(() => arbiter.hold(), /approval object/)
  assert.throws(() => arbiter.hold({ approval: null, next: () => 'rejected' }), /approval object/)
  assert.throws(() => arbiter.hold({ approval: [], next: () => 'rejected' }), /approval object/)
  assert.throws(() => arbiter.hold({ approval: { approval_id: 'x' } }), /next function/)
  assert.throws(() => arbiter.hold({ approval: { approval_id: '' }, next: () => 'rejected' }), /non-empty approval_id/)
  assert.throws(() => arbiter.hold({ approval: { approval_id: 7 }, next: () => 'rejected' }), /non-empty approval_id/)
  for (const expires_at_unix_ms of [-1, 1.5, 'soon']) {
    assert.throws(
      () => arbiter.hold({
        approval: { approval_id: 'x', expires_at_unix_ms },
        next: () => 'rejected',
      }),
      /expires_at_unix_ms/,
    )
  }
  const pending = arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-duplicate' }),
    next: () => new Promise(() => {}),
  })
  assert.throws(() => arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-duplicate' }),
    next: () => 'rejected',
  }), /already known/)
  arbiter.close()
  assert.equal(await pending, 'unavailable')
  // Settled receipts also reserve their approval ID until evicted.
  assert.throws(() => arbiter.hold({
    approval: heldApproval({ approval_id: 'ext-duplicate' }),
    next: () => 'rejected',
  }), /already known/)
})

test('refuses approval subscriptions for an already-aborted client without leaking', () => {
  const arbiter = createApprovalArbiter()
  const abort = new AbortController()
  abort.abort()
  const disconnected = { ...consumer(), signal: abort.signal }
  assert.throws(
    () => arbiter.methods['approval.subscribe']({}, disconnected),
    { code: ERROR.UNAVAILABLE },
  )
  assert.equal(disconnected.cleanups.size, 0)
  arbiter.close()
})
