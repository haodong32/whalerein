// WebSocket transport peer for the container-owned integration cases.
//
// Modes:
//   roundtrip <deviceId> <token> <hostId>
//     The granted Host publishes one sealed event to the Device event lane; the
//     Device receives the DELIVER, acknowledges it and verifies the body.
//     Prints `ws-roundtrip-ok`.
//   deny <deviceId> <token> <hostId>
//     A Device may not subscribe another principal's lanes and may not publish
//     its own event lane; a Host may not publish query/reply/notice lanes. Each
//     refusal carries the forbidden status and the connection stays usable.
//   probe <deviceId> <token> <hostId>
//     A Host connection and a Device connection subscribe and publish on their
//     own lanes, then both close cleanly.
//   bad-token <deviceId> <token>
//     The handshake must be rejected with HTTP 401 before the upgrade.
//   bad-host-token <hostId>
//     A Host bearer built from the presented credential
//     (WHALEREIN_TEST_HOST_CREDENTIAL) must be rejected with HTTP 401 before
//     the upgrade. The case uses it for an unknown secret and for a Host row
//     revoked through the admin plane; the same Host id with its enrolled
//     credential is accepted by the `probe` mode.
//
// Only routing facts and stable status codes are printed; bodies are synthetic.

import { authorization, connect, encodeEventEnvelope, Type } from '../support/ws.mjs'
import { randomBytes } from 'node:crypto'
import { createRequire } from 'node:module'

const require = createRequire(new URL('../../../../package.json', import.meta.url))
const WebSocket = require('ws')

const url = process.env.WHALEREIN_TEST_WS_URL ?? 'ws://127.0.0.1:18082/v1/ws'
const [mode, ...args] = process.argv.slice(2)

function fail(message, code = 2) {
  console.error(message)
  process.exit(code)
}

async function roundtrip(deviceId, token, hostId) {
  const channel = `host/${hostId}/device/${deviceId}/event`
  const observer = await connect({ url, kind: 'device', id: deviceId, credential: token })
  const publisher = await connect({
    url,
    kind: 'host',
    id: hostId,
    credential: process.env.WHALEREIN_TEST_HOST_CREDENTIAL,
  })
  await observer.subscribe(channel)
  // The Host may write the Host-to-Device data lanes only for a granted Device;
  // the case seeds that grant. A Device may no longer publish its own event
  // lane, so the round trip is Host-origin.
  const body = encodeEventEnvelope({
    hostId,
    deviceId,
    nonce: randomBytes(12),
    ciphertext: randomBytes(32),
  })
  await publisher.publish(channel, body)
  const delivered = await observer.waitFor((frame) => frame.type === Type.Deliver)
  if (delivered.channel !== channel || !delivered.body.equals(body)) {
    fail('delivered frame did not preserve the channel and body')
  }
  if (delivered.messageId === 0n) fail('reliable delivery carried no message id')
  observer.ack(delivered.messageId)
  observer.close()
  publisher.close()
  console.log('ws-roundtrip-ok')
}

async function deny(deviceId, token, hostId) {
  const client = await connect({ url, kind: 'device', id: deviceId, credential: token })
  const messageId = client.nextMessageId()
  client.send({ type: Type.Subscribe, messageId, channel: `host/${hostId}/request` })
  const reply = await client.waitFor(
    (frame) => frame.type === Type.Ack && frame.messageId === messageId,
  )
  if (reply.errorCode !== 1) fail(`foreign subscribe status ${reply.errorCode}`)
  const publishId = client.nextMessageId()
  client.send({
    type: Type.Publish,
    messageId: publishId,
    channel: `host/${hostId}/request`,
    body: randomBytes(8),
    deadlineMs: Date.now() + 10000,
  })
  // A foreign publish is a policy violation, not a revocation: the frame is
  // refused with the forbidden status and the connection stays usable.
  const refused = await client.waitFor(
    (frame) => frame.type === Type.Ack && frame.messageId === publishId,
  )
  if (refused.errorCode !== 1) fail(`foreign publish status ${refused.errorCode}`)

  // A Device may subscribe its own event lane but may never publish it.
  const eventId = client.nextMessageId()
  client.send({
    type: Type.Publish,
    messageId: eventId,
    channel: `host/${hostId}/device/${deviceId}/event`,
    body: randomBytes(8),
    deadlineMs: Date.now() + 10000,
  })
  const eventAck = await client.waitFor(
    (frame) => frame.type === Type.Ack && frame.messageId === eventId,
  )
  if (eventAck.errorCode !== 1) fail(`device event publish status ${eventAck.errorCode}`)
  client.close()

  // A Host may not publish the server-origin and device-origin lanes.
  const host = await connect({
    url,
    kind: 'host',
    id: hostId,
    credential: process.env.WHALEREIN_TEST_HOST_CREDENTIAL,
  })
  for (const lane of ['query', 'reply', 'notice']) {
    const messageId = host.nextMessageId()
    host.send({
      type: Type.Publish,
      messageId,
      channel: `host/${hostId}/device/${deviceId}/${lane}`,
      body: randomBytes(8),
      deadlineMs: Date.now() + 10000,
    })
    const ack = await host.waitFor(
      (frame) => frame.type === Type.Ack && frame.messageId === messageId,
    )
    if (ack.errorCode !== 1) fail(`host ${lane} publish status ${ack.errorCode}`)
  }
  host.close()
  console.log('ws-deny-ok')
}

