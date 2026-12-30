import assert from 'node:assert/strict'
import { mkdir, mkdtemp, readdir, realpath, rm } from 'node:fs/promises'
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

test('default export shares one singleton socket across multiple workspaces and closes on last dispose', async () => {
  assert.equal(plugin.id, PLUGIN_ID)
  assert.equal(typeof plugin.setup, 'function')
  const fixture = await createFixture()
  const ws2Dir = join(fixture.root, 'project-2')
  await mkdir(ws2Dir, { recursive: true })
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-srv-'))
  const fake1 = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const fake2 = createFakeOpenCode({ directory: ws2Dir, configDir: fixture.configDir })
  const opts = { directory: runDir, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } }

  const dispose1 = await plugin.setup(fake1.ctx, opts)
  const dispose2 = await plugin.setup(fake2.ctx, opts)
  const socks = (await readdir(runDir)).filter(f => f.endsWith('.sock'))
  assert.equal(socks.length, 1, 'multiple workspaces share one Unix socket')

  const rpc = await connectRpc(join(runDir, socks[0]))
  try {
    const init = await rpc.call('initialize', {
      protocol_version: 1,
      client: { name: 'test', version: '0.1.0' },
    })
    assert.equal(init.profile, 'Local')
    const s1 = await rpc.call('session.create', {
      cwd: fixture.directory,
      expected_incarnation_id: init.incarnation_id,
    })
    const s2 = await rpc.call('session.create', {
      cwd: ws2Dir,
      expected_incarnation_id: init.incarnation_id,
    })
    const listed = await rpc.call('session.list')
    assert.equal(listed.items.length, 2)
    assert.equal(listed.items.find(i => i.session_id === s1.session_id).cwd, fixture.directory)
    assert.equal(listed.items.find(i => i.session_id === s2.session_id).cwd, ws2Dir)
  } finally {
    rpc.close()
  }

  // Disposing first workspace keeps the server alive for the second.
  await dispose1()
  // Disposing last workspace closes the singleton server cleanly.
  await dispose2()
  await rm(runDir, { recursive: true, force: true })
})

test('starts transport, pumps and deduplicates ctx.event.subscribe(), and closes cleanly', async () => {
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
    assert.equal(init.profile, 'Local')
    assert.equal(init.product_version, '2.7.0')
    assert.equal(init.projection, 'whalerein/app-server/v1')
    assert.ok(init.capabilities.includes('session.list'))
    assert.ok(!init.capabilities.includes('session.fork'))

    const created = await rpc.call('session.create', { expected_incarnation_id: init.incarnation_id })
    const watched = await rpc.call('session.watch', { session_id: created.session_id })
    assert.ok(watched.watch_id)

    // Duplicate event.id is deduplicated; foreign location events are ignored
    // WITHOUT poisoning seenEvents for the owning workspace.
    fake.pushEvent({ id: 'ev_1', type: 'session.execution.started', data: { sessionID: created.session_id } })
    fake.pushEvent({ id: 'ev_2', type: 'session.text.delta', data: { sessionID: created.session_id, assistantMessageID: 'm_a1', ordinal: 0, delta: 'hello' } })
    fake.pushEvent({ id: 'ev_2', type: 'session.text.delta', data: { sessionID: created.session_id, assistantMessageID: 'm_a1', ordinal: 0, delta: 'hello' } })
    await server.handleEvent({ id: 'ev_3', type: 'session.text.delta', location: { directory: fixture.directory }, data: { sessionID: created.session_id, assistantMessageID: 'm_a1', ordinal: 0, delta: ' world' } }, '/other')
    fake.pushEvent({ id: 'ev_3', type: 'session.text.delta', location: { directory: fixture.directory }, data: { sessionID: created.session_id, assistantMessageID: 'm_a1', ordinal: 0, delta: ' world' } })
    await new Promise(resolve => setTimeout(resolve, 40))
    const deltas = rpc.notifications.filter(n => n.method === 'live.delta')
    assert.equal(deltas.length, 2)
    assert.equal(deltas[0].params.text, 'hello')
    assert.equal(deltas[1].params.text, ' world')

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

test('replaces stale singleton host when plugin module generation changes on hot-reload', async () => {
  const fixture = await createFixture()
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-reload-'))
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const slotKey = Symbol.for('whalerein.opencode.appServerHost')
  let staleClosed = false
  globalThis[slotKey] = {
    host: {
      async close() { staleClosed = true },
    },
    pending: null,
    generation: 'stale-generation',
  }

  const dispose = await plugin.setup(fake.ctx, {
    directory: runDir,
    env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
  })
  try {
    assert.equal(staleClosed, true, 'stale singleton host is closed on generation mismatch')
    assert.notEqual(globalThis[slotKey].generation, 'stale-generation')
    const socks = (await readdir(runDir)).filter(f => f.endsWith('.sock'))
    assert.equal(socks.length, 1)
  } finally {
    await dispose()
    await rm(runDir, { recursive: true, force: true })
  }
})
