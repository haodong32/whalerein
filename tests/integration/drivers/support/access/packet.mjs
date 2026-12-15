// Exact WebSocket 5 PUBLISH accounting for the inline/reference relay.
//
// A complete message is one WebSocket PUBLISH. The size that matters is the whole
// encoded packet, not the ciphertext payload: fixed header, remaining-length
// varint, topic length prefix, QoS packet identifier, WebSocket 5 properties and
// payload. Callers must never estimate from ciphertext alone.

import { PluginError } from '../errors.mjs'
import { FRAME_LIMIT_BYTES } from '../contracts/transport.mjs'

/** Bytes needed to encode an WebSocket variable-byte integer. */
export function varintBytes(value) {
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new PluginError('invalid_argument', 'WebSocket length is not a non-negative safe integer')
  }
  let bytes = 1
  let rest = Math.floor(value / 128)
  while (rest > 0) {
    bytes++
    rest = Math.floor(rest / 128)
  }
  return bytes
}

/**
 * Exact encoded size of one WebSocket 5 PUBLISH.
 *
 * `propertiesBytes` is the encoded byte length of the PUBLISH properties
 * payload; the property-length varint itself is counted here.
 */
export function publishPacketBytes(topic, payloadBytes, { qos = 1, propertiesBytes = 0 } = {}) {
  if (typeof topic !== 'string' || topic.length === 0) {
    throw new PluginError('invalid_argument', 'WebSocket topic missing')
  }
  if (!Number.isSafeInteger(payloadBytes) || payloadBytes < 0) {
    throw new PluginError('invalid_argument', 'WebSocket payload length invalid')
  }
  if (!Number.isSafeInteger(propertiesBytes) || propertiesBytes < 0) {
    throw new PluginError('invalid_argument', 'WebSocket properties length invalid')
  }
  const topicBytes = Buffer.byteLength(topic, 'utf8')
  // channel length prefix + frame identifier (reliable) + property length + payload
  const remaining = 2 + topicBytes + (qos > 0 ? 2 : 0) + varintBytes(propertiesBytes)
    + propertiesBytes + payloadBytes
  return 1 + varintBytes(remaining) + remaining
}

/**
 * The effective packet limit for one outgoing hop: the smallest of the local
 * send budget, the Access ws.max_frame ceiling this Host knows, and the receiver's
 * authenticated advertisement. Nothing raises another peer's limit.
 */
export function effectivePacketBytes(...limits) {
  let effective = Number.POSITIVE_INFINITY
  for (const limit of limits) {
    if (limit === undefined || limit === null) continue
    if (!Number.isSafeInteger(limit) || limit <= 0) {
      throw new PluginError('invalid_argument', 'packet limit is not a positive safe integer')
    }
    effective = Math.min(effective, limit)
  }
  return Number.isFinite(effective) ? effective : FRAME_LIMIT_BYTES
}

/**
 * Largest plaintext byte length whose envelope still fits a packet limit.
 *
 * `envelopeSizeFor(plaintextBytes)` returns the complete encoded outer
 * envelope length for a body of exactly that many bytes. The search is exact
 * because the relation is monotonic but not linear (varints and protobuf field
 * headers change size). Returns 0 when even an empty body does not fit.
 */
export function maxPlaintextBytes(envelopeSizeFor, packetLimit) {
  const overhead = envelopeSizeFor(0)
  if (overhead >= packetLimit) return 0
  let low = 0
  let high = packetLimit - overhead
  while (low < high) {
    const middle = Math.ceil((low + high) / 2)
    if (envelopeSizeFor(middle) <= packetLimit) low = middle
    else high = middle - 1
  }
  return low
}
