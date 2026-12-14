// WebSocket frame codec shared by the container-owned integration drivers.
//
// The wire contract is defined by services/access/internal/ws/frame.go:
// big-endian u8 version, u8 type, u16 flags, u64 message id, u64 seq,
// u64 deadline, u32 error code, then length-prefixed channel, correlation and
// body. Bodies are opaque protobuf payloads; drivers never decode them.

import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'

const require = createRequire(new URL('../../../../package.json', import.meta.url))
const WebSocket = require('ws')

export const VERSION = 1
export const SUBPROTOCOL = 'whalerein.v1'
export const MAX_FRAME = 1 << 20

export const Type = Object.freeze({
  Subscribe: 1,
  Unsubscribe: 2,
  Publish: 3,
  Deliver: 4,
  Ack: 5,
  Ping: 6,
  Pong: 7,
  Reauth: 8,
  Close: 9,
})

export function encodeFrame(frame) {
  const channel = Buffer.from(frame.channel ?? '', 'utf8')
  const correlation = Buffer.from(frame.correlation ?? '', 'utf8')
  const body = Buffer.from(frame.body ?? [])
  // Fixed header plus the three big-endian length prefixes.
  const total = 32 + 2 + channel.length + 2 + correlation.length + 4 + body.length
  if (total > MAX_FRAME) throw new Error('frame exceeds the wire bound')
  const raw = Buffer.alloc(total)
  raw.writeUInt8(VERSION, 0)
  raw.writeUInt8(frame.type, 1)
  raw.writeUInt16BE(frame.flags ?? 0, 2)
  raw.writeBigUInt64BE(BigInt(frame.messageId ?? 0), 4)
  raw.writeBigUInt64BE(BigInt(frame.seq ?? 0), 12)
  raw.writeBigUInt64BE(BigInt(Math.trunc(frame.deadlineMs ?? 0)), 20)
  raw.writeUInt32BE(frame.errorCode ?? 0, 28)
  let offset = 32
  raw.writeUInt16BE(channel.length, offset)
  offset += 2
  channel.copy(raw, offset)
  offset += channel.length
  raw.writeUInt16BE(correlation.length, offset)
  offset += 2
  correlation.copy(raw, offset)
  offset += correlation.length
  raw.writeUInt32BE(body.length, offset)
  offset += 4
  body.copy(raw, offset)
  return raw
}

export function decodeFrame(raw) {
  if (raw.length < 40) throw new Error('frame is truncated')
  if (raw.readUInt8(0) !== VERSION) throw new Error('unsupported frame version')
  let offset = 32
  const channelLength = raw.readUInt16BE(offset)
  offset += 2
  const channel = raw.subarray(offset, offset + channelLength).toString('utf8')
  offset += channelLength
  const correlationLength = raw.readUInt16BE(offset)
  offset += 2
  const correlation = raw.subarray(offset, offset + correlationLength).toString('utf8')
  offset += correlationLength
  const bodyLength = raw.readUInt32BE(offset)
  offset += 4
  return {
    type: raw.readUInt8(1),
    flags: raw.readUInt16BE(2),
    messageId: raw.readBigUInt64BE(4),
    seq: raw.readBigUInt64BE(12),
    deadlineMs: Number(raw.readBigInt64BE(20)),
    errorCode: raw.readUInt32BE(28),
    channel,
    correlation,
    body: raw.subarray(offset, offset + bodyLength),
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
