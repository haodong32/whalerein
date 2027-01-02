import assert from 'node:assert/strict'
import { mkdir, mkdtemp, readdir, realpath, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { join } from 'node:path'
import { test } from 'node:test'

import plugin from '../src/index.js'
import { PLUGIN_ID } from '../src/constants.js'
import { createAppServer } from '../src/server.js'
import { createFakeOpenCode, createFixture, createTransportClient } from './fake-opencode.js'

const delay = ms => new Promise(resolve => setTimeout(resolve, ms))

async function waitFor(predicate, label, timeoutMs = 750) {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    if (await predicate()) return
    if (Date.now() >= deadline) assert.fail(`timed out waiting for ${label}`)
    await delay(5)
  }
}

function pagedSessionRow(directory, index) {
  return {
    id: `ses_p${index}`,
    projectID: 'proj_fake',
    title: `Page ${index}`,
    cost: 0,
    tokens: { input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } },
    time: { created: 1, updated: 1000 - index },
    location: { directory },
  }
}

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

test('session.list reports an incomplete inventory when one workspace fails and keeps healthy rows', async () => {
  const fixture = await createFixture()
  const ws2Dir = join(fixture.root, 'project-2')
  await mkdir(ws2Dir, { recursive: true })
  const dirB = await realpath(ws2Dir)
  const workspaceA = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    sessions: [{ id: 'ses_a', title: 'Alpha', time: { created: 1, updated: 5 }, location: { directory: fixture.directory } }],
  })
  const workspaceB = createFakeOpenCode({
    directory: dirB,
    configDir: fixture.configDir,
    sessions: [{ id: 'ses_b', title: 'Beta', time: { created: 1, updated: 4 }, location: { directory: dirB } }],
  })
  workspaceB.state.errors['session.list'] = Object.assign(new Error('native workspace temporarily unavailable'), { status: 503 })
  const server = await createAppServer({
    ctx: workspaceA.ctx,
    options: { transport: false, subscribeEvents: false, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  })
  const detachB = await server.addWorkspace(workspaceB.ctx)
  try {
    const partial = await server.methods['session.list']({})
    assert.equal(partial.complete, false, 'a failed workspace must not be reported as a complete inventory')
    assert.deepEqual(partial.items.map(item => item.session_id), ['ses_a'], 'the healthy workspace still contributes rows')

    delete workspaceB.state.errors['session.list']
    const refreshed = await server.methods['session.list']({})
    assert.equal(refreshed.complete, true)
    assert.deepEqual(refreshed.items.map(item => item.session_id).sort(), ['ses_a', 'ses_b'])
  } finally {
    detachB()
    await server.close()
  }
})

test('session.list follows more than twenty native pages to a complete inventory', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  let calls = 0
  fake.ctx.session.list = async ({ cursor } = {}) => {
    calls += 1
    const index = cursor === undefined ? 0 : Number(cursor)
    return {
      data: [pagedSessionRow(fixture.directory, index)],
      cursor: { next: index === 20 ? null : String(index + 1) },
    }
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: { transport: false, subscribeEvents: false, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  })
  try {
    const listed = await server.methods['session.list']({ limit: 500 })
    assert.equal(listed.items.length, 21)
    assert.ok(listed.items.some(item => item.session_id === 'ses_p20'), 'the session on the 21st native page is reported')
    assert.equal(listed.complete, true)
    assert.equal(calls, 21)
  } finally {
    await server.close()
  }
})

test('session.list marks an unbounded native cursor chain incomplete at the pagination safety cap', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  let calls = 0
  fake.ctx.session.list = async ({ cursor } = {}) => {
    calls += 1
    const index = cursor === undefined ? 0 : Number(cursor)
    return {
      data: [pagedSessionRow(fixture.directory, index)],
      cursor: { next: String(index + 1) },
    }
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: { transport: false, subscribeEvents: false, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } },
  })
  try {
    const listed = await server.methods['session.list']({ limit: 500 })
    assert.equal(listed.complete, false, 'an inventory truncated by the pagination cap must not claim completeness')
    assert.ok(listed.items.length > 20, `pagination should continue past the old 20-page cap (got ${listed.items.length})`)
    assert.ok(calls > 20, 'native pages beyond the old cap were read')
  } finally {
    await server.close()
  }
})

