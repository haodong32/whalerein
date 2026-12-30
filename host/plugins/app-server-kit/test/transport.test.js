import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { lstat, mkdtemp, readFile, readdir, rm } from 'node:fs/promises'
import { createConnection } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'

import {
  ERROR,
  FrameDecoder,
  MAX_FRAME_BYTES,
  createApprovalArbiter,
  defineProduct,
  encodeFrame,
  rpcError,
  startTransport,
  startWindowsPipe,
} from '../index.js'

const PRODUCT = {
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  knownMethods: ['queue.read'],
  fencedMethods: ['session.send'],
  bulkMethods: [],
  watchChannel: {
    eventMethod: 'session.event',
    gapMethod: 'session.gap',
    channelOf: params => params.watch_id,
    sessionOf: params => params.session_id,
    seqOf: params => params.seq,
    gapParams: ({ channel, session, latestSeq, reason }) => ({
      watch_id: channel, session_id: session, reason, latest_seq: latestSeq,
    }),
  },
}

const INITIALIZE = { client: { name: 'test', version: '1.0.0' }, protocol_version: 1 }
const IDENTITY = {
  profile: 'test',
  profile_id: 'b'.repeat(32),
  profile_dir: '/a'.padEnd(128, 'a'),
  home_dir: '/home/test',
  incarnation_id: 'a'.repeat(32),
  started_at_unix_ms: Date.now(),
}
const POSIX = { skip: process.platform === 'win32' ? 'Private Unix sockets' : false }

function product(overrides = {}) {
  return defineProduct({ ...PRODUCT, ...overrides })
}

async function fixture(t, options = {}, productOverrides = {}) {
  const root = await mkdtemp(join(tmpdir(), 'app-server-kit-'))
  t.after(() => rm(root, { recursive: true, force: true }))
  const directory = join(root, 'run')
  const app = await startTransport({
    product: product(productOverrides),
    directory,
    identity: IDENTITY,
    methods: options.methods ?? {},
    capabilities: Object.keys(options.methods ?? {}),
    features: {},
    ...options,
  })
  t.after(() => app.close())
  return { ...app, directory }
}

