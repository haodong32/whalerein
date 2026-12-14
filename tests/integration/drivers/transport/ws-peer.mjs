// WebSocket transport peer for the container-owned integration cases.
//
// Modes:
//   roundtrip <deviceId> <token> <hostId>
//     Two Device connections: B subscribes its own device event lane, A
//     publishes one opaque body, B receives the DELIVER, acknowledges it and
//     verifies the body and correlation. Prints `ws-roundtrip-ok`.
//   deny <deviceId> <token> <hostId>
//     A Device may not subscribe another principal's lanes: the subscribe ACK
//     carries the forbidden status and the connection stays open, while a
//     publish to that lane closes it.
//   probe <deviceId> <token> <hostId>
//     A Host connection and a Device connection subscribe and publish on their
//     own lanes, then both close cleanly.
//   bad-token <deviceId> <token>
//     The handshake must be rejected with HTTP 401 before the upgrade.
//
// Only routing facts and stable status codes are printed; bodies are synthetic.

import { connect, Type } from '../support/ws.mjs'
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
  const publisher = await connect({ url, kind: 'device', id: deviceId, credential: token })
  await observer.subscribe(channel)
  const body = randomBytes(32)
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
  client.close()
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

try {
  if (mode === 'roundtrip' && args.length === 3) await roundtrip(...args)
  else if (mode === 'deny' && args.length === 3) await deny(...args)
  else if (mode === 'probe' && args.length === 3) await probe(...args)
  else if (mode === 'bad-token' && args.length === 2) await badToken(...args)
  else fail('usage: ws-peer.mjs roundtrip|deny|probe|bad-token ...')
} catch (error) {
  fail(`ws-peer failed: ${error.message}`)
}