test('event pump resubscribes after a transient subscribe failure and delivers later events', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    sessions: [{ id: 'ses_1', title: 'One', time: { created: 1, updated: 2 }, location: { directory: fixture.directory } }],
  })
  const originalSubscribe = fake.ctx.event.subscribe
  let subscribeCalls = 0
  fake.ctx.event.subscribe = async () => {
    subscribeCalls += 1
    if (subscribeCalls === 1) throw new Error('event stream temporarily unavailable')
    return originalSubscribe.call(fake.ctx.event)
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: {
      transport: false,
      subscribeEvents: true,
      pumpRetryDelayMs: 5,
      pumpMaxRetryDelayMs: 20,
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
    },
  })
  const client = createTransportClient()
  try {
    const watched = await server.methods['session.watch']({ session_id: 'ses_1' }, client)
    await waitFor(() => subscribeCalls >= 2, 'event pump to resubscribe after a transient subscribe failure')
    fake.pushEvent({
      id: 'ev_pump_recovered',
      type: 'session.execution.started',
      location: { directory: fixture.directory },
      data: { sessionID: 'ses_1' },
    })
    await waitFor(
      () => client.notifications.some(entry => entry.method === 'run_phase' && entry.params.running === true),
      'run_phase after the event pump resubscribed',
    )
    const gaps = client.notifications.filter(
      entry => entry.method === 'session.gap' && entry.params.watch_id === watched.watch_id,
    )
    assert.ok(gaps.length >= 1, 'an open watch is told to resynchronize after the stream was re-established')
    assert.ok(['native_watch_unavailable', 'native_watch_closed'].includes(gaps[0].params.reason))
  } finally {
    await server.close()
  }
})

test('event pump recovers from a mid-stream iterator error, emits a gap, and reconciles approvals', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({
    directory: fixture.directory,
    configDir: fixture.configDir,
    sessions: [{ id: 'ses_1', title: 'One', time: { created: 1, updated: 2 }, location: { directory: fixture.directory } }],
  })
  fake.state.permissions.set('ses_1', [{
    id: 'per_1',
    sessionID: 'ses_1',
    action: 'bash',
    resources: ['echo hi'],
    source: { type: 'tool', messageID: 'msg_a1', id: 'call_1' },
  }])
  const originalSubscribe = fake.ctx.event.subscribe
  let subscribeCalls = 0
  let failFirst
  let markEntered
  const firstEntered = new Promise(resolve => { markEntered = resolve })
  const firstBroken = new Promise((_, reject) => { failFirst = reject })
  fake.ctx.event.subscribe = async () => {
    subscribeCalls += 1
    if (subscribeCalls === 1) {
      return {
        [Symbol.asyncIterator]() {
          return {
            next() {
              markEntered()
              return firstBroken
            },
            return() {
              return Promise.resolve({ value: undefined, done: true })
            },
          }
        },
      }
    }
    return originalSubscribe.call(fake.ctx.event)
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: {
      transport: false,
      subscribeEvents: true,
      pumpRetryDelayMs: 5,
      pumpMaxRetryDelayMs: 20,
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
    },
  })
  const client = createTransportClient()
  try {
    const watched = await server.methods['session.watch']({ session_id: 'ses_1' }, client)
    await firstEntered
    assert.equal(server.methods['approval.list']({ session_id: 'ses_1' }).items.length, 1)
    assert.deepEqual((await server.methods['session.wait_state']({ session_id: 'ses_1' })).state.pending_input, ['approval'])

    // Native resolves the permission while the pump's stream is broken, and no
    // permission.replied event is ever delivered.
    fake.state.permissions.set('ses_1', [])
    failFirst(new Error('event stream interrupted'))

    await waitFor(() => subscribeCalls >= 2, 'event pump to resubscribe after an iterator error')
    await waitFor(
      () => client.notifications.some(entry => entry.method === 'session.gap' && entry.params.watch_id === watched.watch_id),
      'session.gap for the open watch after reconnecting',
    )
    await waitFor(
      () => server.methods['approval.list']({ session_id: 'ses_1' }).items.length === 0,
      'stale approval to retire after reconnect hydration',
    )
    assert.deepEqual((await server.methods['session.wait_state']({ session_id: 'ses_1' })).state.pending_input, [])

    fake.pushEvent({
      id: 'ev_after_midstream_error',
      type: 'session.execution.started',
      location: { directory: fixture.directory },
      data: { sessionID: 'ses_1' },
    })
    await waitFor(
      () => client.notifications.some(entry => entry.method === 'run_phase' && entry.params.running === true),
      'run_phase after mid-stream recovery',
    )
  } finally {
    await server.close()
  }
})

