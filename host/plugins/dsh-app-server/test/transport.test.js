import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { chmod, lstat, mkdir, mkdtemp, readFile, readdir, rm, symlink } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { join, resolve } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { createArbiter } from '../src/arbiter.js'
import { createAttachments } from '../src/attachments.js'
import { ERROR, MAX_FRAME_BYTES, rpcError } from '../src/constants.js'
import { ensurePrivateDirectory, runtimeDirectory, startTransport } from '../src/transport.js'

const INITIALIZE = { client: { name: 'test', version: '1.0.0' }, protocol_version: 1 }
const IDENTITY = { profile_dir: '/a'.padEnd(128, 'a'), incarnation_id: 'a'.repeat(32), started_at_unix_ms: Date.now() }
const POSIX = { skip: process.platform === 'win32' ? 'Private Unix sockets' : false }

async function fixture(t, options = {}) {
  const root = await mkdtemp('/tmp/dsh-as-')
  t.after(() => rm(root, { recursive: true, force: true }))
  const directory = join(root, 'run')
  const methods = options.methods ?? {}
  const app = await startTransport({
    directory, identity: IDENTITY, methods, capabilities: Object.keys(methods), features: {}, ...options,
  })
  t.after(() => app.close())
  return { ...app, directory }
}

async function peer(t, endpoint) {
  const socket = endpoint.startsWith('unix://') ? createConnection(endpoint.slice(7)) :
    createConnection(Number(new URL(endpoint).port), '127.0.0.1')
  t.after(() => socket.destroy())
  await once(socket, 'connect')
  const iterator = createInterface({ input: socket })[Symbol.asyncIterator]()
  let id = 0
  const write = (method, params = {}) => socket.write(JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params }) + '\n')
  async function read() {
    const item = await iterator.next()
    return item.done ? null : JSON.parse(item.value)
  }
  async function call(method, params) {
    write(method, params)
    const response = await read()
    assert.equal(response.id, id)
    return response
  }
  return { socket, read, write, call }
}

test('selects the platform runtime directory and accepts an override', () => {
  assert.equal(runtimeDirectory({ env: {}, platform: 'darwin', home: '/home/a' }), join('/home/a', '.dsh-as'))
  assert.equal(runtimeDirectory({ env: {}, platform: 'linux', home: '/home/a' }), join('/home/a', '.cache', 'dsh-as'))
  assert.equal(runtimeDirectory({ env: { XDG_RUNTIME_DIR: '/runtime' }, platform: 'linux' }), join('/runtime', 'dsh-as'))
  assert.equal(runtimeDirectory({ env: { LOCALAPPDATA: '/runtime' }, platform: 'win32' }), join('/runtime', 'dsh-app-server', 'run'))
  assert.equal(runtimeDirectory({ env: {}, platform: 'win32', home: '/home/a' }), join('/home/a', 'AppData', 'Local', 'dsh-app-server', 'run'))
  assert.equal(runtimeDirectory({ env: { DSH_APP_SERVER_RUN_DIR: '/override' } }), resolve('/override'))
})

test('rejects linked, foreign-owned and overly permissive runtime directories', POSIX, async t => {
  const root = await mkdtemp('/tmp/dsh-as-')
  t.after(() => rm(root, { recursive: true, force: true }))
  const real = join(root, 'real')
  const linked = join(root, 'linked')
  await mkdir(real, { mode: 0o700 })
  await symlink(real, linked)
  await assert.rejects(ensurePrivateDirectory(linked), /non-symlink/)
  await assert.rejects(ensurePrivateDirectory(real, process.getuid() + 1), /user-owned/)
  await chmod(real, 0o755)
  await assert.rejects(ensurePrivateDirectory(real), /0700/)
})

