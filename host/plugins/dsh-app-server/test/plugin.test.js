import assert from 'node:assert/strict'
import { once } from 'node:events'
import { mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { apply, inject, name } from '../index.js'

const POSIX = { skip: process.platform === 'win32' ? 'Private Unix sockets' : false }

async function cordisFixture(t, services = {}) {
  const dir = await mkdtemp('/tmp/dsh-as-plugin-')
  t.after(() => rm(dir, { recursive: true, force: true }))
  const home = join(dir, 'home')
  const profile = join(home, 'profiles', 'web')
  const runtime = join(dir, 'run')
  const installAnchor = join(dir, 'dsh-package.json')
  await mkdir(profile, { recursive: true })
  await writeFile(installAnchor, JSON.stringify({ name: '@deepseek-ai/dsh', version: '0.2.2-rc.1' }))
  const env = process.env.DSH_APP_SERVER_RUN_DIR
  process.env.DSH_APP_SERVER_RUN_DIR = runtime
  const callbacks = new Map()
  let dispose
  const context = {
    effect(register) { dispose = register() },
    on(event, callback, options) { callbacks.set(event, { callback, options }) },
    get(key) { return key === 'profileContext' ? { name: 'web', dir: profile, home, installAnchor } : services[key] },
  }
  t.after(async () => {
    if (env === undefined) delete process.env.DSH_APP_SERVER_RUN_DIR
    else process.env.DSH_APP_SERVER_RUN_DIR = env
    await dispose?.()
  })
  return { context, runtime, callbacks, start: config => apply(context, config), dispose: () => dispose() }
}

async function initialize(runtime) {
  const [filename] = await readdir(runtime)
  const socket = createConnection(join(runtime, filename))
  try {
    await once(socket, 'connect')
    socket.write(JSON.stringify({
      jsonrpc: '2.0', id: 1, method: 'initialize',
      params: { client: { name: 'test', version: '1' }, protocol_version: 1 },
    }) + '\n')
    const lines = createInterface({ input: socket })
    for await (const line of lines) return JSON.parse(line).result
  } finally {
    socket.destroy()
  }
}

async function rpcClient(runtime) {
  const [filename] = await readdir(runtime)
  const socket = createConnection(join(runtime, filename))
  await once(socket, 'connect')
  const notifications = []
  const responses = []
  let waiter
  const lines = createInterface({ input: socket })
  lines.on('line', line => {
    const message = JSON.parse(line)
    if (message.method) {
      notifications.push(message)
      return
    }
    responses.push(message)
    waiter?.()
  })
  let nextId = 1
  function send(method, params) {
    socket.write(JSON.stringify({ jsonrpc: '2.0', id: nextId++, method, params }) + '\n')
  }
  function nextResponse(timeoutMs = 5_000) {
    return new Promise((resolve, reject) => {
      if (responses.length > 0) return resolve(responses.shift())
      const timer = setTimeout(() => {
        waiter = undefined
        reject(new Error('rpc response timeout'))
      }, timeoutMs)
      waiter = () => {
        clearTimeout(timer)
        waiter = undefined
        resolve(responses.shift())
      }
    })
  }
  const client = {
    async initialize() {
      send('initialize', { client: { name: 'test', version: '1' }, protocol_version: 1 })
      return (await nextResponse()).result
    },
    async call(method, params) {
      send(method, params)
      return await nextResponse()
    },
    async notificationsFor(milliseconds) {
      await delay(milliseconds)
      return notifications.splice(0)
    },
    close() {
      socket.destroy()
    },
  }
  return client
}


test('mounts the plugin using the profile context and advertises only verified services', POSIX, async t => {
  assert.equal(name, 'dsh-app-server')
  assert.deepEqual(inject, ['profileContext'])
  const app = await cordisFixture(t, {
    approval: { request() {} },
    attachments: { readImage() {}, readFileStream() {} },
  })
  const starting = app.start()
  assert.deepEqual(app.callbacks.get('approval/request').options, { global: true, prepend: true })
  await starting
  const identity = await initialize(app.runtime)
  assert.equal(identity.profile, 'web')
  assert.equal(identity.dsh_version, '0.2.2-rc.1')
  // RFC v1 handshake fields are mandatory: a stale package without them must
  // fail the client handshake.
  assert.equal(identity.protocol_version, 1)
  assert.equal(identity.server_version, '0.1.0')
  assert.equal(identity.product, 'dsh')
  assert.equal(identity.display_name, 'DSH')
  assert.equal(identity.projection, 'whalerein/app-server/v1')
  assert.equal(identity.home_dir, identity.profile_dir.replace(/\/profiles\/[^/]+$/, ''))
  assert.equal(typeof identity.incarnation_id, 'string')
  assert.equal(identity.capabilities.includes('rpc.bulk'), true)
  assert.equal(identity.features.attachments, true)
  for (const method of ['attachment.open', 'approval.subscribe', 'approval.decide']) {
    assert.ok(identity.capabilities.includes(method))
  }
  assert.equal(identity.capabilities.includes('queue'), false)
  await app.dispose()
  assert.deepEqual(await readdir(app.runtime), [])
})

function catalogServices({ fileUploads } = {}) {
  return {
    sessionController: {
      list: async () => ({ items: [] }),
      state: async () => ({ running: false, active: true, queue: [], pendingInput: [] }),
      prompt: async () => ({ accepted: true }),
      resolveAgent: async sessionId => ({ session: { id: sessionId } }),
    },
    commands: {
      list: () => [{ name: 'compact', description: 'Compact the conversation' }],
      find: (_agent, name) => (name === 'compact' ? { name } : undefined),
      execute: async () => ({ commandId: 'command-1', result: { kind: 'success' } }),
    },
    sessionSkillCatalog: {
      list: async () => ({ skills: [{ name: 'bug-patrol', description: 'Scan for bugs' }] }),
    },
    ...(fileUploads === undefined ? {} : { fileUploads }),
  }
}

test('advertises and serves the native composer catalog over the wire', POSIX, async t => {
  const app = await cordisFixture(t, catalogServices())
  await app.start()
  const client = await rpcClient(app.runtime)
  const identity = await client.initialize()
  for (const capability of ['commands.list', 'session.send.remote_ref']) {
    assert.ok(identity.capabilities.includes(capability), capability)
  }
  // The profile has no native file-upload store, so the staged-file part is
  // not advertised and the transport will fail closed on it.
  assert.equal(identity.capabilities.includes('session.send.staged_file'), false)
  const catalog = await client.call('commands.list', { session_id: 'sess' })
  assert.deepEqual(
    catalog.result.entries.map(entry => [entry.triggerName, entry.kind, entry.instant]),
    [['compact', 'command', true], ['bug-patrol', 'skill', false]],
  )
  const missingSession = await client.call('commands.list', {})
  assert.equal(missingSession.error.code, -32602)
  client.close()
  await app.dispose()
})

test('advertises the staged-file part only with a native upload store', POSIX, async t => {
  const app = await cordisFixture(t, catalogServices({ fileUploads: { uploadStream() {} } }))
  await app.start()
  const identity = await initialize(app.runtime)
  assert.ok(identity.capabilities.includes('session.send.staged_file'))
  assert.ok(identity.capabilities.includes('session.send.remote_ref'))
  await app.dispose()
})

test('waits for Cordis startup and disposes a deferred launch', POSIX, async t => {
  let ready
  let cancelled = false
  const app = await cordisFixture(t, {
    appReady: { onReady(callback) { ready = callback; return () => { cancelled = true } } },
  })
  app.start()
  await assert.rejects(readdir(app.runtime), { code: 'ENOENT' })
  await app.dispose()
  assert.equal(cancelled, true)
  ready()
  await delay(10)
  await assert.rejects(readdir(app.runtime), { code: 'ENOENT' })
})

test('delegates to the local approval chain without an App Server claim', POSIX, async t => {
  const app = await cordisFixture(t, { approval: { request() {} } })
  assert.throws(() => app.start({ approvalMode: 'invalid' }), RangeError)
  await app.start({ approvalMode: 'delegate' })
  assert.equal(app.callbacks.has('approval/request'), false)
  const identity = await initialize(app.runtime)
  assert.ok(identity.capabilities.every(name => !name.startsWith('approval')))
})

function sessionServices(overrides = {}) {
  const prompts = []
  const controller = {
    list: async () => ({ items: [{ sessionId: 'sess', updatedAt: 5, running: false }] }),
    state: async () => ({ running: false, active: true, queue: [], pendingInput: [] }),
    events: async () => ({ cursor: 0, records: [], hasMore: false }),
    prompt: async request => {
      prompts.push(request)
      return { accepted: true }
    },
    follow: async function* () {
      yield { type: 'snapshot', cursor: 0, records: [] }
    },
    ...overrides,
  }
  return { sessionController: controller, prompts }
}

test('fenced mutations require the current incarnation and reject stale ones', POSIX, async t => {
  const app = await cordisFixture(t, sessionServices())
  await app.start()
  const client = await rpcClient(app.runtime)
  const identity = await client.initialize()
  const params = { session_id: 'sess', content: [{ type: 'text', text: 'hi' }] }
  const missing = await client.call('session.send', params)
  assert.equal(missing.error.code, -32602)
  const stale = await client.call('session.send', { ...params, expected_incarnation_id: 'stale' })
  assert.equal(stale.error.code, -32010)
  const accepted = await client.call('session.send', {
    ...params, expected_incarnation_id: identity.incarnation_id,
  })
  assert.equal(accepted.result.outcome, 'accepted')
  client.close()
  await app.dispose()
})

test('session.send replays an accepted result for a repeated client_request_id', POSIX, async t => {
  const services = sessionServices()
  const app = await cordisFixture(t, services)
  await app.start()
  const client = await rpcClient(app.runtime)
  const identity = await client.initialize()
  const params = {
    session_id: 'sess',
    content: [{ type: 'text', text: 'hi' }],
    client_request_id: 'cid-1',
    expected_incarnation_id: identity.incarnation_id,
  }
  const first = await client.call('session.send', params)
  assert.equal(first.result.outcome, 'accepted')
  assert.equal(first.result.replayed, undefined)
  const second = await client.call('session.send', params)
  assert.equal(second.result.outcome, 'accepted')
  assert.equal(second.result.replayed, true)
  assert.equal(second.result.message_id, first.result.message_id)
  const conflict = await client.call('session.send', {
    ...params, content: [{ type: 'text', text: 'different' }],
  })
  assert.equal(conflict.error.code, -32005)
  assert.equal(services.prompts.length, 1)
  client.close()
  await app.dispose()
})

test('watch notifications are RFC v1 and never carry native events', POSIX, async t => {
  const services = sessionServices({
    async *follow() {
      yield { type: 'snapshot', cursor: 0, records: [] }
      yield { type: 'event', event: {
        type: 'user/message', seq: 1, time: 10,
        data: { id: 'u1', source: { kind: 'user', rpcId: 'rpc-1' }, content: [{ type: 'text', text: 'hi' }] },
      } }
      yield { type: 'event', event: { type: 'turn/start', seq: 2, time: 11, data: { turn: 1 } } }
      yield { type: 'event', event: {
        type: 'assistant/message', seq: 3, time: 12,
        data: { message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] } },
      } }
      yield { type: 'event', event: { type: 'turn/end', seq: 4, time: 13, data: { turn: 1, reason: { kind: 'completed' } } } }
    },
  })
  const app = await cordisFixture(t, services)
  await app.start()
  const client = await rpcClient(app.runtime)
  await client.initialize()
  const watch = await client.call('session.watch', { session_id: 'sess' })
  assert.equal(watch.result.baseline_seq, 0)
  assert.equal(typeof watch.result.watch_id, 'string')
  const frames = await client.notificationsFor(200)
  const methods = new Set(frames.map(frame => frame.method))
  assert.ok(methods.has('history.batch'), JSON.stringify([...methods]))
  assert.ok(methods.has('run_phase'), JSON.stringify([...methods]))
  assert.ok(methods.has('live.ended'), JSON.stringify([...methods]))
  for (const frame of frames) {
    assert.ok(['history.batch', 'history.reset', 'live.started', 'live.delta', 'live.reset',
      'live.ended', 'run_phase', 'session.gap', 'session.activity', 'questions.changed']
      .includes(frame.method), frame.method)
    assert.equal(Object.hasOwn(frame.params, 'event'), false)
    assert.equal(Object.hasOwn(frame.params, 'seq'), false)
    assert.equal(frame.params.watch_id, watch.result.watch_id)
  }
  const batch = frames.find(frame => frame.method === 'history.batch' && frame.params.messages.length > 0)
  assert.equal(batch.params.messages[0].message_id, 'rpc-1')
  assert.equal(batch.params.messages[0].role, 'user')
  client.close()
  await app.dispose()
})

