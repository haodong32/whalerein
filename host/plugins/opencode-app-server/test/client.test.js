import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR, RpcError } from '@whalerein/app-server-kit'

import { classifyError, createClient } from '../src/client.js'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

function statusError(status, body = {}) {
  const error = new Error('native failure')
  error.status = status
  error.body = body
  return error
}

test('classifies native failures onto the protocol error table', () => {
  assert.equal(classifyError(statusError(404)).code, ERROR.NOT_FOUND)
  assert.equal(classifyError(statusError(400)).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(statusError(422)).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(statusError(401)).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError(statusError(403)).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError(statusError(500)).code, ERROR.UNAVAILABLE)
  assert.equal(classifyError(statusError(400), { 400: ERROR.GUARD_MISMATCH }).code, ERROR.GUARD_MISMATCH)
  assert.equal(classifyError({ cause: { status: 404 } }).code, ERROR.NOT_FOUND)
  assert.equal(classifyError({ statusCode: 400 }).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError({ response: { status: 401 } }).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError({ data: { status: 403 } }).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError({ body: { status: 422 } }).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(new Error('Permission request not found: p1')).code, ERROR.NOT_FOUND)
  assert.equal(classifyError(new Error('SchemaError: Missing key at ["sessionID"]')).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(new Error('network')).code, ERROR.UNAVAILABLE)
  assert.equal(classifyError(undefined).code, ERROR.UNAVAILABLE)
  const already = new RpcError(ERROR.NOT_FOUND, 'not_found')
  assert.equal(classifyError(already), already)
})

test('wraps the OpenCode v2 plugin context and paginates session.list', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const client = createClient(fake.ctx, fixture.directory)
  assert.equal(client.directory, fixture.directory)
  assert.deepEqual(await client.sessionList(), [])
  assert.deepEqual(await client.modelList(), fake.state.models)
  assert.deepEqual(await client.modelDefault(), fake.state.defaultModel)
  assert.deepEqual(await client.providerList(), fake.state.providers)
  assert.deepEqual(await client.agentList(), fake.state.agents)

  const created = await client.sessionCreate({})
  assert.equal(created.id, 'ses_created_1')
  assert.equal((await client.sessionGet(created.id)).id, created.id)
  assert.deepEqual(await client.sessionContext(created.id), [])
  await client.sessionPrompt(created.id, { text: 'hi' })
  assert.equal(fake.state.promptCalls.length, 1)
  assert.equal(fake.state.promptCalls[0].sessionID, created.id)
  await client.sessionInterrupt(created.id)
  assert.deepEqual(fake.state.interruptCalls, [created.id])
  await client.sessionSwitchModel(created.id, { providerID: 'fake', id: 'other-model' })
  assert.deepEqual(fake.state.switchModelCalls[0].model, { providerID: 'fake', id: 'other-model' })
  await client.sessionSwitchAgent(created.id, 'plan')
  assert.equal(fake.state.switchAgentCalls[0].agent, 'plan')
  assert.deepEqual(await client.permissionList(created.id), [])
  await client.permissionReply(created.id, 'per_1', 'once')
  assert.deepEqual(fake.state.replyCalls[0], { sessionID: created.id, requestID: 'per_1', decision: 'once' })
  const stream = await client.eventSubscribe()
  assert.equal(typeof stream[Symbol.asyncIterator], 'function')
})

test('paginates multi-page session.list responses and handles array fallback', async () => {
  const calls = []
  const paged = createClient({
    session: {
      async list(arg) {
        calls.push(arg)
        if (!arg?.cursor) return { data: [{ id: 's1' }], cursor: { previous: null, next: 'c2' } }
        return { data: [{ id: 's2' }], cursor: { previous: 'c1', next: null } }
      },
    },
  }, '/tmp')
  assert.deepEqual((await paged.sessionList()).map(s => s.id), ['s1', 's2'])
  assert.equal(calls.length, 2)

  const flat = createClient({ session: { async list() { return [{ id: 's3' }] } } }, '/tmp')
  assert.deepEqual((await flat.sessionList()).map(s => s.id), ['s3'])
})

test('maps native errors and rejects missing context or methods', async () => {
  assert.throws(() => createClient(null, '/tmp'), /OpenCode v2 plugin context/)
  assert.throws(() => createClient('nope', '/tmp'), /OpenCode v2 plugin context/)
  const client = createClient({}, '/tmp')
  await assert.rejects(client.sessionList(), /session\.list/)
  await assert.rejects(client.sessionGet('s'), /session\.get/)
  await assert.rejects(client.sessionContext('s'), /session\.context/)
  await assert.rejects(client.sessionCreate({}), /session\.create/)
  await assert.rejects(client.sessionPrompt('s', {}), /session\.prompt/)
  await assert.rejects(client.sessionInterrupt('s'), /session\.interrupt/)
  await assert.rejects(client.sessionSwitchModel('s', {}), /session\.switchModel/)
  await assert.rejects(client.sessionSwitchAgent('s', 'build'), /session\.switchAgent/)
  await assert.rejects(client.permissionList('s'), /permission\.list/)
  await assert.rejects(client.permissionReply('s', 'p', 'once'), /permission\.reply/)
  await assert.rejects(client.modelList(), /model\.list/)
  await assert.rejects(client.modelDefault(), /model\.default/)
  await assert.rejects(client.providerList(), /provider\.list/)
  await assert.rejects(client.agentList(), /agent\.list/)
  await assert.rejects(client.eventSubscribe(), /event\.subscribe/)
})
