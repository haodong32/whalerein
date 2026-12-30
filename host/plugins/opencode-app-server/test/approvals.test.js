import assert from 'node:assert/strict'
import { test } from 'node:test'

import { createApprovalArbiter } from '@whalerein/app-server-kit'

import { createApprovals } from '../src/approvals.js'
import { createClient } from '../src/client.js'
import { createFakeOpenCode, createTransportClient } from './fake-opencode.js'

const TTL = 24 * 60 * 60 * 1000
const CLOCK = Date.now()

function askedPayload(overrides = {}) {
  return {
    id: 'per_1',
    sessionID: 'ses_1',
    permission: 'bash',
    patterns: ['echo hello'],
    metadata: { command: 'echo hello' },
    always: ['echo *'],
    tool: { messageID: 'msg_1', callID: 'call_1' },
    ...overrides,
  }
}

function pendingItem(approvals, sessionId) {
  const items = approvals.methods['approval.list'](sessionId === undefined ? {} : { session_id: sessionId }).items
  return items[0]
}

async function tick() {
  await new Promise(resolve => setTimeout(resolve, 0))
}

function setup() {
  const arbiter = createApprovalArbiter()
  const fake = createFakeOpenCode()
  const approvals = createApprovals({ client: createClient(fake.client, fake.state.directory), arbiter, now: () => CLOCK })
  return { arbiter, fake, approvals }
}

test('holds permission.asked as a display-safe approval item', async () => {
  const { arbiter, approvals } = setup()
  const subscriber = createTransportClient()
  arbiter.methods['approval.subscribe']({}, subscriber)
  const item = approvals.asked(askedPayload())
  assert.equal(item.approval_id, 'per_1')
  assert.equal(item.session_id, 'ses_1')
  assert.equal(item.tool_name, 'bash')
  assert.equal(item.call_id, 'call_1')
  assert.equal(item.reason, 'echo hello')
  assert.equal(item.expires_at_unix_ms, CLOCK + TTL)
  assert.equal(approvals.hasPending('ses_1'), true)
  assert.equal(approvals.hasPending('other'), false)
  const changes = subscriber.take('approval.changed')
  assert.equal(changes.length, 1)
  assert.equal(changes[0].kind, 'asked')
  assert.equal(changes[0].approval.approval_id, 'per_1')
  const held = pendingItem(approvals)
  assert.equal(held.approval_id, 'per_1')
  assert.match(held.guard, /^[a-f0-9]{32}$/)
  assert.equal(held.version, 1)
  approvals.close()
})

test('ignores malformed and duplicate permission.asked payloads', async () => {
  const { approvals } = setup()
  assert.equal(approvals.asked(null), null)
  assert.equal(approvals.asked({ id: 'per_x' }), null)
  assert.equal(approvals.asked({ sessionID: 'ses_1' }), null)
  assert.notEqual(approvals.asked(askedPayload()), null)
  assert.equal(approvals.asked(askedPayload()), null)
  approvals.close()
  assert.equal(approvals.asked(askedPayload()), null)
})