test('startup removes dead sockets and tokens left by a crashed predecessor', POSIX, async t => {
  const { execFile } = await import('node:child_process')
  const { promisify } = await import('node:util')
  const { chmod } = await import('node:fs/promises')
  const app = await cordisFixture(t)
  await mkdir(app.runtime, { recursive: true, mode: 0o700 })
  const dead = join(app.runtime, 'deadbeef-00000000.sock')
  await promisify(execFile)(process.execPath, [
    '-e',
    "import('node:net').then(({ createServer }) => createServer().listen(process.argv[1], () => process.exit(0)))",
    dead,
  ])
  await chmod(dead, 0o600)
  await writeFile(join(app.runtime, 'deadbeef-00000000.token'), 'stale\n', { mode: 0o600 })
  await app.start()
  const entries = await readdir(app.runtime)
  assert.equal(entries.some(name => name.startsWith('deadbeef-')), false)
  assert.ok(entries.some(name => name.endsWith('.sock')))
  await app.dispose()
  assert.deepEqual(await readdir(app.runtime), [])
})

test('claimed approvals carry the durable native audit id', POSIX, async t => {
  const app = await cordisFixture(t, { approval: { request() {} } })
  await app.start()
  const client = await rpcClient(app.runtime)
  const identity = await client.initialize()
  const requestApproval = app.callbacks.get('approval/request').callback
  const request = {
    agent: {
      session: {
        id: 'sess',
        seq: 8,
        snapshotEvents: () => [{
          type: 'approval/asked',
          data: { id: 'audit-1', toolName: 'bash', callId: 'call-1', reason: 'needs network' },
        }],
      },
    },
    toolName: 'bash',
    callId: 'call-1',
    reason: 'needs network',
    signal: new AbortController().signal,
  }
  // The local chain never answers, so the claim stays pending for the remote
  // client and lists the captured item.
  const pending = requestApproval({ ...request, signal: new AbortController().signal }, () => new Promise(() => {}))
  const listed = await client.call('approval.list', { session_id: 'sess' })
  assert.equal(listed.result.items.length, 1)
  const item = listed.result.items[0]
  assert.equal(item.audit_id, 'audit-1')
  assert.equal(item.session_id, 'sess')
  assert.equal(item.tool_name, 'bash')
  const decided = await client.call('approval.decide', {
    approval_id: item.approval_id,
    guard: item.guard,
    version: item.version,
    decision: 'approve',
    expected_incarnation_id: identity.incarnation_id,
  })
  assert.equal(decided.result.outcome, 'confirmed')
  assert.equal(await pending, 'allowed-once')
  // A reused audit id is not assigned to a second claim.
  const reused = requestApproval({ ...request, signal: new AbortController().signal }, () => new Promise(() => {}))
  const second = await client.call('approval.list', { session_id: 'sess' })
  assert.equal(second.result.items.length, 1)
  assert.equal(second.result.items[0].audit_id, undefined)
  client.close()
  await app.dispose()
  await reused.catch(() => {})
})