async function peer(t, endpoint) {
  const socket = endpoint.startsWith('unix://') ? createConnection(endpoint.slice(7))
    : createConnection(Number(new URL(endpoint).port), '127.0.0.1')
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

test('encodes NDJSON frames and decodes them across chunk boundaries', () => {
  const decoder = new FrameDecoder()
  const first = encodeFrame({ id: 1, method: 'ping', params: {} })
  assert.equal(first.at(-1), 10)
  assert.deepEqual(JSON.parse(first.toString()), { jsonrpc: '2.0', id: 1, method: 'ping', params: {} })
  // Split one frame at every byte boundary.
  for (let index = 1; index < first.length; index++) {
    const chunked = new FrameDecoder()
    const head = chunked.push(first.subarray(0, index))
    const tail = chunked.push(first.subarray(index))
    assert.deepEqual([...head.frames, ...tail.frames].map(frame => frame.toString()), [first.subarray(0, -1).toString()])
    assert.equal(head.overflow, false)
    assert.equal(tail.overflow, false)
  }
  // Multiple frames plus an incomplete tail in one chunk.
  const batch = Buffer.concat([first, first, first.subarray(0, 5)])
  const { frames, overflow } = decoder.push(batch)
  assert.equal(frames.length, 2)
  assert.equal(overflow, false)
  assert.deepEqual(decoder.push(first.subarray(5)).frames.length, 1)
  // Oversized partial frame.
  const overflowed = new FrameDecoder({ maxFrameBytes: 8 })
  assert.deepEqual(overflowed.push(Buffer.alloc(9, 97)), { frames: [], overflow: true })
  assert.deepEqual(overflowed.push(Buffer.from('{}\n')), { frames: [Buffer.from('{}')], overflow: false })
})

test('windows pipe support is explicitly unavailable off Windows', {
  skip: process.platform === 'win32' ? 'Exercised on Windows' : false,
}, async () => {
  await assert.rejects(startWindowsPipe({}), /require Windows/)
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
  assert.equal(result.home_dir, IDENTITY.home_dir)
  assert.equal(result.protocol_version, 1)
  assert.equal(result.product, 'test')
  assert.equal(result.display_name, 'Test')
  assert.equal(result.projection, 'whalerein/app-server/v1')
  assert.equal(result.server_version, '0.1.0')
  assert.ok(result.capabilities.includes('rpc.bulk'))
  assert.equal((await client.call('initialize', INITIALIZE)).error.code, ERROR.INVALID_REQUEST)
  assert.equal((await client.call('ping')).result.incarnation_id, IDENTITY.incarnation_id)
  assert.equal((await client.call('queue.read')).error.code, ERROR.UNSUPPORTED_CAPABILITY)
  assert.equal((await client.call('constructor')).error.code, ERROR.METHOD_NOT_FOUND)
  // Fencing is mandatory on fenced methods.
  assert.equal((await client.call('session.send', {})).error.code, ERROR.INVALID_PARAMS)
  assert.equal((await client.call('session.send', { expected_incarnation_id: 'old' })).error.code, ERROR.INCARNATION_MISMATCH)
  assert.equal(sent, 0)
  assert.deepEqual((await client.call('session.send', { expected_incarnation_id: IDENTITY.incarnation_id })).result, { sent: 1 })
  assert.deepEqual((await client.call('session.state')).error, { code: ERROR.NOT_FOUND, message: 'not_found' })
  assert.deepEqual((await client.call('session.list')).error, { code: ERROR.UNAVAILABLE, message: 'unavailable' })
  assert.equal((await client.call('session.history')).error.code, ERROR.RESPONSE_TOO_LARGE)
  await server.close()
  await assert.rejects(lstat(path), { code: 'ENOENT' })
})

test('rejects initialize when the identity cannot name the mandatory handshake fields', async () => {
  const root = await mkdtemp(join(tmpdir(), 'app-server-kit-'))
  try {
    await assert.rejects(
      startTransport({ product: product(), directory: join(root, 'run'), identity: { ...IDENTITY, home_dir: undefined } }),
      /identity\.home_dir/,
    )
    await assert.rejects(
      startTransport({ product: product(), directory: join(root, 'run'), identity: { ...IDENTITY, profile_id: undefined } }),
      /identity\.profile_id/,
    )
    await assert.rejects(startTransport({ directory: join(root, 'run'), identity: IDENTITY }), /product spec/)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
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
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'ping' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'initialize', params: INITIALIZE }) + '\n')
  assert.equal((await client.call('ping')).error.code, ERROR.INVALID_REQUEST)
  const { result } = await client.call('initialize', INITIALIZE)
  assert.equal(result.protocol_version, 1)
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'ping' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'constructor' }) + '\n')
  client.socket.write(JSON.stringify({ jsonrpc: '2.0', method: 'session.state', params: { session_id: 'fixture' } }) + '\n')
  assert.deepEqual((await client.call('session.state', { session_id: 'fixture' })).result, { running: false })
})