test('event pump does not resubscribe after workspace detach or server close', async () => {
  const fixture = await createFixture()
  const fake = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const originalSubscribe = fake.ctx.event.subscribe
  let calls = 0
  fake.ctx.event.subscribe = async () => {
    calls += 1
    return originalSubscribe.call(fake.ctx.event)
  }
  const server = await createAppServer({
    ctx: fake.ctx,
    options: {
      transport: false,
      subscribeEvents: true,
      pumpRetryDelayMs: 5,
      pumpMaxRetryDelayMs: 20,
      env: { XDG_CONFIG_HOME: join(fixture.root, 'config') },
    },
  })
  try {
    await waitFor(() => calls >= 1, 'initial event subscription')
    server.initialDetach()
    await delay(60)
    assert.equal(calls, 1, 'detaching a workspace stops its pump without resubscribing')
  } finally {
    await server.close()
  }

  const failingFixture = await createFixture()
  const failingFake = createFakeOpenCode({ directory: failingFixture.directory, configDir: failingFixture.configDir })
  let failedCalls = 0
  failingFake.ctx.event.subscribe = async () => {
    failedCalls += 1
    throw new Error('event stream down')
  }
  const failingServer = await createAppServer({
    ctx: failingFake.ctx,
    options: {
      transport: false,
      subscribeEvents: true,
      pumpRetryDelayMs: 60,
      pumpMaxRetryDelayMs: 60,
      env: { XDG_CONFIG_HOME: join(failingFixture.root, 'config') },
    },
  })
  try {
    await waitFor(() => failedCalls >= 2, 'event pump to retry a failing subscription')
    await delay(10)
    await failingServer.close()
    const afterClose = failedCalls
    await delay(120)
    assert.equal(failedCalls, afterClose, 'closing while the pump is backing off cancels the pending retry')
  } finally {
    await failingServer.close()
  }
})

test('concurrent attachWorkspace and dispose keeps the surviving workspace on a live singleton server', async () => {
  const fixture = await createFixture()
  const ws2Dir = join(fixture.root, 'project-concurrent')
  await mkdir(ws2Dir, { recursive: true })
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-race-'))
  const fakeA = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const fakeB = createFakeOpenCode({ directory: ws2Dir, configDir: fixture.configDir })
  const opts = { directory: runDir, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } }
  const slotKey = Symbol.for('whalerein.opencode.appServerHost')

  const disposeA = await plugin.setup(fakeA.ctx, opts)
  const slot = globalThis[slotKey]
  assert.ok(slot?.host, 'workspace A started the singleton server')

  let enteredAddWorkspace
  let releaseAddWorkspace
  const addEntered = new Promise(resolve => { enteredAddWorkspace = resolve })
  const addGate = new Promise(resolve => { releaseAddWorkspace = resolve })
  const origAddWorkspace = slot.host.addWorkspace
  slot.host.addWorkspace = async workspaceCtx => {
    enteredAddWorkspace()
    await addGate
    return origAddWorkspace(workspaceCtx)
  }

  let disposeB
  try {
    const attachBPromise = plugin.setup(fakeB.ctx, opts)
    await addEntered
    const disposeAPromise = disposeA()
    // Allow unserialized disposeA to race and tear down the singleton.
    await delay(30)
    releaseAddWorkspace()
    const [resolvedDisposeB] = await Promise.all([attachBPromise, disposeAPromise])
    disposeB = resolvedDisposeB

    assert.ok(slot.host !== null, 'singleton host must remain live for workspace B')
    const socks = (await readdir(runDir)).filter(f => f.endsWith('.sock'))
    assert.equal(socks.length, 1, 'live singleton socket must still exist for workspace B')
    const rpc = await connectRpc(join(runDir, socks[0]))
    try {
      const init = await rpc.call('initialize', {
        protocol_version: 1,
        client: { name: 'test', version: '0.1.0' },
      })
      const created = await rpc.call('session.create', {
        cwd: ws2Dir,
        expected_incarnation_id: init.incarnation_id,
      })
      assert.ok(created.session_id, 'workspace B can create sessions on the live singleton')
    } finally {
      rpc.close()
    }
  } finally {
    await disposeB?.()
    await rm(runDir, { recursive: true, force: true })
  }
})

test('addWorkspace returns false on a closed server and attachWorkspace recovers with a fresh server', async () => {
  const fixture = await createFixture()
  const ws2Dir = join(fixture.root, 'project-recovery')
  await mkdir(ws2Dir, { recursive: true })
  const runDir = await realpath(await mkdtemp('/tmp/wr-oc-recover-'))
  const fakeA = createFakeOpenCode({ directory: fixture.directory, configDir: fixture.configDir })
  const fakeB = createFakeOpenCode({ directory: ws2Dir, configDir: fixture.configDir })
  const opts = { directory: runDir, env: { XDG_CONFIG_HOME: join(fixture.root, 'config') } }
  const slotKey = Symbol.for('whalerein.opencode.appServerHost')

  const disposeA = await plugin.setup(fakeA.ctx, opts)
  const slot = globalThis[slotKey]
  const closedServer = slot.host
  await closedServer.close()
  assert.equal(await closedServer.addWorkspace(fakeB.ctx), false, 'closed server must refuse addWorkspace')

  // attachWorkspace sees the closed server refused addWorkspace and starts a fresh singleton.
  const disposeB = await plugin.setup(fakeB.ctx, opts)
  try {
    assert.ok(slot.host && slot.host !== closedServer, 'attachWorkspace must start a fresh singleton after closed server')
    const socks = (await readdir(runDir)).filter(f => f.endsWith('.sock'))
    assert.equal(socks.length, 1)
  } finally {
    await disposeA()
    await disposeB()
    await rm(runDir, { recursive: true, force: true })
  }
})