test('gates RPCs by handshake, checks capabilities and removes the socket on shutdown', POSIX, async t => {
  let sent = 0
  const server = await fixture(t, {
    methods: {
      'session.send': () => ({ sent: ++sent }),
      'session.state': () => { throw rpcError(ERROR.NOT_FOUND, 'not_found') },
      'session.list': () => { throw new Error('private') },
      'session.history': () => 'z'.repeat(MAX_FRAME_BYTES),
    },
  })
  const path = server.endpoint.slice(7)
  assert.equal((await lstat(path)).mode & 0o777, 0o600)
  const client = await peer(t, server.endpoint)
  assert.equal((await client.call('ping')).error.code, ERROR.INVALID_REQUEST)
  assert.equal((await client.call('initialize', { ...INITIALIZE, client: null })).error.code, ERROR.INVALID_PARAMS)
  const { result } = await client.call('initialize', INITIALIZE)
  assert.equal(result.profile_dir, IDENTITY.profile_dir)
  assert.equal(result.protocol_version, 1)
  assert.equal((await client.call('initialize', INITIALIZE)).error.code, ERROR.INVALID_REQUEST)
  assert.equal((await client.call('ping')).result.incarnation_id, IDENTITY.incarnation_id)
  assert.equal((await client.call('queue.read')).error.code, ERROR.UNSUPPORTED_CAPABILITY)
  assert.equal((await client.call('constructor')).error.code, ERROR.METHOD_NOT_FOUND)
  assert.equal((await client.call('session.send', { expected_incarnation_id: 'old' })).error.code, ERROR.INCARNATION_MISMATCH)
  assert.equal(sent, 0)
  assert.deepEqual((await client.call('session.send', { expected_incarnation_id: IDENTITY.incarnation_id })).result, { sent: 1 })
  assert.deepEqual((await client.call('session.state')).error, { code: ERROR.NOT_FOUND, message: 'not_found' })
  assert.deepEqual((await client.call('session.list')).error, { code: ERROR.UNAVAILABLE, message: 'unavailable' })
  assert.equal((await client.call('session.history')).error.code, ERROR.RESPONSE_TOO_LARGE)
  await server.close()
  await assert.rejects(lstat(path), { code: 'ENOENT' })
})

test('bounds JSON-RPC request identifiers by their UTF-8 length', POSIX, async t => {
  const server = await fixture(t)
  const client = await peer(t, server.endpoint)
  const atLimit = 'é'.repeat(128)
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', id: atLimit, method: 'initialize', params: INITIALIZE }) + '\n')
  assert.equal((await client.read()).id, atLimit)
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', id: atLimit + 'a', method: 'ping' }) + '\n')
  assert.deepEqual(await client.read(), {
    jsonrpc: '2.0', id: null, error: { code: ERROR.INVALID_REQUEST, message: 'invalid_request' },
  })
  assert.equal((await client.call('ping')).result.incarnation_id, IDENTITY.incarnation_id)
})

test('rejects invalid and oversized frames across partial reads', POSIX, async t => {
  const server = await fixture(t)
  const client = await peer(t, server.endpoint)
  client.socket.write('{\n')
  assert.equal((await client.read()).error.code, ERROR.INVALID_REQUEST)
  client.socket.write('[]\n')
  assert.equal((await client.read()).error.code, ERROR.INVALID_REQUEST)
  const init = JSON.stringify({ jsonrpc: '2.0', id: 4, method: 'initialize', params: INITIALIZE })
  client.socket.write(init.slice(0, 8))
  await delay(5)
  client.socket.write(init.slice(8) + '\n')
  assert.equal((await client.read()).id, 4)
  client.socket.write(Buffer.alloc(MAX_FRAME_BYTES + 1, 97))
  assert.equal((await client.read()).error.code, ERROR.LIMIT_EXCEEDED)
  assert.equal(await client.read(), null)
})

test('ignores notifications before and after initialize while rejecting pre-initialize requests', POSIX, async t => {
  const server = await fixture(t, { methods: { 'session.state': () => ({ running: false }) } })
  const client = await peer(t, server.endpoint)
  // A JSON-RPC notification never receives a response. The next frame read
  // must be the reply to the following request rather than an unsolicited
  // id:null error for the notification.
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'ping' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'initialize', params: INITIALIZE }) + '\n')
  // The ignored initialize notification must not complete the handshake, and
  // a pre-initialize request is still rejected with its correlated ID.
  assert.equal((await client.call('ping')).error.code, ERROR.INVALID_REQUEST)
  const { result } = await client.call('initialize', INITIALIZE)
  assert.equal(result.protocol_version, 1)
  // Post-initialize notifications stay silent, including unknown methods.
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'ping' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'constructor' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'session.state', params: { session_id: 'fixture' } }) + '\n')
  assert.deepEqual((await client.call('session.state', { session_id: 'fixture' })).result, { running: false })
})