test('closes protocol mismatches and connections that never initialize', POSIX, async t => {
  const server = await fixture(t, { limits: { initTimeoutMs: 50 } })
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
    limits: { watchLimit: 32 },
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
  let resolveClosed
  const closed = new Promise(resolve => { resolveClosed = resolve })
  const server = await fixture(t, {
    limits: { watchLimit: 1 },
    methods: {
      'session.watch': ({ key }, client) => {
        watch.set(key, client)
        client.cleanups.add(() => {
          watch.delete(key)
          if (key === 'slow') resolveClosed()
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
    let resolveWritten
    const written = new Promise(resolve => { resolveWritten = resolve })
    watch.get('fast').notify('session.event', {
      watch_id: 'fast', session_id: 's', seq, event: 'v',
    }, resolveWritten)
    assert.equal((await fast.read()).params.seq, seq)
    assert.equal(typeof await written, 'bigint')
  }
  slow.socket.resume()
  assert.equal((await slow.read()).method, 'session.event')
  const gap = await slow.read()
  assert.equal(gap.method, 'session.gap')
  assert.equal(gap.params.latest_seq, 3)
  assert.deepEqual(slowHandoffs, [1])
  slow.socket.destroy()
  await closed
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

test('replays client_request_id mutations and rejects digest reuse', POSIX, async t => {
  let calls = 0
  let outcome = 'accepted'
  const server = await fixture(t, {
    methods: {
      'session.send': () => ({ outcome, message_id: `m${++calls}` }),
    },
  }, { dedupedMethods: ['session.send'] })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const params = { expected_incarnation_id: IDENTITY.incarnation_id, client_request_id: 'req-1', content: 'hi' }
  const first = (await client.call('session.send', params)).result
  assert.deepEqual(first, { outcome: 'accepted', message_id: 'm1' })
  const replay = (await client.call('session.send', params)).result
  assert.deepEqual(replay, { outcome: 'accepted', message_id: 'm1', replayed: true })
  assert.equal(calls, 1)
  // Same ID with a different payload is a guard mismatch.
  assert.equal((await client.call('session.send', { ...params, content: 'different' })).error.code, ERROR.GUARD_MISMATCH)
  // Unknown outcomes are not cached, so a retry re-executes.
  outcome = 'unknown'
  const uncertain = { ...params, client_request_id: 'req-2' }
  assert.deepEqual((await client.call('session.send', uncertain)).result, { outcome: 'unknown', message_id: 'm2' })
  assert.deepEqual((await client.call('session.send', uncertain)).result, { outcome: 'unknown', message_id: 'm3' })
  // Replays still require a matching incarnation fence.
  assert.equal((await client.call('session.send', { ...params, expected_incarnation_id: 'old' })).error.code, ERROR.INCARNATION_MISMATCH)
  // Absent client_request_id keeps executing.
  await client.call('session.send', { expected_incarnation_id: IDENTITY.incarnation_id })
  await client.call('session.send', { expected_incarnation_id: IDENTITY.incarnation_id })
  assert.equal(calls, 5)
})

test('dedupes bulk.exec payloads through the same dispatch gate', POSIX, async t => {
  let calls = 0
  const server = await fixture(t, {
    methods: {
      'session.send': () => ({ outcome: 'accepted', message_id: `m${++calls}` }),
    },
  }, { dedupedMethods: ['session.send'], bulkMethods: ['session.send'] })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const params = { expected_incarnation_id: IDENTITY.incarnation_id, client_request_id: 'req-9', content: 'x' }
  const first = (await client.call('bulk.exec', { method: 'session.send', params })).result.result
  const replay = (await client.call('bulk.exec', { method: 'session.send', params })).result.result
  assert.deepEqual(first, { outcome: 'accepted', message_id: 'm1' })
  assert.deepEqual(replay, { outcome: 'accepted', message_id: 'm1', replayed: true })
  assert.equal(calls, 1)
  // Staged bulk uploads take the same path.
  const payload = JSON.stringify(params)
  const { result: opened } = await client.call('bulk.open', { method: 'session.send', size: payload.length })
  await client.call('bulk.write', { id: opened.id, offset: 0, data: Buffer.from(payload).toString('base64') })
  assert.deepEqual((await client.call('bulk.exec', { id: opened.id })).result.result, {
    outcome: 'accepted', message_id: 'm1', replayed: true,
  })
  assert.equal(calls, 1)
})

test('interleaves approval notifications and a staged 10 MiB bulk reply on one socket', POSIX, async t => {
  const size = 10 * 1024 * 1024
  const chunk = 2 * 1024 * 1024
  const digest = createHash('sha256')
  const arbiter = createApprovalArbiter()
  t.after(() => arbiter.close())
  const server = await fixture(t, {
    methods: {
      ...arbiter.methods,
      'fixture.stream': () => ({ data: 'z'.repeat(size) }),
    },
  }, { bulkMethods: ['fixture.stream'] })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const { result: { subscription_id } } = await client.call('approval.subscribe', { session_id: 'fixture' })
  const { result: staged } = await client.call('bulk.exec', { method: 'fixture.stream', params: {} })
  assert.ok(staged.size > size)
  let announced = false
  let offset = 0
  while (offset < staged.size) {
    client.write('bulk.read', { id: staged.id, offset })
    if (!announced && offset >= chunk) {
      announced = true
      void arbiter.requestApproval({ agent: { session: { id: 'fixture' } } }, () => 'allowed-once')
    }
    let response
    do {
      response = await client.read()
      if (response.method === 'approval.changed') {
        assert.equal(response.params.subscription_id, subscription_id)
        assert.ok(['asked', 'resolved'].includes(response.params.kind))
      }
    } while (response.method)
    const bytes = Buffer.from(response.result.data, 'base64')
    digest.update(bytes)
    assert.ok(bytes.length <= chunk)
    offset += bytes.length
  }
  assert.equal(offset, staged.size)
  assert.ok(announced)
  assert.equal(digest.digest('hex').length, 64)
  await client.call('bulk.close', { id: staged.id })
})

test('closes cleanly and rejects new connections', POSIX, async t => {
  const server = await fixture(t, { methods: { 'session.state': () => ({}) } })
  const client = await peer(t, server.endpoint)
  await client.call('initialize', INITIALIZE)
  const closed = once(client.socket, 'close')
  await server.close()
  await closed
  const again = createConnection(server.endpoint.slice(7))
  again.on('error', () => {})
  t.after(() => again.destroy())
  await assert.rejects(once(again, 'connect'))
})
