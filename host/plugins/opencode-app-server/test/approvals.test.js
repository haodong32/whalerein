import assert from 'node:assert/strict'
import { test } from 'node:test'

import { createApprovalArbiter, ERROR } from '@whalerein/app-server-kit'

import { createApprovals } from '../src/approvals.js'
import { createClient } from '../src/client.js'
import { createFakeOpenCode, createTransportClient } from './fake-opencode.js'

const tick = () => new Promise(resolve => setTimeout(resolve, 0))

function makePermission(overrides = {}) {
  return {
    id: 'per_1',
    sessionID: 'ses_1',
    action: 'bash',
    resources: ['git status'],
    source: { type: 'tool', messageID: 'msg_1', id: 'call_1' },
    ...overrides,
  }
}

test('holds permission.asked items, hydrates from permission.list, and maps remote decisions', async () => {
  const fake = createFakeOpenCode()
  fake.state.permissions.set('ses_1', [makePermission({ id: 'per_0', resources: ['ls'] })])
  const client = createClient(fake.ctx, '/tmp/oc')
  const arbiter = createApprovalArbiter()
  const approvals = createApprovals({ client, arbiter })
  const transport = createTransportClient()

  assert.equal(await approvals.hydrate('ses_1'), 1)
  assert.equal(await approvals.hydrate('ses_1'), 0)

  approvals.methods['approval.subscribe']({}, transport)
  const item = approvals.asked(makePermission())
  assert.equal(item.approval_id, 'per_1')
  assert.equal(item.tool_name, 'bash')
  assert.equal(item.call_id, 'call_1')
  assert.equal(item.reason, 'git status')
  assert.equal(approvals.asked(makePermission()), null)
  assert.equal(approvals.hasPending('ses_1'), true)

  const list = approvals.methods['approval.list']({ session_id: 'ses_1' })
  assert.equal(list.items.length, 2)
  const per1 = list.items.find(i => i.approval_id === 'per_1')
  const decision = await approvals.decide({
    approval_id: per1.approval_id,
    decision: 'approve',
    guard: per1.guard,
    version: per1.version,
  })
  assert.equal(decision.outcome, 'confirmed')
  assert.deepEqual(fake.state.replyCalls, [{ sessionID: 'ses_1', requestID: 'per_1', decision: 'once' }])

  // Late permission.replied after remote win is ignored.
  assert.equal(approvals.replied({ sessionID: 'ses_1', requestID: 'per_1', reply: 'once' }), false)

  // Reject maps cleanly to `reject`.
  const per0 = list.items.find(i => i.approval_id === 'per_0')
  await approvals.decide({ approval_id: per0.approval_id, decision: 'reject', guard: per0.guard, version: per0.version })
  assert.deepEqual(fake.state.replyCalls[1], { sessionID: 'ses_1', requestID: 'per_0', decision: 'reject' })
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('local permission.replied wins without posting a second native reply', async () => {
  const fake = createFakeOpenCode()
  const client = createClient(fake.ctx, '/tmp/oc')
  const arbiter = createApprovalArbiter()
  const approvals = createApprovals({ client, arbiter })

  approvals.asked(makePermission({ id: 'per_local' }))
  assert.equal(approvals.replied({ sessionID: 'ses_1', requestID: 'per_local', reply: 'once' }), true)
  assert.equal(approvals.replied({ sessionID: 'ses_1', requestID: 'per_local', reply: 'once' }), false)
  await tick()
  assert.equal(fake.state.replyCalls.length, 0)
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('closeSession cancels pending approvals for that session only and handles capacity limit', async () => {
  const fake = createFakeOpenCode()
  const client = createClient(fake.ctx, '/tmp/oc')
  const arbiter = createApprovalArbiter({ maxPending: 2 })
  const approvals = createApprovals({ client, arbiter })

  assert.ok(approvals.asked(makePermission({ id: 'per_a', sessionID: 'ses_1' })))
  assert.ok(approvals.asked(makePermission({ id: 'per_b', sessionID: 'ses_2' })))
  assert.equal(approvals.asked(makePermission({ id: 'per_c', sessionID: 'ses_1' })), null)
  assert.equal(approvals.asked({ id: '', sessionID: 'ses_1' }), null)

  assert.equal(approvals.closeSession('ses_1'), true)
  assert.equal(approvals.closeSession('ses_1'), false)
  await tick()
  assert.equal(approvals.hasPending('ses_1'), false)
  assert.equal(approvals.hasPending('ses_2'), true)
  assert.equal(fake.state.replyCalls.length, 0)
  approvals.close()
})

test('rejects invalid constructor dependencies and handles hydrate failure gracefully', async () => {
  assert.throws(() => createApprovals({}), /kit arbiter hold API/)
  assert.throws(() => createApprovals({ arbiter: createApprovalArbiter() }), /OpenCode client/)
  const fake = createFakeOpenCode()
  fake.state.errors['permission.list'] = new Error('boom')
  const approvals = createApprovals({ client: createClient(fake.ctx, '/tmp'), arbiter: createApprovalArbiter() })
  assert.equal(await approvals.hydrate('ses_1'), 0)
  assert.equal(await approvals.hydrate(''), 0)
  approvals.close()
  assert.equal(typeof ERROR.NOT_FOUND, 'number')
})

test('hydrate retires held approvals absent from a successful native permission.list snapshot', async () => {
  const fake = createFakeOpenCode()
  const client = createClient(fake.ctx, '/tmp/oc')
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  fake.state.permissions.set('ses_1', [makePermission({ id: 'per_1' })])

  assert.ok(approvals.asked(makePermission({ id: 'per_1' })))
  assert.equal(approvals.hasPending('ses_1'), true)
  assert.equal(approvals.methods['approval.list']({ session_id: 'ses_1' }).items.length, 1)

  // The native UI resolves the permission without a delivered permission.replied event.
  fake.state.permissions.set('ses_1', [])
  assert.equal(await approvals.hydrate('ses_1'), 0)
  assert.equal(approvals.hasPending('ses_1'), false)
  assert.deepEqual(approvals.methods['approval.list']({ session_id: 'ses_1' }).items, [])
  await tick()
  assert.deepEqual(fake.state.replyCalls, [], 'retiring a natively resolved approval must not post a native reply')
  approvals.close()
})

test('hydrate keeps held approvals when the native permission.list snapshot fails or is malformed', async () => {
  let mode = 'throw'
  const fake = createFakeOpenCode()
  const client = createClient({
    permission: {
      async list() {
        if (mode === 'throw') throw new Error('permission list offline')
        return { data: 'not-an-array' }
      },
      async reply() {},
    },
  }, '/tmp/oc')
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  approvals.asked(makePermission({ id: 'per_keep' }))

  assert.equal(await approvals.hydrate('ses_1'), 0)
  assert.equal(approvals.hasPending('ses_1'), true)
  assert.deepEqual(approvals.methods['approval.list']({ session_id: 'ses_1' }).items.map(item => item.approval_id), ['per_keep'])

  mode = 'malformed'
  assert.equal(await approvals.hydrate('ses_1'), 0)
  assert.equal(approvals.hasPending('ses_1'), true)
  assert.deepEqual(approvals.methods['approval.list']({ session_id: 'ses_1' }).items.map(item => item.approval_id), ['per_keep'])
  await tick()
  assert.deepEqual(fake.state.replyCalls, [])
  approvals.close()
})

test('hydrate retires only the pre-await snapshot and preserves an approval asked while permission.list is in flight', async () => {
  let markStarted
  let releaseList
  const started = new Promise(resolve => { markStarted = resolve })
  const gate = new Promise(resolve => { releaseList = resolve })
  const client = {
    async permissionList() {
      markStarted()
      await gate
      // Snapshot was taken before per_2 was asked natively and while per_1 was
      // already gone natively.
      return []
    },
    async permissionReply() {},
  }
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  const first = approvals.asked(makePermission({ id: 'per_1' }))
  assert.ok(first)

  const hydrating = approvals.hydrate('ses_1')
  await started
  const concurrent = approvals.asked(makePermission({ id: 'per_2' }))
  assert.ok(concurrent)
  releaseList()
  await hydrating

  const ids = approvals.methods['approval.list']({ session_id: 'ses_1' }).items.map(item => item.approval_id)
  assert.deepEqual(ids, ['per_2'], 'stale pre-await approval retires while the concurrent event is preserved')
  assert.equal(approvals.hasPending('ses_1'), true)
  approvals.close()
})

test('decide does not confirm when native permissionReply rejects and keeps the approval pending', async () => {
  const client = {
    async permissionReply() {
      throw new Error('native permission reply failed')
    },
  }
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  approvals.asked(makePermission({ id: 'per_fail' }))
  const [item] = approvals.methods['approval.list']({ session_id: 'ses_1' }).items

  await assert.rejects(
    async () => approvals.decide({
      approval_id: item.approval_id,
      guard: item.guard,
      version: item.version,
      decision: 'approve',
    }),
    { code: ERROR.UNAVAILABLE },
  )
  assert.equal(approvals.hasPending('ses_1'), true, 'failed native reply must not settle the approval')
  approvals.close()
})

test('decide fences concurrent calls, allows retry after failure, and preserves guard checks before native reply', async () => {
  let replyCount = 0
  let shouldFail = true
  let startedReply
  let releaseReply
  const replyStarted = new Promise(resolve => { startedReply = resolve })
  const replyGate = new Promise(resolve => { releaseReply = resolve })
  const client = {
    async permissionReply() {
      replyCount += 1
      if (shouldFail) throw new Error('transient error')
      startedReply()
      await replyGate
    },
  }
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  approvals.asked(makePermission({ id: 'per_fence' }))
  const [item] = approvals.methods['approval.list']({ session_id: 'ses_1' }).items

  // Invalid decision and guard mismatch fail before invoking permissionReply.
  await assert.rejects(
    () => approvals.decide({ approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'invalid' }),
    { code: ERROR.INVALID_PARAMS },
  )
  await assert.rejects(
    () => approvals.decide({ approval_id: item.approval_id, guard: 'wrong', version: item.version, decision: 'approve' }),
    { code: ERROR.GUARD_MISMATCH },
  )
  assert.equal(replyCount, 0)

  // First attempt fails -> approval remains pending and inFlight is cleared.
  await assert.rejects(
    () => approvals.decide({ approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'approve' }),
    { code: ERROR.UNAVAILABLE },
  )
  assert.equal(replyCount, 1)
  assert.equal(approvals.hasPending('ses_1'), true)

  // Retry succeeds; a concurrent second call while in-flight awaits the first without a duplicate native reply.
  shouldFail = false
  const first = approvals.decide({ approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'approve' })
  await replyStarted
  const secondPromise = approvals.decide({ approval_id: item.approval_id, guard: item.guard, version: item.version, decision: 'approve' })
  await tick()
  assert.equal(replyCount, 2)
  releaseReply()
  const [confirmed, second] = await Promise.all([first, secondPromise])
  assert.equal(confirmed.outcome, 'confirmed')
  assert.equal(second.outcome, 'already_resolved')
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('replied and hydrate arriving while permissionReply is in flight do not settle as local', async () => {
  let startedReply
  let releaseReply
  const replyStarted = new Promise(resolve => { startedReply = resolve })
  const replyGate = new Promise(resolve => { releaseReply = resolve })
  const client = {
    async permissionList() {
      return []
    },
    async permissionReply() {
      startedReply()
      await replyGate
    },
  }
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  approvals.asked(makePermission({ id: 'per_race' }))
  const [item] = approvals.methods['approval.list']({ session_id: 'ses_1' }).items

  const deciding = approvals.decide({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
  })
  await replyStarted

  // Both SSE permission.replied and hydrate() arrive before permissionReply resolves.
  assert.equal(approvals.replied({ sessionID: 'ses_1', requestID: 'per_race', reply: 'once' }), false)
  assert.equal(await approvals.hydrate('ses_1'), 0)

  releaseReply()
  const result = await deciding
  assert.equal(result.outcome, 'confirmed', 'remote decide must still confirm instead of already_resolved/local')
  assert.equal(approvals.hasPending('ses_1'), false)
  approvals.close()
})

test('concurrent decide awaits in-flight permissionReply and does not return premature already_resolved when native reply rejects', async () => {
  let startedReply
  let releaseReply
  const replyStarted = new Promise(resolve => { startedReply = resolve })
  const replyGate = new Promise(resolve => { releaseReply = resolve })
  const client = {
    async permissionReply() {
      startedReply()
      await replyGate
      throw new Error('upstream 503')
    },
  }
  const arbiter = createApprovalArbiter({ ttlMs: 60_000 })
  const approvals = createApprovals({ client, arbiter })
  approvals.asked(makePermission({ id: 'per_concurrent_fail' }))
  const [item] = approvals.methods['approval.list']({ session_id: 'ses_1' }).items

  const first = approvals.decide({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
  })
  await replyStarted

  let secondSettledEarly = false
  const second = approvals.decide({
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
  }).then(
    val => { secondSettledEarly = true; return val },
    err => { secondSettledEarly = true; throw err },
  )
  await tick()
  assert.equal(secondSettledEarly, false, 'concurrent decide must await the in-flight permissionReply')

  releaseReply()
  await assert.rejects(() => first, { code: ERROR.UNAVAILABLE })
  await assert.rejects(() => second, { code: ERROR.UNAVAILABLE })
  assert.equal(approvals.hasPending('ses_1'), true)
  approvals.close()
})