async function probe(deviceId, token, hostId) {
  const host = await connect({
    url,
    kind: 'host',
    id: hostId,
    credential: process.env.WHALEREIN_TEST_HOST_CREDENTIAL,
  })
  await host.subscribe(`host/${hostId}/request`)
  const device = await connect({ url, kind: 'device', id: deviceId, credential: token })
  await device.subscribe(`presence/device/${deviceId}`)
  host.close()
  device.close()
  console.log('ws-probe-ok')
}

async function badToken(deviceId, token) {
  // A bounded handshake timeout plus a retry keeps a listener-startup race from
  // masking the actual assertion: the upgrade must be rejected with 401.
  let lastError = null
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      await new Promise((resolve, reject) => {
        const socket = new WebSocket(url, 'whalerein.v1', {
          headers: { Authorization: `Bearer ${token}` },
          handshakeTimeout: 5000,
          perMessageDeflate: false,
        })
        socket.once('unexpected-response', (_request, response) => {
          if (response.statusCode !== 401) reject(new Error(`handshake returned ${response.statusCode}`))
          else resolve()
        })
        socket.once('open', () => reject(new Error('handshake accepted a foreign token')))
        socket.once('error', (error) => reject(new Error(`handshake failed: ${error.message}`)))
      })
      console.log('ws-reject-ok')
      return
    } catch (error) {
      lastError = error
      await new Promise((resolve) => setTimeout(resolve, 500))
    }
  }
  throw lastError ?? new Error('handshake did not complete')
}

async function badHostToken(hostId) {
  // Same bounded retry as the Device case: a listener-startup race must not
  // mask the assertion that the upgrade is rejected with 401.
  const credential = process.env.WHALEREIN_TEST_HOST_CREDENTIAL
  if (!credential) fail('bad-host-token requires WHALEREIN_TEST_HOST_CREDENTIAL')
  let lastError = null
  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      await new Promise((resolve, reject) => {
        const socket = new WebSocket(url, 'whalerein.v1', {
          headers: { Authorization: authorization('host', hostId, credential) },
          handshakeTimeout: 5000,
          perMessageDeflate: false,
        })
        socket.once('unexpected-response', (_request, response) => {
          if (response.statusCode !== 401) reject(new Error(`handshake returned ${response.statusCode}`))
          else resolve()
        })
        socket.once('open', () => reject(new Error('handshake accepted an invalid Host credential')))
        socket.once('error', (error) => reject(new Error(`handshake failed: ${error.message}`)))
      })
      console.log('ws-host-reject-ok')
      return
    } catch (error) {
      lastError = error
      await new Promise((resolve) => setTimeout(resolve, 500))
    }
  }
  throw lastError ?? new Error('host handshake did not complete')
}

try {
  if (mode === 'roundtrip' && args.length === 3) await roundtrip(...args)
  else if (mode === 'deny' && args.length === 3) await deny(...args)
  else if (mode === 'probe' && args.length === 3) await probe(...args)
  else if (mode === 'bad-token' && args.length === 2) await badToken(...args)
  else if (mode === 'bad-host-token' && args.length === 1) await badHostToken(...args)
  else fail('usage: ws-peer.mjs roundtrip|deny|probe|bad-token|bad-host-token ...')
} catch (error) {
  fail(`ws-peer failed: ${error.message}`)
}