test('a remote approve decision wins before the native reply is posted', async () => {
  const { approvals, fake } = setup()
  approvals.asked(askedPayload())
  const item = pendingItem(approvals)
  const result = approvals.decide({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
  })
  assert.equal(result.outcome, 'confirmed')
  assert.equal(result.winner, 'remote')
  assert.equal(result.decision, 'approve')
  assert.equal(typeof result.settled_at_unix_ms, 'number')
  // Single-winner: the duplicate only observes the stored receipt.
  const duplicate = approvals.decide({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'reject',
  })
  assert.equal(duplicate.outcome, 'already_resolved')
  assert.equal(duplicate.winner, 'remote')
  await tick()
  assert.deepEqual(fake.state.replyCalls, [{
    path: { id: 'ses_1', permissionID: 'per_1' },
    body: { response: 'once' },
    query: { directory: '/tmp/oc' },
  }])
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('a remote reject decides with reject and posts the native reject exactly once', async () => {
  const { approvals, fake } = setup()
  approvals.asked(askedPayload({ id: 'per_2' }))
  const item = pendingItem(approvals)
  const result = approvals.decide({
    approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'reject',
  })
  assert.equal(result.outcome, 'confirmed')
  assert.equal(result.decision, 'reject')
  await tick()
  assert.deepEqual(fake.state.replyCalls[0].body, { response: 'reject' })
  approvals.close()
})

test('rejects unknown ids and mismatched guards', async () => {
  const { approvals, fake } = setup()
  approvals.asked(askedPayload())
  const item = pendingItem(approvals)
  assert.throws(
    () => approvals.decide({ approval_id: 'nope', guard: item.guard, version: 1, decision: 'approve' }),
    error => error.code === -32002,
  )
  assert.throws(
    () => approvals.decide({ approval_id: item.approval_id, guard: 'bad', version: 1, decision: 'approve' }),
    error => error.code === -32005,
  )
  await tick()
  assert.equal(fake.state.replyCalls.length, 0)
  approvals.close()
})

test('a native permission.replied from the local UI wins as winner local without a POST', async () => {
  const { arbiter, approvals, fake } = setup()
  const subscriber = createTransportClient()
  arbiter.methods['approval.subscribe']({}, subscriber)
  approvals.asked(askedPayload())
  const item = pendingItem(approvals)
  assert.equal(approvals.replied({ requestID: 'per_1', reply: 'once', sessionID: 'ses_1' }), true)
  await tick()
  const changed = subscriber.take('approval.changed')
  assert.equal(changed.length, 2)
  assert.equal(changed[1].kind, 'resolved')
  assert.equal(changed[1].winner, 'local')
  assert.equal(changed[1].decision, 'approve')
  assert.equal(fake.state.replyCalls.length, 0)
  // The kit now reports the stored receipt to a late remote decision.
  const duplicate = approvals.decide({
    approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'reject',
  })
  assert.equal(duplicate.outcome, 'already_resolved')
  assert.equal(duplicate.winner, 'local')
  approvals.close()
})

test('permission.replied for an unknown or already-settled request is ignored', async () => {
  const { approvals } = setup()
  assert.equal(approvals.replied({ requestID: 'missing', reply: 'once' }), false)
  approvals.asked(askedPayload())
  approvals.replied({ requestID: 'per_1', reply: 'reject' })
  await tick()
  assert.equal(approvals.replied({ requestID: 'per_1', reply: 'reject' }), false)
  // An unknown reply value degrades to a rejection rather than fabricating an
  // approval.
  const second = setup()
  second.approvals.asked(askedPayload({ id: 'per_9' }))
  const item = pendingItem(second.approvals)
  second.approvals.replied({ requestID: 'per_9', reply: 'mystery' })
  await tick()
  const receipt = second.approvals.decide({
    approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'approve',
  })
  assert.equal(receipt.outcome, 'already_resolved')
  assert.equal(receipt.decision, 'reject')
  second.approvals.close()
})

test('turn idle closes a pending approval as a local cancellation', async () => {
  const { arbiter, approvals, fake } = setup()
  const subscriber = createTransportClient()
  arbiter.methods['approval.subscribe']({}, subscriber)
  approvals.asked(askedPayload())
  assert.equal(approvals.closeSession('ses_1'), true)
  assert.equal(approvals.closeSession('ses_1'), false)
  await tick()
  const changed = subscriber.take('approval.changed')
  assert.equal(changed.at(-1).kind, 'cancelled')
  assert.equal(changed.at(-1).winner, 'local')
  assert.equal(fake.state.replyCalls.length, 0)
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('close cancels every held approval without posting a native reply', async () => {
  const { approvals, fake } = setup()
  approvals.asked(askedPayload({ id: 'per_a' }))
  approvals.asked(askedPayload({ id: 'per_b', sessionID: 'ses_2' }))
  const item = pendingItem(approvals)
  assert.equal(approvals.hasPending('ses_1'), true)
  approvals.close()
  assert.equal(approvals.hasPending('ses_1'), false)
  assert.equal(approvals.hasPending('ses_2'), false)
  await tick()
  assert.equal(fake.state.replyCalls.length, 0)
  const late = approvals.decide({
    approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'approve',
  })
  assert.equal(late.outcome, 'already_resolved')
  assert.equal(late.winner, null)
})

test('exposes the kit approval methods', async () => {
  const { approvals } = setup()
  const client = createTransportClient()
  assert.deepEqual(approvals.methods['approval.list']({}), { items: [] })
  const subscription = approvals.methods['approval.subscribe']({ session_id: 'ses_1' }, client)
  assert.match(subscription.subscription_id, /^[a-f0-9]{32}$/)
  assert.deepEqual(subscription.pending, [])
  approvals.asked(askedPayload())
  assert.equal(approvals.methods['approval.list']({ session_id: 'ses_1' }).items.length, 1)
  assert.deepEqual(approvals.methods['approval.unsubscribe']({ subscription_id: subscription.subscription_id }, client), { ok: true })
  approvals.close()
})

test('requires the kit hold API', () => {
  assert.throws(() => createApprovals({ client: createClient(createFakeOpenCode().client, '/tmp'), arbiter: {} }), /hold API/)
  assert.throws(() => createApprovals({ arbiter: { hold() {} } }), /OpenCode client/)
  assert.throws(() => createApprovals({ client: {}, arbiter: { hold() {} } }), /OpenCode client/)
})
