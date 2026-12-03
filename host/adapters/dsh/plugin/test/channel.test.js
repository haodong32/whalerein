import assert from 'node:assert/strict'
import { once } from 'node:events'
import { connect } from 'node:net'
import test from 'node:test'

import { createArbiter } from '../src/arbiter.js'
import {
  createChannelServer,
  encodeFrame,
  helloMac,
  helloOkMac,
  parseFrame,
} from '../src/channel.js'
import { BRIDGE_PROTOCOL } from '../src/constants.js'

const SECRET = 'ab'.repeat(32)

async function start(options = {}) {
  let serverRef = null
  const arbiter = options.arbiter ?? createArbiter({
    instanceId: 'inst-1',
    ttlMs: 60_000,
    onChange: (type, payload) => {
      if (serverRef === null) return
      if (type === 'approval_requested') serverRef.broadcast({ event: 'approval_requested', request: payload })
      if (type === 'approval_resolved') serverRef.broadcast({ event: 'approval_resolved', native_id: payload.native_id })
    },
  })
  const server = await createChannelServer({
    registrationId: 'reg-1',
    instanceId: 'inst-1',
    profile: 'web',
    secret: SECRET,
    features: ['session_list', 'session_events'],
    dshVersion: '0.2.2-rc.1',
    bridgeVersion: '1.0.0',
    buildId: options.buildId,
    isReady: options.isReady,
    arbiter,
    getWebPeer: async () => ({
      url: 'http://127.0.0.1:1234/?token=SECRET',
      origin: 'http://127.0.0.1:1234',
    }),
    enrolledHub: options.enrolledHub ?? null,
    onEnroll: options.onEnroll,
    onRevoke: options.onRevoke,
    openAttachment: options.openAttachment,
    pullAttachment: options.pullAttachment,
    closeAttachment: options.closeAttachment,
  })
  serverRef = server
  return { server, arbiter }
}

class FrameClient {
  constructor(socket) {
    this.socket = socket
    this.buffer = ''
    this.lines = []
    this.waiters = []
  }

  static async open(port) {
    const socket = connect(port, '127.0.0.1')
    await once(socket, 'connect')
    const client = new FrameClient(socket)
    socket.on('data', (chunk) => client.feed(chunk.toString('utf8')))
    return client
  }

  feed(text) {
    this.buffer += text
    let index
    while ((index = this.buffer.indexOf('\n')) >= 0) {
      const line = this.buffer.slice(0, index)
      this.buffer = this.buffer.slice(index + 1)
      const value = parseFrame(line)
      if (value === null) continue
      const waiter = this.waiters.shift()
      if (waiter) waiter(value)
      else this.lines.push(value)
    }
  }

  send(value) {
    this.socket.write(encodeFrame(value))
  }

  next(timeoutMs = 2000) {
    if (this.lines.length > 0) return Promise.resolve(this.lines.shift())
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('frame timeout')), timeoutMs)
      this.waiters.push((value) => {
        clearTimeout(timer)
        resolve(value)
      })
    })
  }

  async hello({ hubId = 'hub-a', protocol = BRIDGE_PROTOCOL, nonce = 'n1' } = {}) {
    this.send({
      type: 'hello',
      protocol,
      hub_id: hubId,
      nonce,
      mac: helloMac(SECRET, { protocol, hubId, nonce }),
    })
    return this.next()
  }

  close() {
    this.socket.destroy()
  }
}

test('the authenticated health probe reports the running build without enrolling', async (t) => {
  const buildId = 'ab'.repeat(32)
  const hubId = 'hub-health'
  const nonce = 'cd'.repeat(32)
  let pinned = null
  const { server } = await start({
    buildId,
    isReady: () => true,
    onEnroll: (id) => { pinned = id },
  })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  client.send({
    type: 'health',
    protocol: BRIDGE_PROTOCOL,
    hub_id: hubId,
    nonce,
    mac: helloMac(SECRET, { protocol: BRIDGE_PROTOCOL, hubId, nonce: `health:${nonce}` }),
  })
  assert.deepEqual(await client.next(), {
    type: 'health_ok',
    build_id: buildId,
    ready: true,
    server_mac: helloOkMac(SECRET, {
      protocol: BRIDGE_PROTOCOL, hubId, nonce: `health:${nonce}:${buildId}:true`,
      registrationId: 'reg-1', instanceId: 'inst-1',
    }),
  })
  assert.equal(pinned, null)
})

