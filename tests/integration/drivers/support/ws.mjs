// WebSocket frame codec shared by the container-owned integration drivers.
// Backed by the canonical protobuf descriptor whalerein.v1.WsFrame.

import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { fileURLToPath } from 'node:url'
import protobuf from 'protobufjs'

const require = createRequire(new URL('../../../../package.json', import.meta.url))
const WebSocket = require('ws')

const PROTO_PATH = fileURLToPath(
  new URL('../../../../proto/v1/bindings/js/whalerein.json', import.meta.url),
)
const protoRoot = protobuf.Root.fromJSON(JSON.parse(readFileSync(PROTO_PATH, 'utf8')))
const wsFrameType = protoRoot.lookupType('whalerein.v1.WsFrame')
const eventEnvelopeType = protoRoot.lookupType('whalerein.v1.EventEnvelope')

export const SUBPROTOCOL = 'whalerein.v1'
export const MAX_FRAME = 1 << 20

export const Type = Object.freeze({
  Subscribe: 1,
  Unsubscribe: 2,
  Publish: 3,
  Deliver: 4,
  Ack: 5,
  Reauth: 8,
})

export function encodeFrame(frame) {
  const payload = {
    type: frame.type,
    flags: frame.flags ?? 0,
    message_id: frame.messageId != null ? Number(frame.messageId) : 0,
    deadline_unix_ms: Math.trunc(frame.deadlineMs ?? 0),
    error_code: frame.errorCode ?? 0,
    channel: frame.channel ?? '',
    correlation: frame.correlation ? Buffer.from(frame.correlation, 'utf8') : undefined,
    body: frame.body ? Buffer.from(frame.body) : undefined,
  }
  const raw = Buffer.from(wsFrameType.encode(wsFrameType.create(payload)).finish())
  if (raw.length > MAX_FRAME) throw new Error('frame exceeds the wire bound')
  return raw
}

// encodeEventEnvelope builds one relay event body. The integration peer uses
// the same relay epoch and identity fields the real Host and Device emit.
export function encodeEventEnvelope({ hostId, deviceId, nonce, ciphertext, relayVersion = 6 }) {
  return Buffer.from(
    eventEnvelopeType
      .encode(
        eventEnvelopeType.create({
          host_id: hostId,
          device_id: deviceId,
          channel_id: 'integration-channel',
          nonce: Buffer.from(nonce),
          ciphertext: Buffer.from(ciphertext),
          created_at_unix_ms: Date.now(),
          relay_version: relayVersion,
        }),
      )
      .finish(),
  )
}

export function decodeFrame(raw) {
  if (!raw || raw.length === 0 || raw.length > MAX_FRAME) {
    throw new Error('invalid frame size')
  }
  const msg = wsFrameType.decode(raw)
  return {
    type: msg.type,
    flags: msg.flags ?? 0,
    messageId: BigInt(msg.message_id ? msg.message_id.toString() : '0'),
    deadlineMs: msg.deadline_unix_ms ? Number(msg.deadline_unix_ms.toString()) : 0,
    errorCode: msg.error_code ?? 0,
    channel: msg.channel ?? '',
    correlation: msg.correlation ? Buffer.from(msg.correlation).toString('utf8') : '',
    body: msg.body ? Buffer.from(msg.body) : Buffer.alloc(0),
  }
}

// Authorization header for one principal. Hosts present the per-enrollment
// credential; devices present their signed permit (or the standalone token).
export function authorization(kind, id, credential) {
  if (kind === 'host') return `Bearer host:${id}:${credential}`
  return `Bearer ${credential}`
}

export async function connect({ url, kind, id, credential, timeoutMs = 5000 }) {
  const options = {
    headers: { Authorization: authorization(kind, id, credential) },
    handshakeTimeout: timeoutMs,
    perMessageDeflate: false,
  }
  const caFile = process.env.WHALEREIN_TEST_WS_CA
  if (caFile) options.ca = readFileSync(caFile)
  const socket = new WebSocket(url, SUBPROTOCOL, options)
  await new Promise((resolve, reject) => {
    socket.once('open', resolve)
    socket.once('unexpected-response', (_request, response) => {
      reject(new Error(`handshake rejected with ${response.statusCode}`))
    })
    socket.once('error', reject)
  })
  let nextMessageId = 1n
  const pending = []
  function take(predicate) {
    for (let index = 0; index < pending.length; index += 1) {
      if (predicate(pending[index])) return pending.splice(index, 1)[0]
    }
    return null
  }
  socket.on('message', (data) => {
    try {
      pending.push(decodeFrame(data))
    } catch {
      // A malformed frame fails the connection's assertions elsewhere.
    }
  })
  return {
    socket,
    nextMessageId() {
      const value = nextMessageId
      nextMessageId += 1n
      return value
    },
    send(frame) {
      socket.send(encodeFrame(frame))
    },
    async waitFor(predicate, timeoutMs = 5000) {
      const deadline = Date.now() + timeoutMs
      for (;;) {
        const found = take(predicate)
        if (found) return found
        if (Date.now() > deadline) throw new Error('frame timeout')
        await new Promise((resolve) => setTimeout(resolve, 5))
      }
    },
    async subscribe(channel) {
      const messageId = this.nextMessageId()
      this.send({ type: Type.Subscribe, messageId, channel })
      const reply = await this.waitFor(
        (frame) => frame.type === Type.Ack && frame.messageId === messageId,
      )
      if (reply.errorCode !== 0) throw new Error(`subscribe ${channel} refused (${reply.errorCode})`)
    },
    async publish(channel, body, { reliable = true, correlation = '' } = {}) {
      const messageId = reliable ? this.nextMessageId() : 0n
      this.send({
        type: Type.Publish,
        messageId,
        channel,
        correlation,
        body,
        deadlineMs: Date.now() + 30000,
      })
      if (!reliable) return null
      const reply = await this.waitFor(
        (frame) => frame.type === Type.Ack && frame.messageId === messageId,
      )
      if (reply.errorCode !== 0) throw new Error(`publish ${channel} refused (${reply.errorCode})`)
      return messageId
    },
    ack(messageId) {
      this.send({ type: Type.Ack, messageId })
    },
    close() {
      socket.close()
    },
  }
}

export function textBody(value) {
  return Buffer.from(JSON.stringify(value), 'utf8')
}
