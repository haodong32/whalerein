import assert from 'node:assert/strict'
import { connect } from 'node:net'
import { mkdtemp, readdir, realpath, rm, stat } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test as nodeTest } from 'node:test'

import * as entry from '../src/index.js'
import { createAppServer } from '../src/server.js'
import { FEATURES, IMPLEMENTED_METHODS } from '../src/constants.js'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

const test = (name, fn) => nodeTest(
  name,
  { skip: process.platform === 'win32' ? 'OpenCode app server is unsupported on Windows' : false },
  fn,
)

function frameReader(socket) {
  let buffer = ''
  const pending = new Map()
  const notifications = []
  let nextId = 1
  socket.setEncoding('utf8')
  socket.on('data', chunk => {
    buffer += chunk
    for (;;) {
      const newline = buffer.indexOf('\n')
      if (newline === -1) return
      const line = buffer.slice(0, newline)
      buffer = buffer.slice(newline + 1)
      if (line.length === 0) continue
      const message = JSON.parse(line)
      if (message.id === undefined) {
        notifications.push(message)
        continue
      }
      const entry = pending.get(message.id)
      if (!entry) continue
      pending.delete(message.id)
      if (message.error) entry.reject(Object.assign(new Error(message.error.message), message.error))
      else entry.resolve(message.result)
    }
  })
  return {
    notifications,
    request(method, params = {}) {
      const id = nextId++
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject })
        socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
      })
    },
  }
}

async function withRunDirectory(fn) {
  // Keep the runtime directory short: macOS limits Unix socket paths to 104 bytes.
  const directory = await realpath(await mkdtemp(join('/tmp', 'wr-oc-unit-')))
  const previous = process.env.WHALEREIN_APP_SERVER_RUN_DIR
  process.env.WHALEREIN_APP_SERVER_RUN_DIR = directory
  try {
    return await fn(directory)
  } finally {
    if (previous === undefined) delete process.env.WHALEREIN_APP_SERVER_RUN_DIR
    else process.env.WHALEREIN_APP_SERVER_RUN_DIR = previous
    await rm(directory, { recursive: true, force: true })
  }
}

test('the entry module has exactly one default export and returns hooks', async () => {
  assert.deepEqual(Object.keys(entry), ['default'])
  assert.equal(typeof entry.default, 'function')
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const hooks = await entry.default(
    { client: fake.client, directory: fixture.directory, serverUrl: 'http://127.0.0.1:9/' },
    { transport: false, productVersion: '1.19.6', env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  )
  assert.equal(typeof hooks.event, 'function')
  assert.equal(typeof hooks.config, 'function')
  assert.equal(typeof hooks.dispose, 'function')
  assert.equal(await hooks.event({ event: { type: 'unknown.event' } }), undefined)
  assert.equal(hooks.config({ model: 'fake/fake-model' }), undefined)
  await hooks.dispose()
})

test('createAppServer validates the input and the native client', async () => {
  await assert.rejects(createAppServer(), /plugin input/)
  await assert.rejects(createAppServer({ input: { directory: '/tmp', client: null } }), /OpenCode client/)
})

test('createAppServer exposes the protocol surface and closes idempotently', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const server = await createAppServer({
    input: { client: fake.client, directory: fixture.directory, serverUrl: 'http://127.0.0.1:9/' },
    options: { transport: false, productVersion: '1.19.6', env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  })
  assert.equal(server.identity.product_version, '1.19.6')
  assert.equal(server.identity.profile, 'project')
  assert.deepEqual(server.capabilities, IMPLEMENTED_METHODS)
  assert.deepEqual(server.features, FEATURES)
  assert.equal(server.endpoint, undefined)
  assert.equal(Object.keys(server.methods).length, IMPLEMENTED_METHODS.length)
  for (const method of IMPLEMENTED_METHODS) assert.equal(typeof server.methods[method], 'function', method)
  await server.close()
  await server.close()
  await server.hooks.dispose()
  await server.hooks.event({ event: { type: 'session.idle', properties: { sessionID: 'ses_1' } } })
})

test('the event hook never throws into OpenCode', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const server = await createAppServer({
    input: { client: fake.client, directory: fixture.directory, serverUrl: 'http://127.0.0.1:9/' },
    options: { transport: false, productVersion: '1.19.6', env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  })
  const hostile = { get id() { throw new Error('hostile payload') } }
  const hostileConfig = { get model() { throw new Error('hostile config') } }
  assert.equal(server.hooks.config(hostileConfig), undefined)
  assert.equal(await server.hooks.event({ event: { type: 'session.updated', properties: { info: hostile } } }), undefined)
  assert.equal(await server.hooks.event({ event: undefined }), undefined)
  assert.equal(await server.hooks.event(), undefined)
  await server.close()
})

test('the transport serves a real JSON-RPC handshake over the unix socket', async () => {
  await withRunDirectory(async directory => {
    const fixture = await createFixture()
    const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
    fake.addSession({ id: 'ses_1', directory: fixture.directory, title: 'Transport', time: { created: 1, updated: 2 } }, [])
    const server = await createAppServer({
      input: { client: fake.client, directory: fixture.directory, serverUrl: 'http://127.0.0.1:9/' },
      options: { productVersion: '1.19.6', directory, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
    })
    assert.match(server.endpoint, /^unix:\/\//)
    const socketPath = server.endpoint.slice('unix://'.length)
    const info = await stat(socketPath)
    assert.equal(info.isSocket(), true)
    assert.equal((await readdir(directory)).filter(name => name.endsWith('.sock')).length, 1)

    const socket = connect(socketPath)
    await new Promise((resolve, reject) => {
      socket.once('connect', resolve)
      socket.once('error', reject)
    })
    const reader = frameReader(socket)
    const initialized = await reader.request('initialize', {
      protocol_version: 1,
      client: { name: 'unit-test', version: '1.0.0' },
    })
    assert.equal(initialized.product, 'opencode')
    assert.equal(initialized.display_name, 'OpenCode')
    assert.equal(initialized.projection, 'whalerein/app-server/v1')
    assert.equal(initialized.server_version, '0.1.0')
    assert.equal(initialized.product_version, '1.19.6')
    assert.equal(initialized.protocol_version, 1)
    assert.equal(initialized.profile, 'project')
    assert.deepEqual(initialized.features, FEATURES)
    assert.ok(initialized.capabilities.includes('session.list'))
    assert.ok(initialized.capabilities.includes('rpc.bulk'))
    const listing = await reader.request('session.list', {})
    assert.deepEqual(listing.items.map(item => item.session_id), ['ses_1'])
    assert.equal(listing.complete, true)
    const ping = await reader.request('ping', {})
    assert.equal(ping.ok, true)
    const unknown = await reader.request('queue.read', { session_id: 'ses_1' }).catch(error => error)
    assert.equal(unknown.code, -32001)
    const missing = await reader.request('nope.method', {}).catch(error => error)
    assert.equal(missing.code, -32601)
    socket.destroy()
    await server.close()
  })
})