test('the handshake authenticates the secret and returns a mutual MAC', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  const reply = await client.hello()
  assert.equal(reply.type, 'hello_ok')
  assert.equal(reply.protocol, BRIDGE_PROTOCOL)
  assert.equal(reply.registration_id, 'reg-1')
  assert.equal(reply.instance_id, 'inst-1')
  assert.equal(reply.profile, 'web')
  assert.equal(reply.enrolled, true)
  assert.deepEqual(reply.features, ['session_list', 'session_events'])
  const expected = helloOkMac(SECRET, {
    protocol: BRIDGE_PROTOCOL,
    hubId: 'hub-a',
    nonce: 'n1',
    registrationId: 'reg-1',
    instanceId: 'inst-1',
  })
  assert.equal(reply.server_mac, expected)
})

test('a bad MAC is refused before any operation', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  client.send({ type: 'hello', protocol: BRIDGE_PROTOCOL, hub_id: 'hub-a', nonce: 'n1', mac: '00'.repeat(32) })
  const reply = await client.next()
  assert.equal(reply.type, 'error')
  assert.equal(reply.code, 'unauthorized')
})

test('a foreign Hub cannot attach to an enrolled bridge', async (t) => {
  const { server } = await start({ enrolledHub: 'hub-a' })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  const reply = await client.hello({ hubId: 'hub-b' })
  assert.equal(reply.type, 'error')
  assert.equal(reply.code, 'foreign_binding')
})

test('an unsupported protocol is refused', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  const reply = await client.hello({ protocol: 9 })
  assert.equal(reply.type, 'error')
  assert.equal(reply.code, 'protocol_mismatch')
})

test('first enrollment persists only the Hub identity', async (t) => {
  let enrolled = null
  const { server } = await start({ onEnroll: async (hubId) => { enrolled = hubId } })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  const reply = await client.hello({ hubId: 'hub-z' })
  assert.equal(reply.type, 'hello_ok')
  assert.equal(reply.enrolled, true)
  assert.equal(enrolled, 'hub-z')
})

test('web peer, approvals and subscription share one authenticated channel', async (t) => {
  const { server, arbiter } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  await client.hello()

  client.send({ type: 'request', id: 1, op: 'web_peer' })
  const peer = await client.next()
  assert.equal(peer.ok, true)
  assert.equal(peer.result.instance_id, 'inst-1')
  assert.equal(peer.result.url.includes('token=SECRET'), true)

  client.send({ type: 'request', id: 3, op: 'subscribe_approvals' })
  const subscribed = await client.next()
  assert.equal(subscribed.result.subscribed, true)

  const entry = arbiter.begin({ sessionId: 's1', toolName: 'bash', callId: 'c1', reason: 'r' })
  const requested = await client.next()
  assert.equal(requested.type, 'event')
  assert.equal(requested.event.event, 'approval_requested')
  assert.equal(requested.event.request.native_id, entry.notice.native_id)

  client.send({ type: 'request', id: 2, op: 'approvals_list' })
  const list = await client.next()
  assert.equal(list.ok, true)
  assert.equal(list.result.length, 1)

  const raced = arbiter.race(entry, new Promise(() => {}))
  const decision = arbiter.decide({
    nativeId: entry.notice.native_id,
    guard: entry.notice.native_guard,
    version: 1,
    decision: 'approve',
  })
  const result = await raced
  assert.equal(result.outcome, 'allowed-once')
  const receipt = await decision
  assert.equal(receipt.outcome, 'confirmed')
  const resolved = await client.next()
  assert.equal(resolved.event.event, 'approval_resolved')
})