test('closes protocol mismatches and connections that never initialize', POSIX, async t => {
  const server = await fixture(t, { initTimeoutMs: 50 })
  const client = await peer(t, server.endpoint)
  assert.equal((await client.call('initialize', { ...INITIALIZE, protocol_version: 2 })).error.code, ERROR.PROTOCOL_MISMATCH)
  assert.equal(await client.read(), null)
  const silent = await peer(t, server.endpoint)
  assert.equal(await silent.read(), null)
})

test('requires the owner-only bearer token on opt-in loopback TCP', POSIX, async t => {
  const server = await fixture(t, { listen: 'tcp://127.0.0.1:0' })
  const [file] = await readdir(server.directory)
  assert.match(file, /\.token$/)
  const path = join(server.directory, file)
  assert.equal((await lstat(path)).mode & 0o777, 0o600)
  const token = (await readFile(path, 'utf8')).trim()
  const missing = await peer(t, server.endpoint)
  assert.equal((await missing.call('initialize', INITIALIZE)).error.code, ERROR.INVALID_REQUEST)
  assert.equal(await missing.read(), null)
  const wrong = await peer(t, server.endpoint)
  assert.equal((await wrong.call('initialize', { ...INITIALIZE, auth_token: 'a'.repeat(64) })).error.code, ERROR.INVALID_REQUEST)
  assert.equal(await wrong.read(), null)
  const client = await peer(t, server.endpoint)
  assert.equal((await client.call('initialize', { ...INITIALIZE, auth_token: token })).result.protocol_version, 1)
  await server.close()
  assert.deepEqual(await readdir(server.directory), [])
})

test('evicts queued watch events before dropping control responses', POSIX, async t => {
  let watchClient
  const server = await fixture(t, {
    watchLimit: 32,
    methods: {
      'session.watch': (_params, client) => {
        watchClient = client
        return { watch_id: 'w1' }
      },
      'session.state': () => ({ state: 's'.repeat(4 * 1024 * 1024) }),
    },
  })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  await client.call('session.watch', {})
  client.socket.pause()
  const payload = 'x'.repeat(4 * 1024 * 1024)
  for (let seq = 1; seq <= 4; seq++) {
    watchClient.notify('session.event', { watch_id: 'w1', session_id: 's1', seq, event: payload })
  }
  watchClient.notify('approval.changed', {
    subscription_id: 'sub1', kind: 'asked', approval: { approval_id: 'a1' },
  })
  client.write('session.state', {})
  client.socket.resume()
  const received = []
  while (!received.some(message => typeof message.result?.state === 'string')) {
    const message = await client.read()
    assert.notEqual(message, null, 'connection should stay open after watch eviction')
    received.push(message)
  }
  assert.ok(received.some(message => message.method === 'session.gap' && message.params.watch_id === 'w1'))
  assert.ok(received.some(message => message.method === 'approval.changed' && message.params.approval.approval_id === 'a1'))
})

test('isolates watch overflow and runs each client cleanup on disconnect', POSIX, async t => {
  const watch = new Map()
  const slowHandoffs = []
  const closed = Promise.withResolvers()
  const server = await fixture(t, {
    watchLimit: 1,
    methods: {
      'session.watch': ({ key }, client) => {
        watch.set(key, client)
        client.cleanups.add(() => {
          watch.delete(key)
          if (key === 'slow') closed.resolve()
        })
        return { watch_id: key }
      },
    },
  })
  const slow = await peer(t, server.endpoint)
  const fast = await peer(t, server.endpoint)
  for (const [client, key] of [[slow, 'slow'], [fast, 'fast']]) {
    await client.call('initialize', INITIALIZE)
    await client.call('session.watch', { key })
  }
  slow.socket.pause()
  for (let seq = 1; seq <= 3; seq++) {
    watch.get('slow').notify('session.event', {
      watch_id: 'slow', session_id: 's', seq, event: 'v'.repeat(500_000),
    }, () => slowHandoffs.push(seq))
    const written = Promise.withResolvers()
    watch.get('fast').notify('session.event', {
      watch_id: 'fast', session_id: 's', seq, event: 'v',
    }, written.resolve)
    assert.equal((await fast.read()).params.seq, seq)
    assert.equal(typeof await written.promise, 'bigint')
  }
  slow.socket.resume()
  assert.equal((await slow.read()).method, 'session.event')
  const gap = await slow.read()
  assert.equal(gap.method, 'session.gap')
  assert.equal(gap.params.latest_seq, 3)
  assert.deepEqual(slowHandoffs, [1])
  slow.socket.destroy()
  await closed.promise
  assert.equal(watch.has('slow'), false)
  assert.equal(watch.has('fast'), true)
})

