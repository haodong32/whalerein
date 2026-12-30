import assert from 'node:assert/strict'
import { mkdir, mkdtemp, realpath, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { join } from 'node:path'
import { test } from 'node:test'

import plugin from '../src/index.js'
import { PLUGIN_ID } from '../src/constants.js'
import { createAppServer } from '../src/server.js'
import { createFakeOpenCode, createFixture } from './fake-opencode.js'

function connectRpc(socketPath) {
  return new Promise((resolve, reject) => {
    const socket = createConnection(socketPath)
    let buffer = ''
    let nextId = 1
    const pending = new Map()
    const notifications = []
    socket.on('error', reject)
    socket.on('connect', () => {
      resolve({
        notifications,
        call(method, params = {}) {
          const id = nextId++
          return new Promise((res, rej) => {
            pending.set(id, { res, rej })
            socket.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
          })
        },
        close() { socket.destroy() },
      })
    })
    socket.on('data', chunk => {
      buffer += chunk.toString('utf8')
      let newline
      while ((newline = buffer.indexOf('\n')) !== -1) {
        const line = buffer.slice(0, newline)
        buffer = buffer.slice(newline + 1)
        if (!line.trim()) continue
        const msg = JSON.parse(line)
        if (msg.id !== undefined && pending.has(msg.id)) {
          const { res, rej } = pending.get(msg.id)
          pending.delete(msg.id)
          if (msg.error) rej(msg.error)
          else res(msg.result)
        } else if (msg.method) {
          notifications.push(msg)
        }
      }
    })
  })
}

test('default export matches OpenCode v2 plugin definition and cleans up on dispose', async () => {
  assert.equal(plugin.id, PLUGIN_ID)
  assert.equal(typeof plugin.setup, 'function')
  const fixture = await createFixture()
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-srv-'))
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const dispose = await plugin.setup(fake.ctx, {
    directory: runDir,
    env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
  })
  assert.equal(typeof dispose, 'function')
  await dispose()
  await rm(runDir, { recursive: true, force: true })
})

test('starts transport, pumps ctx.event.subscribe(), and closes cleanly', async () => {
  const fixture = await createFixture()
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-srv-'))
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const server = await createAppServer({
    ctx: fake.ctx,
    options: {
      directory: runDir,
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
    },
  })
  const sockPath = server.endpoint.replace(/^unix:\/\//, '')
  const rpc = await connectRpc(sockPath)
  try {
    const init = await rpc.call('initialize', {
      protocol_version: 1,
      client: { name: 'test', version: '0.1.0' },
    })
    assert.equal(init.product, 'opencode')
    assert.equal(init.product_version, '2.7.0')
    assert.equal(init.projection, 'whalerein/app-server/v1')
    assert.ok(init.capabilities.includes('session.list'))
    assert.ok(!init.capabilities.includes('session.fork'))

    const created = await rpc.call('session.create', { expected_incarnation_id: init.incarnation_id })
    const watched = await rpc.call('session.watch', { session_id: created.session_id })
    assert.ok(watched.watch_id)

    // Push live events through ctx.event.subscribe() async iterator.
    fake.pushEvent({ type: 'session.execution.started', data: { sessionID: created.session_id } })
    fake.pushEvent({
      type: 'session.text.delta',
      data: { sessionID: created.session_id, assistantMessageID: 'm_a1', ordinal: 0, delta: 'hello' },
    })
    await new Promise(resolve => setTimeout(resolve, 40))
    const methods = rpc.notifications.map(n => n.method)
    assert.ok(methods.includes('run_phase'))
    assert.ok(methods.includes('live.started'))
    assert.ok(methods.includes('live.delta'))

    // Known-but-unimplemented method returns unsupported_capability.
    await assert.rejects(
      rpc.call('session.fork', { session_id: created.session_id, expected_incarnation_id: init.incarnation_id }),
      error => error.message === 'unsupported_capability',
    )
  } finally {
    rpc.close()
    await server.close()
    await rm(runDir, { recursive: true, force: true })
  }
})

test('rejects missing ctx', async () => {
  await assert.rejects(createAppServer({}), /OpenCode v2 plugin context/)
})