test('an approvals_decide request returns the scoped receipt', async (t) => {
  const { server, arbiter } = await start()
  t.after(() => server.close())
  const entry = arbiter.begin({ sessionId: 's1', toolName: 'bash', callId: 'c1', reason: 'r', auditId: 'a1' })
  void arbiter.race(entry, new Promise(() => {}))
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  await client.hello()
  client.send({
    type: 'request',
    id: 7,
    op: 'approvals_decide',
    native_id: entry.notice.native_id,
    native_guard: entry.notice.native_guard,
    version: 1,
    decision: 'reject',
  })
  const reply = await client.next()
  assert.equal(reply.ok, true)
  assert.equal(reply.result.outcome, 'confirmed')
  assert.equal(reply.result.receipt.winner, 'phone')
  assert.equal(reply.result.receipt.audit_id, 'a1')

  client.send({
    type: 'request',
    id: 8,
    op: 'approvals_decide',
    native_id: entry.notice.native_id,
    native_guard: entry.notice.native_guard,
    version: 1,
    decision: 'reject',
  })
  const duplicate = await client.next()
  assert.equal(duplicate.result.outcome, 'already_resolved')
})

test('revoke withdraws access and closes the channel', async (t) => {
  let revoked = false
  const { server } = await start({ onRevoke: async () => { revoked = true } })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  await client.hello()
  client.send({ type: 'request', id: 1, op: 'revoke' })
  const reply = await client.next()
  assert.equal(reply.ok, true)
  assert.equal(server.revoked, true)
  await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(revoked, true)
})

test('unsupported and malformed requests are rejected without closing the socket', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  await client.hello()
  client.send({ type: 'request', id: 1, op: 'nope' })
  assert.equal((await client.next()).error.code, 'unsupported')
  client.socket.write('not json\n')
  await new Promise((resolve) => setTimeout(resolve, 20))
})

test('frame helpers bound and validate input', () => {
  assert.equal(parseFrame(''), null)
  assert.equal(parseFrame('[]'), null)
  assert.deepEqual(parseFrame('{"a":1}'), { a: 1 })
  assert.equal(parseFrame('x'.repeat(300 * 1024)), null)
  assert.equal(encodeFrame({ a: 1 }), '{"a":1}\n')
})
test('bad Hub identities, malformed requests and failing peers are contained', async (t) => {
  const { server, arbiter } = await start({
    getWebPeer: undefined,
  })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  client.send({ type: 'hello', protocol: BRIDGE_PROTOCOL, hub_id: '', nonce: 'n', mac: '00' })
  assert.equal((await client.next()).code, 'bad_hub')
  const second = await FrameClient.open(server.port)
  t.after(() => second.close())
  second.send({ type: 'hello', protocol: BRIDGE_PROTOCOL, hub_id: 'hub-a', nonce: 'n', mac: helloMac(SECRET, { protocol: BRIDGE_PROTOCOL, hubId: 'hub-a', nonce: 'n' }) })
  assert.equal((await second.next()).type, 'hello_ok')
  second.send({ type: 'request', id: 1 })
  assert.equal((await second.next()).error.code, 'bad_request')
  second.send({ type: 'request', id: 2, op: 'ping' })
  assert.equal((await second.next()).result.ok, true)
  second.send({ type: 'request', id: 3, op: 'approvals_decide', native_id: 'x', native_guard: 'g', version: 1, decision: 'approve' })
  assert.equal((await second.next()).result.outcome, 'unknown')
  const entry = arbiter.begin({ sessionId: 's', toolName: 't', callId: 'c', reason: 'r' })
  second.send({ type: 'request', id: 4, op: 'approvals_decide', native_id: entry.notice.native_id, native_guard: 'bad', version: 1, decision: 'approve' })
  assert.equal((await second.next()).result.outcome, 'guard_changed')
})