test('collapses queued watch events at the pending-entry cap without dropping the connection', POSIX, async t => {
  let watchClient
  const server = await fixture(t, {
    methods: {
      'session.watch': ({ watch_id }, client) => {
        watchClient = client
        return { watch_id }
      },
    },
  })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const watches = ['w0', 'w1', 'w2', 'w3', 'w4', 'extra']
  for (const id of watches) await client.call('session.watch', { watch_id: id })
  client.socket.pause()
  watchClient.notify('session.event', {
    watch_id: 'w0', session_id: 's', seq: 1, event: 'x'.repeat(4 * 1024 * 1024),
  })
  const small = 'y'.repeat(8 * 1024)
  for (let round = 0; round < 204; round++) {
    for (const id of watches.slice(0, 5)) {
      watchClient.notify('session.event', { watch_id: id, session_id: 's', seq: round + 2, event: small })
    }
  }
  for (const id of watches.slice(0, 4)) {
    watchClient.notify('session.event', { watch_id: id, session_id: 's', seq: 300, event: small })
  }
  watchClient.notify('session.event', { watch_id: 'extra', session_id: 's', seq: 301, event: small })
  client.socket.resume()
  const received = []
  const timeout = setTimeout(() => client.socket.destroy(), 3000)
  try {
    while (received.length < 2000
      && (!received.some(message => message.method === 'session.event' && typeof message.params?.event === 'string')
        || !received.some(message => message.method === 'session.gap' && message.params.watch_id === 'extra'))) {
      const message = await client.read().catch(() => null)
      assert.ok(message, 'connection should stay open after watch queue overflow')
      received.push(message)
    }
  } finally {
    clearTimeout(timeout)
  }
  assert.ok(received.some(message => message.method === 'session.gap' && message.params.watch_id === 'extra'))
  assert.ok(received.some(message =>
    message.method === 'session.event' && typeof message.params?.event === 'string'))
})

test('interleaves approval notifications and a 10 MiB attachment on one socket', POSIX, async t => {
  const block = Buffer.alloc(1024 * 1024, 19)
  const digest = createHash('sha256')
  const arbiter = createArbiter()
  t.after(() => arbiter.close())
  let announce
  const attachments = createAttachments({
    async readImage() { throw new Error('fixture has no images') },
    async *readFileStream() {
      for (let index = 0; index < 10; index++) {
        if (index === 4) announce()
        yield block
      }
    },
  })
  announce = () => {
    void arbiter.requestApproval({ agent: { session: { id: 'fixture' } } }, () => 'rejected')
  }
  const server = await fixture(t, { methods: { ...arbiter.methods, ...attachments } })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const { result: { subscription_id } } = await client.call('approval.subscribe', { session_id: 'fixture' })
  const { result: { handle } } = await client.call('attachment.open', {
    session_id: 'fixture',
    attachment_ref: { attachmentId: 'sha256:' + 'a'.repeat(64), bytes: 10 * block.length, name: 'fixture' },
  })
  for (let index = 0; index < 10; index++) {
    const params = { handle, offset: index * block.length }
    let response
    if (index === 3) {
      client.write('attachment.pull', params)
      const asked = await client.read()
      const resolved = await client.read()
      assert.equal(asked.method, 'approval.changed')
      assert.equal(asked.params.subscription_id, subscription_id)
      assert.equal(asked.params.kind, 'asked')
      assert.equal(resolved.params.kind, 'resolved')
      response = await client.read()
    } else {
      response = await client.call('attachment.pull', params)
    }
    const { result: chunk } = response
    digest.update(Buffer.from(chunk.data_base64, 'base64'))
    assert.equal(chunk.length, block.length)
    assert.equal(chunk.final, index === 9)
    if (index === 0) assert.deepEqual((await client.call('attachment.pull', params)).result, chunk)
    if (chunk.final) assert.equal(chunk.sha256_hex, digest.digest('hex'))
  }
})
