import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR } from '@whalerein/app-server-kit'

import { createWorkspaceRouter } from '../src/router.js'
import { createFakeOpenCode } from './fake-opencode.js'

test('routes session, model, and approval operations across multiple workspaces', async () => {
  const router = createWorkspaceRouter()
  const ws1 = createFakeOpenCode({ directory: '/work/alpha' })
  const ws2 = createFakeOpenCode({ directory: '/work/beta' })

  const unreg1 = router.register('/work/alpha', ws1.ctx)
  const unreg2 = router.register('/work/beta', ws2.ctx)
  assert.equal(router.size(), 2)
  assert.deepEqual(router.directories(), ['/work/alpha', '/work/beta'])
  assert.equal(router.client.directory, '/work/beta')
  assert.equal(router.client.hasDirectory('/work/alpha'), true)
  assert.equal(router.client.hasDirectory('/work/missing'), false)

  // Create in explicit cwd routes to alpha; default create routes to beta.
  const s1 = await router.client.sessionCreate({ title: 'Alpha' }, { cwd: '/work/alpha' })
  const s2 = await router.client.sessionCreate({ title: 'Beta' })
  assert.equal(ws1.state.createCalls.length, 1)
  assert.equal(ws2.state.createCalls.length, 1)

  // Aggregated sessionList returns both with accurate location.directory.
  const listed = await router.client.sessionList()
  assert.equal(listed.length, 2)
  assert.equal(listed.find(s => s.id === s1.id).location.directory, '/work/alpha')
  assert.equal(listed.find(s => s.id === s2.id).location.directory, '/work/beta')

  // Session-scoped calls route to the owning workspace.
  await router.client.sessionPrompt(s1.id, { text: 'to alpha' })
  await router.client.sessionPrompt(s2.id, { text: 'to beta' })
  await router.client.sessionContext(s1.id)
  await router.client.sessionInterrupt(s1.id)
  await router.client.sessionSwitchModel(s1.id, { providerID: 'fake', id: 'other-model' })
  await router.client.sessionSwitchAgent(s1.id, 'plan')
  await router.client.permissionList(s1.id)
  await router.client.permissionReply(s1.id, 'per_1', 'once')
  await router.client.modelList()
  await router.client.modelDefault()
  await router.client.providerList()
  await router.client.agentList()
  await router.client.agentListFor('/work/alpha')
  assert.equal(ws1.state.promptCalls.length, 1)
  assert.equal(ws2.state.promptCalls.length, 1)
  assert.equal(ws1.state.interruptCalls.length, 1)
  assert.equal(ws1.state.switchModelCalls.length, 1)
  assert.equal(ws1.state.switchAgentCalls.length, 1)
  assert.equal(ws1.state.replyCalls.length, 1)

  // Probe fallback when session is not yet cached in sessionRoutes.
  ws1.addSession({ id: 'ses_uncached', time: { created: 1, updated: 1 }, location: { directory: '/work/alpha' } })
  const found = await router.client.sessionGet('ses_uncached')
  assert.equal(found.id, 'ses_uncached')

  // Unknown session probes all workspaces and returns NOT_FOUND.
  await assert.rejects(
    router.client.sessionGet('ses_unknown'),
    error => error.code === ERROR.NOT_FOUND,
  )

  // Unknown cwd on create returns INVALID_PARAMS.
  await assert.rejects(
    router.client.sessionCreate({}, { cwd: '/work/missing' }),
    error => error.code === ERROR.INVALID_PARAMS,
  )

  // Unregistering beta falls default back to alpha; unregistering alpha leaves 0.
  unreg2()
  assert.equal(router.size(), 1)
  assert.equal(router.client.directory, '/work/alpha')
  unreg1()
  assert.equal(router.size(), 0)
  assert.deepEqual(await router.client.sessionList(), [])
  await assert.rejects(router.client.sessionGet(s1.id), error => error.code === ERROR.UNAVAILABLE)
})
