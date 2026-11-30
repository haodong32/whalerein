import assert from 'node:assert/strict'
import test from 'node:test'

import { createArbiter, decisionOf, outcomeOf } from '../src/arbiter.js'

function arbiter(options = {}) {
  let counter = 0
  return createArbiter({
    instanceId: 'inst-1',
    randomId: () => `id-${(counter += 1)}`,
    ...options,
  })
}

const request = {
  sessionId: 'session-1',
  toolName: 'bash',
  callId: 'call-1',
  reason: 'needs network',
}

test('local answerer wins and the phone cannot claim success', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, Promise.resolve('allowed-once'))
  const result = await raced
  assert.equal(result.outcome, 'allowed-once')
  assert.equal(result.receipt.winner, 'local')
  const phone = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  assert.equal(phone.outcome, 'already_resolved')
  assert.equal(phone.receipt.winner, 'local')
  assert.equal(a.size(), 0)
})

test('phone decision wins while the local answerer is still pending', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  let release
  const local = new Promise((resolve) => {
    release = resolve
  })
  const raced = a.race(entry, local)
  const decision = a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'reject',
  })
  const result = await raced
  assert.equal(result.outcome, 'rejected')
  assert.equal(result.receipt.winner, 'phone')
  const receipt = await decision
  assert.equal(receipt.outcome, 'confirmed')
  assert.equal(receipt.receipt.decision, 'reject')
  release('allowed-once')
  assert.equal(a.size(), 0)
})

test('same decision from phone and local still settles once', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, Promise.resolve('allowed-once'))
  const [result, receipt] = await Promise.all([
    raced,
    a.decide({
      nativeId: entry.notice.native_id,
      guard: entry.notice.native_guard,
      version: 1,
      decision: 'approve',
    }),
  ])
  // A genuine tie is settled by the first promise the arbiter observes; the
  // loser must not claim it won.
  assert.ok(['local', 'phone'].includes(result.receipt.winner))
  if (result.receipt.winner === 'local') {
    assert.equal(receipt.outcome, 'already_resolved')
    assert.equal(receipt.receipt.winner, 'local')
  } else {
    assert.equal(receipt.outcome, 'confirmed')
    assert.equal(receipt.receipt.winner, 'phone')
  }
  assert.equal(a.size(), 0)
})

test('opposing decisions: the first settlement wins', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, Promise.resolve('rejected'))
  await raced
  const phone = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  assert.equal(phone.outcome, 'already_resolved')
  assert.equal(phone.receipt.decision, 'reject')
})

test('duplicate phone commands return the original receipt and never resolve twice', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, new Promise(() => {}))
  const first = a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  await raced
  const [one, two] = await Promise.all([
    first,
    a.decide({
      nativeId: entry.notice.native_id,
      guard: entry.notice.native_guard,
      version: 1,
      decision: 'approve',
    }),
  ])
  assert.equal(one.outcome, 'confirmed')
  assert.equal(two.outcome, 'already_resolved')
  assert.equal(two.receipt.receipt_id, one.receipt.receipt_id)
  assert.equal(two.receipt.winner, 'phone')
})

test('a wrong guard or version never settles the request', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, new Promise(() => {}))
  const wrongGuard = await a.decide({
    nativeId: entry.notice.native_id,
    guard: '0'.repeat(64),
    version: 1,
    decision: 'approve',
  })
  assert.equal(wrongGuard.outcome, 'guard_changed')
  const wrongVersion = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 9,
    decision: 'approve',
  })
  assert.equal(wrongVersion.outcome, 'guard_changed')
  assert.equal(a.size(), 1)
  a.cancel(entry.notice.native_id)
  await raced
})

test('expiry refuses a late phone decision but lets the local answerer finish', async () => {
  let clock = 1000
  const a = arbiter({ now: () => clock, ttlMs: 100 })
  const entry = a.begin(request)
  let release
  const local = new Promise((resolve) => {
    release = resolve
  })
  const raced = a.race(entry, local)
  clock = 1200
  const late = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  assert.equal(late.outcome, 'expired')
  release('rejected')
  const result = await raced
  assert.equal(result.receipt.winner, 'local')
  assert.equal(result.receipt.decision, 'reject')
})

