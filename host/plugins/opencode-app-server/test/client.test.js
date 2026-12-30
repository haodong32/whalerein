import assert from 'node:assert/strict'
import { test } from 'node:test'

import { classifyError, createClient, unwrapResult } from '../src/client.js'
import { ERROR, RpcError } from '@whalerein/app-server-kit'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

function statusError(status, body = {}) {
  const error = new Error('native failure')
  error.status = status
  error.body = body
  return error
}

test('unwraps SDK result tuples but keeps already-unwrapped payloads', () => {
  assert.deepEqual(unwrapResult({ data: { id: 's1' }, request: {}, response: { status: 200 } }), { id: 's1' })
  assert.deepEqual(unwrapResult([{ id: 's1' }]), [{ id: 's1' }])
  assert.deepEqual(unwrapResult({ data: 1 }), { data: 1 })
  assert.equal(unwrapResult(null), null)
})

test('classifies native failures onto the protocol error table', () => {
  assert.equal(classifyError(statusError(404)).code, ERROR.NOT_FOUND)
  assert.equal(classifyError(statusError(400)).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(statusError(422)).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(statusError(401)).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError(statusError(403)).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError(statusError(500)).code, ERROR.UNAVAILABLE)
  assert.equal(classifyError(statusError(400), { 400: ERROR.GUARD_MISMATCH }).code, ERROR.GUARD_MISMATCH)
  assert.equal(classifyError(statusError(404), { 400: ERROR.GUARD_MISMATCH }).code, ERROR.NOT_FOUND)
  assert.equal(classifyError({ cause: { status: 404 } }).code, ERROR.NOT_FOUND)
  assert.equal(classifyError({ statusCode: 400 }).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError({ response: { status: 401 } }).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError({ data: { status: 403 } }).code, ERROR.UNAUTHORIZED)
  assert.equal(classifyError({ body: { status: 422 } }).code, ERROR.INVALID_PARAMS)
  assert.equal(classifyError(new Error('network')).code, ERROR.UNAVAILABLE)
  assert.equal(classifyError(undefined).code, ERROR.UNAVAILABLE)
  const already = new RpcError(ERROR.NOT_FOUND, 'not_found')
  assert.equal(classifyError(already), already)
  assert.equal(classifyError({ status: 200 }).code, ERROR.UNAVAILABLE)
  assert.equal(classifyError({ status: 999 }).code, ERROR.UNAVAILABLE)
})

test('wraps the native client with directory scoping and error mapping', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const client = createClient(fake.client, fixture.directory)
  assert.equal(client.directory, fixture.directory)
  const sessions = await client.sessionList()
  assert.deepEqual(sessions, [])
  assert.deepEqual(await client.sessionStatus(), {})
  assert.equal((await client.pathGet()).config, fixture.configDir)
  assert.deepEqual(await client.providers(), fake.state.providers)
  assert.deepEqual(await client.configGet(), {})
  assert.deepEqual(await client.agents(), fake.state.agents)
  const created = await client.sessionCreate({})
  assert.equal(created.id, 'ses_created_1')
  await client.promptAsync(created.id, { parts: [{ type: 'text', text: 'hi' }] })
  assert.equal(fake.state.promptCalls.length, 1)
  assert.equal(fake.state.promptCalls[0].path.id, created.id)
  assert.equal(fake.state.promptCalls[0].query.directory, fixture.directory)
  assert.equal(await client.abort(created.id), true)
  const forked = await client.fork(created.id, { messageID: 'm1' })
  assert.match(forked.id, /^ses_fork_/)
  assert.equal(fake.state.forkCalls[0].body.messageID, 'm1')
  assert.equal(await client.replyPermission(created.id, 'per_1', 'once'), true)
  assert.deepEqual(fake.state.replyCalls[0].path, { id: created.id, permissionID: 'per_1' })
  assert.deepEqual(fake.state.replyCalls[0].body, { response: 'once' })
})

test('accepts SDK result tuples for success and failure', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  fake.state.tupleMode = true
  const client = createClient(fake.client, fixture.directory)
  assert.deepEqual(await client.sessionList(), [])
  assert.equal((await client.pathGet()).config, fixture.configDir)
  const failed = createClient({
    config: { async providers() { return { data: undefined, error: { name: 'BadRequest' }, request: {}, response: { status: 400 } } } },
  }, fixture.directory)
  await assert.rejects(failed.providers(), error => error.code === ERROR.INVALID_PARAMS)
})

test('maps native errors thrown by client methods', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const client = createClient(fake.client, fixture.directory)
  const missing = Object.assign(new Error('missing'), { status: 404 })
  fake.state.errors['session.messages'] = missing
  await assert.rejects(client.sessionMessages('s1'), error => error.code === ERROR.NOT_FOUND)
  fake.state.errors['session.fork'] = Object.assign(new Error('bad'), { status: 400 })
  await assert.rejects(client.fork('s1', {}), error => error.code === ERROR.GUARD_MISMATCH)
  fake.state.errors['session.abort'] = new Error('boom')
  await assert.rejects(client.abort('s1'), error => error.code === ERROR.UNAVAILABLE)
})

test('rejects a missing client or missing native APIs', async () => {
  assert.throws(() => createClient(null, '/tmp'), /requires an OpenCode client/)
  assert.throws(() => createClient('nope', '/tmp'), /requires an OpenCode client/)
  const client = createClient({}, '/tmp')
  await assert.rejects(client.pathGet(), /path\.get/)
  await assert.rejects(client.sessionList(), /session\.list/)
  await assert.rejects(client.sessionStatus(), /session\.status/)
  await assert.rejects(client.sessionMessages('s'), /session\.messages/)
  await assert.rejects(client.sessionCreate({}), /session\.create/)
  await assert.rejects(client.promptAsync('s', {}), /session\.promptAsync/)
  await assert.rejects(client.abort('s'), /session\.abort/)
  await assert.rejects(client.fork('s', {}), /session\.fork/)
  await assert.rejects(client.replyPermission('s', 'p', 'once'), /permission reply/)
  await assert.rejects(client.providers(), /config\.providers/)
  await assert.rejects(client.configGet(), /config\.get/)
  await assert.rejects(client.agents(), /app\.agents/)
})

test('omits the directory query when no directory is known', async () => {
  const calls = []
  const raw = {
    session: {
      async list(options) { calls.push(options); return [] },
    },
  }
  const client = createClient(raw)
  assert.deepEqual(await client.sessionList(), [])
  assert.deepEqual(calls[0], {})
})