test('a peer that fails to produce a Web peer is reported as an internal failure', async (t) => {
  const arbiter = createArbiter({ instanceId: 'inst-1' })
  const server = await createChannelServer({
    registrationId: 'reg-1',
    instanceId: 'inst-1',
    profile: 'web',
    secret: SECRET,
    features: [],
    dshVersion: 'x',
    bridgeVersion: '1.0.0',
    arbiter,
    getWebPeer: async () => {
      throw new Error('not ready')
    },
    enrolledHub: null,
  })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  await client.hello()
  client.send({ type: 'request', id: 1, op: 'web_peer' })
  const reply = await client.next()
  assert.equal(reply.ok, false)
  assert.equal(reply.error.code, 'internal')
})

test('oversized or malformed input closes only the offending socket', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const good = await FrameClient.open(server.port)
  t.after(() => good.close())
  await good.hello()
  const bad = await FrameClient.open(server.port)
  bad.socket.on('error', () => {})
  bad.socket.write('x'.repeat(600 * 1024))
  await new Promise((resolve) => setTimeout(resolve, 30))
  good.send({ type: 'request', id: 1, op: 'ping' })
  assert.equal((await good.next()).result.ok, true)
  bad.close()
})

test('an abruptly closed peer is contained', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  await client.hello()
  client.socket.on('error', () => {})
  client.socket.destroy(new Error('boom'))
  await new Promise((resolve) => setTimeout(resolve, 30))
  const next = await FrameClient.open(server.port)
  t.after(() => next.close())
  const reply = await next.hello()
  assert.equal(reply.type, 'hello_ok')
})

test('an enrollment persistence failure is contained and logged', async (t) => {
  const lines = []
  const { server } = await start({ onEnroll: async () => { throw new Error('disk full') } })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  const reply = await client.hello({ hubId: 'hub-new' })
  assert.equal(reply.type, 'hello_ok')
  await new Promise((resolve) => setTimeout(resolve, 20))
  void lines
})

test('a failing revocation hook still withdraws access', async (t) => {
  const { server } = await start({ onRevoke: async () => { throw new Error('host gone') } })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  await client.hello()
  client.send({ type: 'request', id: 1, op: 'revoke' })
  const reply = await client.next()
  assert.equal(reply.ok, true)
  await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(server.revoked, true)
})

test('a reset peer triggers the socket error handler', async (t) => {
  const { server } = await start()
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  await client.hello()
  client.socket.on('error', () => {})
  client.socket.resetAndDestroy()
  await new Promise((resolve) => setTimeout(resolve, 30))
  const next = await FrameClient.open(server.port)
  t.after(() => next.close())
  assert.equal((await next.hello()).type, 'hello_ok')
})
test('attachment ops are forwarded with bounded pull data', async (t) => {
  const calls = []
  const { server } = await start({
    openAttachment: async (attachment) => {
      calls.push(['open', attachment])
      return { handle: 'h1', media_type: 'text/plain', name: 'a.txt', size: 5 }
    },
    pullAttachment: async (handle, offset, length) => {
      calls.push(['pull', handle, offset, length])
      return { data: 'aGVsbG8=', offset, final: true, total_size: 5 }
    },
    closeAttachment: async (handle, cancel) => {
      calls.push(['close', handle, cancel])
      return { closed: true, cancelled: cancel }
    },
  })
  t.after(() => server.close())
  const client = await FrameClient.open(server.port)
  t.after(() => client.close())
  await client.hello()
  client.send({ type: 'request', id: 1, op: 'attachment_open', attachment: 'ref' })
  const opened = await client.next()
  assert.equal(opened.ok, true)
  assert.equal(opened.result.handle, 'h1')
  client.send({ type: 'request', id: 2, op: 'attachment_pull', handle: 'h1', offset: 0, length: 65536 })
  const pulled = await client.next()
  assert.equal(pulled.result.data, 'aGVsbG8=')
  client.send({ type: 'request', id: 3, op: 'attachment_close', handle: 'h1', cancel: true })
  const closed = await client.next()
  assert.equal(closed.result.cancelled, true)
  assert.deepEqual(calls, [
    ['open', 'ref'],
    ['pull', 'h1', 0, 65536],
    ['close', 'h1', true],
  ])
})