test('no local answerer and no phone decision fails closed as unavailable', async () => {
  let clock = 0
  const a = arbiter({ now: () => clock, ttlMs: 50 })
  const entry = a.begin(request)
  const raced = a.race(entry, Promise.reject(new Error('no answerer')))
  // Advance only after the local rejection has been observed.
  await new Promise((resolve) => setImmediate(resolve))
  clock = 100
  const result = await raced
  assert.equal(result.outcome, 'unavailable')
  assert.equal(result.receipt.winner, 'local')
})

test('cancellation settles unavailable and is idempotent', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, new Promise(() => {}))
  const receipt = a.cancel(entry.notice.native_id)
  assert.equal(receipt.winner, 'local')
  const result = await raced
  assert.equal(result.outcome, 'cancelled')
  assert.equal(a.cancel('missing'), null)
  assert.equal(a.cancel(entry.notice.native_id), null)
})

test('closed arbiter releases every pending approval as unavailable', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, new Promise(() => {}))
  a.close()
  const result = await raced
  assert.equal(result.outcome, 'unavailable')
  assert.equal(a.size(), 0)
})

test('audit identity is carried into every receipt', async () => {
  const a = arbiter()
  const entry = a.begin({ ...request, auditId: 'audit-9' })
  assert.equal(entry.notice.native_id.length > 0, true)
  const raced = a.race(entry, Promise.resolve('allowed-once'))
  const result = await raced
  assert.equal(result.receipt.audit_id, 'audit-9')
})

test('outcome helpers map decisions both ways', () => {
  assert.equal(outcomeOf('approve'), 'allowed-once')
  assert.equal(outcomeOf('reject'), 'rejected')
  assert.equal(decisionOf('allowed-once'), 'approve')
  assert.equal(decisionOf('rejected'), 'reject')
})
test('a decision for an unknown request stays unknown', async () => {
  const a = arbiter()
  const result = await a.decide({
    nativeId: 'missing',
    guard: '0'.repeat(64),
    version: 1,
    decision: 'approve',
  })
  assert.equal(result.outcome, 'unknown')
})

test('a second phone decision while the first is pending is a duplicate', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const raced = a.race(entry, new Promise(() => {}))
  const first = a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  const second = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'reject',
  })
  assert.equal(second.outcome, 'already_resolved')
  assert.equal(second.receipt.winner, 'duplicate')
  await raced
  assert.equal((await first).outcome, 'confirmed')
})

test('a phone decision that loses to a cancellation reports already_resolved', async () => {
  const a = arbiter()
  const entry = a.begin(request)
  const decision = a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  const receipt = a.cancel(entry.notice.native_id)
  assert.equal(receipt.winner, 'local')
  const result = await decision
  assert.equal(result.outcome, 'already_resolved')
  assert.equal(result.receipt.winner, 'local')
})

test('phone expiry is observed while the local answerer is still pending', async () => {
  const a = arbiter({ ttlMs: 5 })
  const entry = a.begin(request)
  let release
  const local = new Promise((resolve) => {
    release = resolve
  })
  const raced = a.race(entry, local)
  await new Promise((resolve) => setTimeout(resolve, 20))
  const late = await a.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  assert.equal(late.outcome, 'expired')
  release('allowed-once')
  const result = await raced
  assert.equal(result.receipt.winner, 'local')
})

test('recent receipts are evicted after the bounded history', async () => {
  const a = arbiter()
  const ids = []
  for (let index = 0; index < 70; index += 1) {
    const entry = a.begin({ ...request, callId: `c${index}` })
    ids.push(entry.notice.native_id)
    void a.race(entry, Promise.resolve('allowed-once'))
  }
  await new Promise((resolve) => setImmediate(resolve))
  // The first receipts fell out of the bounded history, so they are unknown.
  const old = await a.decide({ nativeId: ids[0], guard: 'g', version: 1, decision: 'approve' })
  assert.equal(old.outcome, 'unknown')
})

test('the default receipt id generator produces opaque ids', async () => {
  const a = createArbiter({ instanceId: 'inst-default' })
  const entry = a.begin(request)
  const result = await a.race(entry, Promise.resolve('allowed-once'))
  assert.equal(typeof result.receipt.receipt_id, 'string')
  assert.ok(result.receipt.receipt_id.length >= 16)
})
