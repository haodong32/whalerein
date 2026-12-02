// Host-authority HTTPS client for the Access temporary ciphertext directory.
//
// The Host signs reserve/upload/finish/get/delete with the Ed25519 key that its
// authenticated HostReady already registered. There is no second identity.
// Ciphertext, object filenames, signed provider URLs and signing keys never
// enter logs.
//
// Epoch 6 has one deployment-selected object backend. The Host does not know
// which backend a deployment uses and never selects one per transfer: it first
// declares the S3 part manifest, then uses the instruction the owning Access
// node returns. In an `access-http` deployment Access refuses the part
// manifest; the one empty-manifest retry below negotiates the mode with the
// same node. That is not a fallback to another backend and never changes the
// committed object.

import { createHash } from 'node:crypto'
import { createReadStream, readFileSync } from 'node:fs'
import { open, stat } from 'node:fs/promises'
import { ed25519 } from '@noble/curves/ed25519.js'
import { Agent } from 'undici'
import { bytesEqual, hex, sha256Bytes } from '../security/digest.js'
import { AdapterError, PluginError } from '../errors.js'
import { codec as defaultCodec, resolveCodec } from '../protocol.js'
import { RELAY_VERSION, validateTransportBudget } from '../contracts/transport.js'

export const RELAY_SIGNATURE_PREFIX = 'whalerein/v1/relay'

/** S3 multipart part size fixed by the epoch-6 wire contract. */
export const RELAY_PART_BYTES = 8 * 1024 * 1024
const MAX_RELAY_PARTS = 10_000
// A download plan is a few short strings. Bounding it keeps a malformed or
// hostile JSON response from becoming an unbounded body in Host memory.
const MAX_PLAN_BYTES = 64 * 1024

const EPOCH_HEADER = 'WhaleRein-Relay-Epoch'
const SIGNED_AT_HEADER = 'WhaleRein-Host-Signed-At-Unix-Ms'
const SIGNATURE_HEADER = 'WhaleRein-Host-Signature'
const HOST_ID_HEADER = 'WhaleRein-Host-Id'
const DEVICE_ID_HEADER = 'WhaleRein-Device-Id'
const MAX_FENCE_SCOPE_BYTES = 256
const OBJECT_ID = /^[a-f0-9]{32}$/

function b64url(bytes) {
  return Buffer.from(bytes).toString('base64url')
}

function toSnake(key) {
  return key.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`)
}

function normalizeJsonKeys(value) {
  if (Array.isArray(value)) return value.map(normalizeJsonKeys)
  if (!value || typeof value !== 'object') return value
  const out = {}
  for (const [key, item] of Object.entries(value)) {
    out[toSnake(key)] = normalizeJsonKeys(item)
  }
  return out
}

function safeInteger(value) {
  if (typeof value === 'number') return Number.isSafeInteger(value) ? value : null
  if (typeof value === 'string' && /^(?:0|[1-9][0-9]*)$/.test(value)) {
    const parsed = Number(value)
    return Number.isSafeInteger(parsed) ? parsed : null
  }
  return null
}

function md5Base64(bytes) {
  return createHash('md5').update(bytes).digest('base64')
}

function md5Bytes(bytes) {
  return new Uint8Array(createHash('md5').update(bytes).digest())
}

/** Ordered part lengths for one exact ciphertext size. */
function relayPartLayout(bytes, partBytes) {
  if (!Number.isSafeInteger(bytes) || bytes <= 0) {
    throw new PluginError('invalid_argument', 'relay ciphertext missing')
  }
  if (!Number.isSafeInteger(partBytes) || partBytes <= 0) {
    throw new PluginError('invalid_argument', 'relay part size invalid')
  }
  const count = Math.ceil(bytes / partBytes)
  if (count > MAX_RELAY_PARTS) {
    throw new PluginError('payload_too_large', 'relay ciphertext needs too many parts')
  }
  const lengths = []
  for (let index = 0; index < count; index += 1) {
    const start = index * partBytes
    lengths.push(Math.min(partBytes, bytes - start))
  }
  return lengths
}

/**
 * Split one ciphertext into the epoch-6 direct-upload manifest.
 *
 * Parts are 8 MiB except the last, numbered from one. The MD5 is over the
 * ciphertext bytes of that part, never plaintext. The manifest is not signed;
 * Access binds it to the signed whole-object length and digest, and each part
 * is separately pinned by the provider's signed length and Content-MD5.
 */
export function relayPartIntents(ciphertext, partBytes = RELAY_PART_BYTES) {
  if (!(ciphertext instanceof Uint8Array) || ciphertext.length === 0) {
    throw new PluginError('invalid_argument', 'relay ciphertext missing')
  }
  const lengths = relayPartLayout(ciphertext.length, partBytes)
  const intents = []
  let offset = 0
  for (let index = 0; index < lengths.length; index += 1) {
    const part = ciphertext.subarray(offset, offset + lengths[index])
    intents.push({ part_number: index + 1, part_bytes: part.length, md5: md5Bytes(part) })
    offset += part.length
  }
  return intents
}

/** Read exactly one slice from an already opened spool file. */
async function readFileSlice(handle, start, length) {
  const buffer = Buffer.alloc(length)
  let offset = 0
  while (offset < length) {
    const { bytesRead } = await handle.read(buffer, offset, length - offset, start + offset)
    if (bytesRead === 0) throw new PluginError('invalid_argument', 'relay spool is truncated')
    offset += bytesRead
  }
  return buffer
}

/** Ordered manifest for one spool file without holding the whole file. */
async function filePartIntents(path, bytes, partBytes = RELAY_PART_BYTES) {
  const lengths = relayPartLayout(bytes, partBytes)
  const handle = await open(path, 'r')
  try {
    const intents = []
    let offset = 0
    for (let index = 0; index < lengths.length; index += 1) {
      const part = await readFileSlice(handle, offset, lengths[index])
      intents.push({ part_number: index + 1, part_bytes: part.length, md5: md5Bytes(part) })
      offset += part.length
    }
    return intents
  } finally {
    await handle.close().catch(() => {})
  }
}

/** Fixed signed text forms from proto/v1/WIRE.md. */
export function relaySignedText(purpose, fields) {
  if (purpose === 'reserve') {
    return `${RELAY_SIGNATURE_PREFIX}|reserve|${fields.relayVersion}|${fields.hostId}|${fields.deviceId}|${fields.sessionId}|${fields.channelId}|${fields.purpose}|${fields.partId}|${fields.ciphertextBytes}|${fields.sha256Hex}|${fields.expiresAt}|${fields.signedAt}`
  }
  if (purpose === 'upload' || purpose === 'finish') {
    return `${RELAY_SIGNATURE_PREFIX}|${purpose}|${fields.relayVersion}|${fields.objectId}|${fields.ciphertextBytes}|${fields.sha256Hex}|${fields.signedAt}`
  }
  if (purpose === 'object') {
    return `${RELAY_SIGNATURE_PREFIX}|object|${fields.relayVersion}|${fields.objectId}|${fields.signedAt}`
  }
  throw new PluginError('invalid_argument', 'unknown relay signature purpose')
}

function sign(privateKey, text) {
  return ed25519.sign(new TextEncoder().encode(text), privateKey)
}

/**
 * Exact signed text for the Host-scoped attachment fence.
 *
 * The fence is a Host-local session operation, not a protobuf message, so its
 * signature text is frozen here and in `proto/v1/WIRE.md` instead of reusing a
 * relay object purpose.
 */
export function relayFenceSignedText(hostId, scope, signedAt) {
  return `${RELAY_SIGNATURE_PREFIX}|fence|${hostId}|${scope}|${signedAt}`
}

/** Validate one opaque reference before it is fetched or published. */
export function validatePayloadReference(reference, { envelopeBytes, now = Date.now, purpose = null } = {}) {
  if (!reference || typeof reference !== 'object' || Array.isArray(reference)) {
    throw new PluginError('invalid_argument', 'payload reference missing')
  }
  if (typeof reference.object_id !== 'string' || !OBJECT_ID.test(reference.object_id)) {
    throw new PluginError('invalid_argument', 'payload reference object id invalid')
  }
  if (typeof reference.owner_node_id !== 'string' || reference.owner_node_id.length === 0
    || reference.owner_node_id.length > 256) {
    throw new PluginError('invalid_argument', 'payload reference owner invalid')
  }
  const size = Number(reference.ciphertext_bytes)
  if (!Number.isSafeInteger(size) || size <= 0) {
    throw new PluginError('invalid_argument', 'payload reference length invalid')
  }
  if (Number.isSafeInteger(envelopeBytes) && size > envelopeBytes) {
    throw new PluginError('payload_too_large', 'payload reference exceeds the envelope budget')
  }
  if (!(reference.sha256 instanceof Uint8Array) || reference.sha256.length !== 32) {
    throw new PluginError('invalid_argument', 'payload reference digest invalid')
  }
  const expiresAt = Number(reference.expires_at_unix_ms)
  if (!Number.isSafeInteger(expiresAt) || expiresAt <= 0) {
    throw new PluginError('invalid_argument', 'payload reference expiry invalid')
  }
  if (expiresAt <= now()) throw new PluginError('expired', 'payload reference lifetime ended')
  if (purpose !== null && reference.purpose !== purpose) {
    throw new PluginError('forbidden', 'payload reference purpose mismatch')
  }
  return reference
}

/**
 * Convert one repeated `RelayObjectHeader` list into fetch headers.
 *
 * Header names are compared case-insensitively because HTTP providers treat
 * them that way. Duplicates are rejected so a later value can never silently
 * replace an earlier signed instruction.
 */
function headerObject(headers, label) {
  if (headers === undefined || headers === null) return {}
  if (!Array.isArray(headers)) throw new PluginError('protocol_version_incompatible', `${label} headers are invalid`)
  const out = {}
  const seen = new Set()
  for (const header of headers) {
    if (!header || typeof header !== 'object') {
      throw new PluginError('protocol_version_incompatible', `${label} header is invalid`)
    }
    const name = header.name
    const value = header.value
    if (typeof name !== 'string' || name === '' || /[\r\n]/.test(name)
      || typeof value !== 'string' || /[\r\n]/.test(value)) {
      throw new PluginError('protocol_version_incompatible', `${label} header is invalid`)
    }
    const key = name.toLowerCase()
    if (seen.has(key)) throw new PluginError('protocol_version_incompatible', `${label} header is duplicated`)
    seen.add(key)
    out[name] = value
  }
  return out
}

/** Parse and validate a provider URL without ever logging it. */
function providerUrl(value) {
  if (typeof value !== 'string' || value === '') {
    throw new PluginError('protocol_version_incompatible', 'download plan URL missing')
  }
  let parsed
  try {
    parsed = new URL(value)
  } catch {
    throw new PluginError('protocol_version_incompatible', 'download plan URL is invalid')
  }
  if (!['https:', 'http:'].includes(parsed.protocol)) {
    throw new PluginError('protocol_version_incompatible', 'download plan URL is not HTTP(S)')
  }
  if (parsed.username || parsed.password) {
    throw new PluginError('forbidden', 'download plan URL carries credentials')
  }
  return parsed.toString()
}

/**
 * Host-authority relay object client.
 *
 * `origin` is the configured Access HTTPS origin. `privateKey` is the same
 * Ed25519 seed announced in HostReady.authorization_public_key.
 */
export class RelayObjectClient {
  constructor({
    origin,
    hostId,
    privateKey,
    codec = defaultCodec,
    fetch: fetchImpl = globalThis.fetch,
    now = Date.now,
    timeoutMs = 120_000,
    caFile = '',
    logger,
  }) {
    let parsed
    try {
      parsed = new URL(origin)
    } catch {
      throw new AdapterError('invalid_argument', 'Access relay origin invalid')
    }
    if (!['https:', 'http:'].includes(parsed.protocol)) {
      throw new AdapterError('invalid_argument', 'Access relay origin must be HTTP(S)')
    }
    if (parsed.username || parsed.password || parsed.search || parsed.hash) {
      throw new AdapterError('invalid_argument', 'Access relay origin must not carry credentials or a query')
    }
    if (typeof hostId !== 'string' || hostId === '') {
      throw new AdapterError('invalid_argument', 'Host identity is required for relay objects')
    }
    if (!(privateKey instanceof Uint8Array) || privateKey.length !== 32) {
      throw new AdapterError('invalid_argument', 'Host relay signing key is unavailable')
    }
    if (typeof fetchImpl !== 'function') {
      throw new AdapterError('unavailable', 'HTTP client is unavailable')
    }
    this.origin = `${parsed.origin}${parsed.pathname.replace(/\/+$/, '')}`
    this.originRoot = parsed.origin
    this.hostId = hostId
    this.privateKey = privateKey
    this.codec = resolveCodec(codec)
    this.fetchImpl = fetchImpl
    this.now = now
    this.timeoutMs = Number.isSafeInteger(timeoutMs) && timeoutMs > 0 ? timeoutMs : 120_000
    this.logger = logger
    this.dispatcher = caFile ? new Agent({ connect: { ca: readFileSync(caFile) } }) : null
  }

  #url(path) {
    if (typeof path === 'string' && /^https?:\/\//.test(path)) {
      let target
      try {
        target = new URL(path)
      } catch {
        throw new PluginError('invalid_argument', 'relay upload path is invalid')
      }
      if (target.origin !== this.originRoot) {
        throw new PluginError('forbidden', 'relay upload path is outside the configured origin')
      }
      return path
    }
    return `${this.origin}${path.startsWith('/') ? '' : '/'}${path}`
  }

  #json(typeName, value) {
    const bytes = this.codec.encode(typeName, value)
    return JSON.stringify(this.codec.decodeJson(typeName, bytes))
  }

  #parseJson(typeName, text, label) {
    let value
    try {
      value = JSON.parse(text)
    } catch {
      throw new PluginError('protocol_version_incompatible', `${label} response is not JSON`)
    }
    try {
      return this.codec.decode(typeName, this.codec.encodeJsonValue(typeName, normalizeJsonKeys(value)))
    } catch {
      throw new PluginError('protocol_version_incompatible', `${label} response is invalid`)
    }
  }

  #timer(timeoutMs, controller) {
    const timer = setTimeout(() => controller.abort(), timeoutMs)
    timer.unref?.()
    return timer
  }

  async #request(path, { method, headers = {}, body, signal = null, timeoutMs = this.timeoutMs, expected = [200] } = {}) {
    const target = this.#url(path)
    const controller = new AbortController()
    const timer = this.#timer(timeoutMs, controller)
    const abort = () => controller.abort()
    signal?.addEventListener?.('abort', abort, { once: true })
    if (signal?.aborted) controller.abort()
    let response
    try {
      response = await this.fetchImpl(target, {
        method,
        headers,
        ...(body === undefined ? {} : { body }),
        ...(body && typeof body.pipe === 'function' ? { duplex: 'half' } : {}),
        redirect: 'error',
        signal: controller.signal,
        ...(this.dispatcher ? { dispatcher: this.dispatcher } : {}),
      })
      // A late response after a timeout or cancellation must never be used.
      if (controller.signal.aborted) throw new PluginError('unavailable', 'relay directory request cancelled')
    } catch (error) {
      if (error instanceof PluginError) throw error
      throw new PluginError('unavailable', 'relay directory request failed')
    } finally {
      clearTimeout(timer)
      signal?.removeEventListener?.('abort', abort)
    }
    if (response.redirected) throw new PluginError('forbidden', 'relay directory response redirected')
    if (!Number.isSafeInteger(response.status)) throw new PluginError('unavailable', 'relay directory response invalid')
    if (expected.includes(response.status)) return response
    await this.#raise(response)
  }

  /**
   * Ask the provider (never Access) for one part or object.
   *
   * Only the headers listed by Access are sent. This method intentionally
   * never adds the epoch, Host signature or any other WhaleRein credential:
   * the provider URL is a capability of its own and a WhaleRein credential
   * must not leak to a third-party origin. The Access CA dispatcher is not
   * used here because the provider has its own trust chain.
   */
  async #providerRequest(url, {
    method, headers = {}, body, signal = null, timeoutMs = this.timeoutMs, expected = [200],
  } = {}) {
    const target = providerUrl(url)
    const controller = new AbortController()
    const timer = this.#timer(timeoutMs, controller)
    const abort = () => controller.abort()
    signal?.addEventListener?.('abort', abort, { once: true })
    if (signal?.aborted) controller.abort()
    let response
    try {
      response = await this.fetchImpl(target, {
        method,
        headers,
        ...(body === undefined ? {} : { body }),
        ...(body && typeof body.pipe === 'function' ? { duplex: 'half' } : {}),
        redirect: 'error',
        signal: controller.signal,
      })
      if (controller.signal.aborted) throw new PluginError('unavailable', 'provider request cancelled')
    } catch (error) {
      if (error instanceof PluginError) throw error
      throw new PluginError('unavailable', 'provider request failed')
    } finally {
      clearTimeout(timer)
      signal?.removeEventListener?.('abort', abort)
    }
    if (response.redirected) throw new PluginError('forbidden', 'provider response redirected')
    if (!Number.isSafeInteger(response.status)) throw new PluginError('unavailable', 'provider response invalid')
    if (expected.includes(response.status)) return response
    throw new PluginError('unavailable', `provider request rejected (${response.status})`)
  }

  async #raise(response) {
    let code = null
    let reason = ''
    try {
      const payload = await response.json()
      code = typeof payload?.code === 'string' ? payload.code : null
      reason = typeof payload?.reason === 'string' ? payload.reason : ''
    } catch {
      // Error bodies are optional metadata; the status is authoritative.
    }
    const mapped = code && typeof code === 'string' ? code : null
    const byStatus = {
      400: 'invalid_argument',
      401: 'unauthorized',
      403: 'forbidden',
      404: 'not_found',
      409: 'conflict',
      410: 'expired',
      413: 'payload_too_large',
      429: 'rate_limited',
      503: 'unavailable',
    }
    const wire = mapped ?? byStatus[response.status] ?? 'unavailable'
    const error = new PluginError(wire, `relay directory rejected the request (${response.status})`)
    if ([
      'wrong_owner_path', 'quota_exceeded', 'storage_pressure',
      'backend_mismatch', 'contract_mismatch', 'provider_unavailable',
    ].includes(reason)) {
      error.reason = reason
    }
    throw error
  }

  #hostHeaders(objectId, signedAt) {
    return {
      [EPOCH_HEADER]: String(RELAY_VERSION),
      [SIGNED_AT_HEADER]: String(signedAt),
      [SIGNATURE_HEADER]: b64url(sign(this.privateKey, relaySignedText('object', {
        relayVersion: RELAY_VERSION, objectId, signedAt,
      }))),
    }
  }

  /**
   * Prove one attachment object still exists before a cache hit is served.
   *
   * The object signature does not bind a Host id, so `WhaleRein-Host-Id` is
   * what lets Access authenticate a request whose object row is gone and
   * answer 404 instead of the uniform anti-enumeration 401. The device header
   * makes a mis-scoped cache entry observable to Access as well.
   *
   * 204 (or any 2xx) is found, 404 is missing and 409 is a dead/mismatched
   * object. Every other status or transport failure is thrown so the caller
   * fails closed instead of serving a stale reference.
   */
  async verify(objectId, { deviceId = '', signal = null } = {}) {
    if (typeof objectId !== 'string' || !OBJECT_ID.test(objectId)) {
      throw new PluginError('invalid_argument', 'relay object id invalid')
    }
    const signedAt = this.now()
    const headers = {
      ...this.#hostHeaders(objectId, signedAt),
      [HOST_ID_HEADER]: this.hostId,
    }
    if (typeof deviceId === 'string' && deviceId !== '') headers[DEVICE_ID_HEADER] = deviceId
    const response = await this.#request(`/v1/relay/objects/${objectId}/verify`, {
      method: 'POST',
      headers,
      signal,
      expected: [200, 204, 404, 409],
    })
    if (response.status === 404) return { outcome: 'missing' }
    if (response.status === 409) return { outcome: 'mismatch' }
    return { outcome: 'found' }
  }

  /**
   * Fence every attachment object reserved for one conversation scope.
   *
   * Access bumps the Host-scoped generation; later fetches for objects
   * reserved before the fence are rejected while later reservations stay
   * readable. A 404 means the deployed Access predates the fence route; it is
   * tolerated exactly like the Rust Host does.
   */
  async fenceScope(scope) {
    if (typeof scope !== 'string' || scope === ''
      || Buffer.byteLength(scope, 'utf8') > MAX_FENCE_SCOPE_BYTES) {
      throw new PluginError('invalid_argument', 'attachment fence scope invalid')
    }
    const signedAt = this.now()
    const body = JSON.stringify({
      host_id: this.hostId,
      scope,
      signed_at_unix_ms: signedAt,
      signature: b64url(sign(this.privateKey, relayFenceSignedText(this.hostId, scope, signedAt))),
    })
    const response = await this.#request('/v1/relay/attachments/fence', {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        [EPOCH_HEADER]: String(RELAY_VERSION),
        [HOST_ID_HEADER]: this.hostId,
      },
      body,
      expected: [200, 204, 404],
    })
    return { fenced: response.status !== 404 }
  }

  /**
   * Reserve one exact ciphertext and learn its upload instruction.
   *
   * The deployment backend is not a client input. The first attempt always
   * declares the ordered part manifest, which is the only valid shape for an
   * `s3` deployment. An `access-http` node refuses that manifest with
   * `backend_mismatch` (or a 400 `invalid_argument`); the client then retries
   * exactly once with an empty manifest against the same Access origin. No
   * object was committed by the refused attempt, and no other backend is
   * contacted.
   */
  async reserve({
    deviceId, sessionId = '', channelId = '', purpose, partId = '',
    ciphertext, expiresAt, requestId = '', connectionRef = '', enrollmentGeneration = 0,
    signal = null,
  }) {
    if (!(ciphertext instanceof Uint8Array) || ciphertext.length === 0) {
      throw new PluginError('invalid_argument', 'relay ciphertext missing')
    }
    const partIntents = relayPartIntents(ciphertext)
    let reservation
    try {
      reservation = await this.#reserveOnce({
        deviceId, sessionId, channelId, purpose, partId,
        ciphertextBytes: ciphertext.length, digest: sha256Bytes(ciphertext), expiresAt,
        requestId, connectionRef, enrollmentGeneration, partIntents, signal,
      })
    } catch (error) {
      const refusedForHttpMode = error instanceof PluginError
        && (error.reason === 'backend_mismatch' || error.code === 'invalid_argument')
      if (!refusedForHttpMode) throw error
      // Mode negotiation, not a backend fallback: this is the same owning
      // Access node and the same signed whole-object scope, only without the
      // S3-only manifest. The refusal commits nothing, so a fresh reserve is
      // safe and the object keeps the mode Access binds on this attempt.
      reservation = await this.#reserveOnce({
        deviceId, sessionId, channelId, purpose, partId,
        ciphertextBytes: ciphertext.length, digest: sha256Bytes(ciphertext), expiresAt,
        requestId, connectionRef, enrollmentGeneration, partIntents: [], signal,
      })
      reservation.part_intents = []
    }
    this.logger?.debug('relay_object_reserved', {
      purpose, bytes: ciphertext.length, mode: reservation.upload_parts.length > 0 ? 's3' : 'access-http',
    })
    return reservation
  }

  async #reserveOnce({
    deviceId, sessionId, channelId, purpose, partId, ciphertextBytes, digest, expiresAt,
    requestId, connectionRef, enrollmentGeneration, partIntents, signal, attachmentScope = '',
  }) {
    if (!Number.isSafeInteger(ciphertextBytes) || ciphertextBytes <= 0
      || !(digest instanceof Uint8Array) || digest.length !== 32) {
      throw new PluginError('invalid_argument', 'relay ciphertext identity invalid')
    }
    const signedAt = this.now()
    const text = relaySignedText('reserve', {
      relayVersion: RELAY_VERSION,
      hostId: this.hostId,
      deviceId,
      sessionId,
      channelId,
      purpose,
      partId,
      ciphertextBytes,
      sha256Hex: hex(digest),
      expiresAt,
      signedAt,
    })
    const body = this.#json('whalerein.v1.RelayObjectReserveRequest', {
      relay_version: RELAY_VERSION,
      host_id: this.hostId,
      device_id: deviceId,
      session_id: sessionId,
      channel_id: channelId,
      purpose,
      part_id: partId,
      ciphertext_bytes: ciphertextBytes,
      sha256: digest,
      expires_at_unix_ms: expiresAt,
      request_id: requestId,
      enrollment_generation: enrollmentGeneration,
      connection_ref: connectionRef,
      signed_at_unix_ms: signedAt,
      signature: sign(this.privateKey, text),
      part_intents: partIntents,
    })
    const response = await this.#request('/v1/relay/objects', {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        // Access fences attachment objects by the owning conversation. The
        // proto field is not recoverable from proto3 JSON, so the scope rides
        // in this header for attachment uploads only.
        ...(attachmentScope === '' ? {} : { 'WhaleRein-Attachment-Scope': attachmentScope }),
      },
      body,
      signal,
      expected: [200],
    })
    let reservation
    try {
      reservation = this.#parseJson('whalerein.v1.RelayObjectReservation', await response.text(), 'reserve')
    } catch (error) {
      throw error instanceof PluginError ? error : new PluginError('protocol_version_incompatible', 'reserve response invalid')
    }
    return this.#validateReservation(reservation, ciphertextBytes, partIntents)
  }

  #validateReservation(reservation, ciphertextBytes, partIntents) {
    if (typeof reservation.object_id !== 'string' || !OBJECT_ID.test(reservation.object_id)
      || typeof reservation.owner_node_id !== 'string' || reservation.owner_node_id === '') {
      throw new PluginError('protocol_version_incompatible', 'reserve response is missing object routing')
    }
    const maxBytes = safeInteger(reservation.max_bytes)
    if (maxBytes === null || maxBytes !== ciphertextBytes) {
      throw new PluginError('protocol_version_incompatible', 'reserve response length does not match the request')
    }
    const expiresAt = safeInteger(reservation.expires_at_unix_ms)
    if (expiresAt === null || expiresAt <= this.now()) {
      throw new PluginError('expired', 'reservation lifetime already ended')
    }
    const parts = Array.isArray(reservation.upload_parts) ? reservation.upload_parts : []
    const uploadPath = typeof reservation.upload_path === 'string' ? reservation.upload_path : ''
    if (parts.length > 0 && uploadPath !== '') {
      throw new PluginError('protocol_version_incompatible', 'reservation carries both upload modes')
    }
    if (parts.length > 0) {
      // The instruction must describe exactly the manifest this client
      // declared. Only the provider can add ETags later; lengths, numbers and
      // Content-MD5 are frozen here before any byte leaves the Host.
      if (partIntents.length !== parts.length) {
        throw new PluginError('conflict', 'reservation part manifest does not match the request')
      }
      for (let index = 0; index < parts.length; index += 1) {
        const grant = parts[index]
        const intent = partIntents[index]
        const number = safeInteger(grant.part_number)
        const bytes = safeInteger(grant.part_bytes)
        if (number !== intent.part_number || bytes !== intent.part_bytes
          || !(grant.md5 instanceof Uint8Array) || !bytesEqual(grant.md5, intent.md5)) {
          throw new PluginError('conflict', 'reservation part manifest does not match the request')
        }
        if (typeof grant.url !== 'string' || grant.url === '') {
          throw new PluginError('protocol_version_incompatible', 'reservation part URL missing')
        }
        // HTTP(S) shape only; the URL itself is never logged.
        providerUrl(grant.url)
        const grantExpiry = safeInteger(grant.expires_at_unix_ms)
        if (grantExpiry !== null && grantExpiry <= this.now()) {
          throw new PluginError('expired', 'reservation part grant already expired')
        }
      }
    } else if (uploadPath === '') {
      throw new PluginError('protocol_version_incompatible', 'reserve response is missing object routing')
    }
    return {
      ...reservation,
      upload_path: uploadPath,
      upload_parts: parts,
      max_bytes: maxBytes,
      expires_at_unix_ms: expiresAt,
      part_intents: partIntents,
    }
  }

  #uploadTimeout(reservation, defaultMs) {
    let timeout = Number.isSafeInteger(defaultMs) && defaultMs > 0 ? defaultMs : this.timeoutMs
    const partExpiry = safeInteger(reservation.part_expires_at_unix_ms)
    if (partExpiry !== null && partExpiry > 0) {
      timeout = Math.min(timeout, partExpiry - this.now())
    }
    if (timeout <= 0) throw new PluginError('expired', 'reservation upload window already ended')
    return timeout
  }

  /**
   * Spool, reserve, upload and finish one exact ciphertext file.
   *
   * The file is never read into one buffer: the manifest and each 8 MiB
   * direct part are read one at a time, and the `access-http` mode streams the
   * file as the request body. The caller owns the file and unlinks it.
   */
  async uploadFile({
    path, bytes, sha256, deviceId, sessionId = '', channelId = '', purpose, partId = '',
    expiresAt, requestId = '', connectionRef = '', enrollmentGeneration = 0,
    timeoutMs = this.timeoutMs, signal = null,
  }) {
    if (typeof path !== 'string' || path === '') {
      throw new PluginError('invalid_argument', 'relay spool path missing')
    }
    if (!Number.isSafeInteger(bytes) || bytes <= 0) {
      throw new PluginError('invalid_argument', 'relay spool length invalid')
    }
    if (!(sha256 instanceof Uint8Array) || sha256.length !== 32) {
      throw new PluginError('invalid_argument', 'relay spool digest invalid')
    }
    let info
    try {
      info = await stat(path)
    } catch {
      throw new PluginError('invalid_argument', 'relay spool is unavailable')
    }
    if (!info.isFile() || info.size !== bytes) {
      throw new PluginError('invalid_argument', 'relay spool length does not match the reservation')
    }
    const partIntents = await filePartIntents(path, bytes)
    let reservation
    try {
      reservation = await this.#reserveOnce({
        deviceId, sessionId, channelId, purpose, partId, ciphertextBytes: bytes, digest: sha256,
        expiresAt, requestId, connectionRef, enrollmentGeneration, partIntents, signal,
        attachmentScope: sessionId,
      })
    } catch (error) {
      const refusedForHttpMode = error instanceof PluginError
        && (error.reason === 'backend_mismatch' || error.code === 'invalid_argument')
      if (!refusedForHttpMode) throw error
      // Same mode negotiation as `reserve`: one retry with no S3 manifest
      // against the same owning Access node, after a refusal that committed
      // nothing.
      reservation = await this.#reserveOnce({
        deviceId, sessionId, channelId, purpose, partId, ciphertextBytes: bytes, digest: sha256,
        expiresAt, requestId, connectionRef, enrollmentGeneration, partIntents: [], signal,
        attachmentScope: sessionId,
      })
      reservation.part_intents = []
    }
    this.logger?.debug('relay_object_reserved', {
      purpose, bytes, mode: reservation.upload_parts.length > 0 ? 's3' : 'access-http',
    })
    const parts = reservation.upload_parts
    const uploaded = parts.length > 0
      ? await this.#uploadPartsFile({ reservation, parts, path, bytes, timeoutMs, signal })
      : await this.#uploadWholeFile({ reservation, path, bytes, digest: sha256, timeoutMs, signal })
    return await this.#finishIdentity({
      objectId: reservation.object_id, bytes, digest: sha256,
      completedParts: uploaded.completed_parts, signal,
    })
  }

  async #uploadWholeFile({ reservation, path, bytes, digest, timeoutMs, signal }) {
    if (typeof reservation.upload_path !== 'string' || reservation.upload_path === '') {
      throw new PluginError('protocol_version_incompatible', 'reservation has no HTTP upload path')
    }
    const signedAt = this.now()
    const signature = sign(this.privateKey, relaySignedText('upload', {
      relayVersion: RELAY_VERSION,
      objectId: reservation.object_id,
      ciphertextBytes: bytes,
      sha256Hex: hex(digest),
      signedAt,
    }))
    await this.#request(reservation.upload_path, {
      method: 'PUT',
      headers: {
        'content-type': 'application/octet-stream',
        'content-length': String(bytes),
        [EPOCH_HEADER]: String(RELAY_VERSION),
        [SIGNED_AT_HEADER]: String(signedAt),
        [SIGNATURE_HEADER]: b64url(signature),
      },
      body: createReadStream(path),
      timeoutMs: this.#uploadTimeout(reservation, timeoutMs),
      signal,
      expected: [204],
    })
    return { completed_parts: [] }
  }

  async #uploadPartsFile({ reservation, parts, path, bytes, timeoutMs, signal }) {
    const timeout = this.#uploadTimeout(reservation, timeoutMs)
    const deadline = this.now() + timeout
    const handle = await open(path, 'r')
    const completed = []
    let offset = 0
    try {
      for (const grant of parts) {
        if (signal?.aborted) throw new PluginError('unavailable', 'relay upload cancelled')
        const length = safeInteger(grant.part_bytes)
        if (!Number.isSafeInteger(length) || length <= 0 || offset + length > bytes) {
          throw new PluginError('protocol_version_incompatible', 'reservation part length is invalid')
        }
        const part = await readFileSlice(handle, offset, length)
        const expectedMd5 = md5Base64(part)
        if (!(grant.md5 instanceof Uint8Array) || Buffer.from(grant.md5).toString('base64') !== expectedMd5) {
          throw new PluginError('conflict', 'reservation part digest does not match the ciphertext')
        }
        const headers = headerObject(grant.headers, 'reservation part')
        const contentMd5Key = Object.keys(headers).find((name) => name.toLowerCase() === 'content-md5')
        if (contentMd5Key === undefined || headers[contentMd5Key] !== expectedMd5) {
          throw new PluginError('protocol_version_incompatible', 'reservation part is missing Content-MD5')
        }
        const grantExpiry = safeInteger(grant.expires_at_unix_ms)
        let partTimeout = deadline - this.now()
        if (grantExpiry !== null && grantExpiry > 0) partTimeout = Math.min(partTimeout, grantExpiry - this.now())
        if (partTimeout <= 0) throw new PluginError('expired', 'reservation part window already ended')
        const response = await this.#providerRequest(grant.url, {
          method: 'PUT',
          headers,
          body: part,
          timeoutMs: partTimeout,
          signal,
          expected: [200],
        })
        const etag = response.headers?.get?.('etag')
        if (typeof etag !== 'string' || etag === '' || etag.length > 1024) {
          throw new PluginError('unavailable', 'provider part upload returned no ETag')
        }
        completed.push({ part_number: safeInteger(grant.part_number), etag, part_bytes: length })
        offset += length
      }
    } finally {
      await handle.close().catch(() => {})
    }
    if (offset !== bytes) {
      throw new PluginError('conflict', 'reservation part manifest does not cover the ciphertext')
    }
    return { completed_parts: completed }
  }

  /** One HTTP upload or one bounded sequence of direct part uploads. */
  async upload({ reservation, ciphertext, timeoutMs = reservation.upload_timeout_ms, signal = null }) {
    if (!(ciphertext instanceof Uint8Array) || ciphertext.length !== Number(reservation.max_bytes)) {
      throw new PluginError('invalid_argument', 'relay upload length does not match the reservation')
    }
    const parts = Array.isArray(reservation.upload_parts) ? reservation.upload_parts : []
    if (parts.length > 0) {
      return await this.#uploadParts({ reservation, parts, ciphertext, timeoutMs, signal })
    }
    await this.#uploadWhole({ reservation, ciphertext, timeoutMs, signal })
    return { completed_parts: [] }
  }

  async #uploadWhole({ reservation, ciphertext, timeoutMs, signal }) {
    if (typeof reservation.upload_path !== 'string' || reservation.upload_path === '') {
      throw new PluginError('protocol_version_incompatible', 'reservation has no HTTP upload path')
    }
    const signedAt = this.now()
    const digest = sha256Bytes(ciphertext)
    const signature = sign(this.privateKey, relaySignedText('upload', {
      relayVersion: RELAY_VERSION,
      objectId: reservation.object_id,
      ciphertextBytes: ciphertext.length,
      sha256Hex: hex(digest),
      signedAt,
    }))
    await this.#request(reservation.upload_path, {
      method: 'PUT',
      headers: {
        'content-type': 'application/octet-stream',
        'content-length': String(ciphertext.length),
        [EPOCH_HEADER]: String(RELAY_VERSION),
        [SIGNED_AT_HEADER]: String(signedAt),
        [SIGNATURE_HEADER]: b64url(signature),
      },
      body: ciphertext,
      timeoutMs: this.#uploadTimeout(reservation, timeoutMs),
      signal,
      expected: [204],
    })
  }

  async #uploadParts({ reservation, parts, ciphertext, timeoutMs, signal }) {
    const timeout = this.#uploadTimeout(reservation, timeoutMs)
    // One transfer bound covers the whole part sequence, not each part
    // independently, so a slow provider cannot multiply the deadline.
    const deadline = this.now() + timeout
    const completed = []
    let offset = 0
    for (const grant of parts) {
      if (signal?.aborted) throw new PluginError('unavailable', 'relay upload cancelled')
      const length = safeInteger(grant.part_bytes)
      if (!Number.isSafeInteger(length) || length <= 0 || offset + length > ciphertext.length) {
        throw new PluginError('protocol_version_incompatible', 'reservation part length is invalid')
      }
      const part = ciphertext.subarray(offset, offset + length)
      // Recheck locally even though reserve validated the grant: the provider
      // is not allowed to receive bytes that differ from the declared MD5.
      const expectedMd5 = md5Base64(part)
      // The grant carries the same 16 raw MD5 bytes as the manifest intent.
      if (!(grant.md5 instanceof Uint8Array) || Buffer.from(grant.md5).toString('base64') !== expectedMd5) {
        throw new PluginError('conflict', 'reservation part digest does not match the ciphertext')
      }
      const headers = headerObject(grant.headers, 'reservation part')
      const contentMd5Key = Object.keys(headers).find((name) => name.toLowerCase() === 'content-md5')
      if (contentMd5Key === undefined || headers[contentMd5Key] !== expectedMd5) {
        throw new PluginError('protocol_version_incompatible', 'reservation part is missing Content-MD5')
      }
      const grantExpiry = safeInteger(grant.expires_at_unix_ms)
      let partTimeout = deadline - this.now()
      if (grantExpiry !== null && grantExpiry > 0) partTimeout = Math.min(partTimeout, grantExpiry - this.now())
      if (partTimeout <= 0) throw new PluginError('expired', 'reservation part window already ended')
      const response = await this.#providerRequest(grant.url, {
        method: 'PUT',
        headers,
        body: part,
        timeoutMs: partTimeout,
        signal,
        expected: [200],
      })
      const etag = response.headers?.get?.('etag')
      if (typeof etag !== 'string' || etag === '' || etag.length > 1024) {
        throw new PluginError('unavailable', 'provider part upload returned no ETag')
      }
      completed.push({ part_number: safeInteger(grant.part_number), etag, part_bytes: length })
      offset += length
    }
    if (offset !== ciphertext.length) {
      throw new PluginError('conflict', 'reservation part manifest does not cover the ciphertext')
    }
    return { completed_parts: completed }
  }

  async finish({ objectId, ciphertext, completedParts = [], signal = null }) {
    return this.#finishIdentity({
      objectId, bytes: ciphertext.length, digest: sha256Bytes(ciphertext), completedParts, signal,
    })
  }

  async #finishIdentity({ objectId, bytes, digest, completedParts = [], signal = null }) {
    if (!Number.isSafeInteger(bytes) || bytes <= 0 || !(digest instanceof Uint8Array) || digest.length !== 32) {
      throw new PluginError('invalid_argument', 'relay finish identity invalid')
    }
    const signedAt = this.now()
    let lastNumber = 0
    const parts = []
    for (const part of completedParts) {
      const number = safeInteger(part?.part_number)
      const partBytes = safeInteger(part?.part_bytes)
      if (number === null || number <= lastNumber || partBytes === null || partBytes <= 0
        || typeof part?.etag !== 'string' || part.etag === '') {
        throw new PluginError('invalid_argument', 'completed parts are not ascending')
      }
      lastNumber = number
      parts.push({ part_number: number, etag: part.etag, part_bytes: partBytes })
    }
    const request = {
      relay_version: RELAY_VERSION,
      ciphertext_bytes: bytes,
      sha256: digest,
      signed_at_unix_ms: signedAt,
      signature: sign(this.privateKey, relaySignedText('finish', {
        relayVersion: RELAY_VERSION,
        objectId,
        ciphertextBytes: bytes,
        sha256Hex: hex(digest),
        signedAt,
      })),
    }
    if (parts.length > 0) request.completed_parts = parts
    const body = this.#json('whalerein.v1.RelayObjectFinishRequest', request)
    const response = await this.#request(`/v1/relay/objects/${objectId}/finish`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body,
      signal,
      expected: [200],
    })
    let object
    try {
      object = this.#parseJson('whalerein.v1.RelayObject', await response.text(), 'finish')
    } catch (error) {
      throw error instanceof PluginError ? error : new PluginError('protocol_version_incompatible', 'finish response invalid')
    }
    if (object.object_id !== objectId) {
      throw new PluginError('protocol_version_incompatible', 'finish response object mismatch')
    }
    this.logger?.debug('relay_object_finished', { purpose: object.purpose, bytes })
    return object
  }

  /**
   * Fetch one reference and verify its exact length and SHA-256.
   *
   * The response content type selects the physical mode: an `s3` deployment
   * returns a short-lived download plan as proto3 JSON, while `access-http`
   * streams ciphertext. A plan is never retried through the stream path or the
   * other way around, and a plan must match the reference owner, length and
   * digest before its signed URL is contacted.
   */
  async fetch({ reference, envelopeBytes, purpose, signal = null }) {
    const size = Number(reference.ciphertext_bytes)
    validatePayloadReference(reference, { envelopeBytes, now: this.now })
    if (purpose !== undefined && reference.purpose !== purpose) {
      throw new PluginError('forbidden', 'payload reference purpose mismatch')
    }
    const headers = this.#hostHeaders(reference.object_id, this.now())
    const response = await this.#request(`/v1/relay/objects/${reference.object_id}`, {
      method: 'GET',
      headers,
      signal,
      expected: [200],
    })
    const type = (response.headers?.get?.('content-type') ?? '').split(';', 1)[0].trim().toLowerCase()
    if (type === 'application/json') {
      return await this.#fetchFromPlan({ response, reference, signal })
    }
    if (type !== 'application/octet-stream') {
      // A missing or unexpected shape cannot prove which mode this deployment
      // uses; accepting it could silently mix backends.
      throw new PluginError('protocol_version_incompatible', 'relay object response has an unexpected content type')
    }
    const bytes = await this.#readBody(response, 'relay object', signal)
    return this.#verifyObject(bytes, { size, sha256: reference.sha256, declaredLength: response.headers?.get?.('content-length') })
  }

  async #fetchFromPlan({ response, reference, signal }) {
    const text = await this.#readPlanText(response)
    const plan = this.#parseJson('whalerein.v1.RelayObjectDownloadPlan', text, 'download plan')
    const expiresAt = safeInteger(plan.expires_at_unix_ms)
    const size = safeInteger(plan.ciphertext_bytes)
    // A response that is not a complete plan is a protocol shape failure, not
    // an expired or mismatched plan. This distinction prevents a malformed
    // deployment from being mistaken for a legitimate short-lived grant.
    if (typeof plan.url !== 'string' || plan.url === ''
      || typeof plan.owner_node_id !== 'string' || plan.owner_node_id === ''
      || expiresAt === null || size === null
      || !(plan.sha256 instanceof Uint8Array) || plan.sha256.length !== 32) {
      throw new PluginError('protocol_version_incompatible', 'download plan is incomplete')
    }
    if (expiresAt <= this.now()) {
      throw new PluginError('expired', 'download plan already expired')
    }
    if (plan.owner_node_id !== reference.owner_node_id) {
      throw new PluginError('conflict', 'download plan owner does not match the reference')
    }
    if (size !== Number(reference.ciphertext_bytes)) {
      throw new PluginError('invalid_argument', 'download plan length does not match the reference')
    }
    if (!(plan.sha256 instanceof Uint8Array) || !bytesEqual(plan.sha256, reference.sha256)) {
      throw new PluginError('payload_digest_mismatch', 'download plan digest does not match the reference')
    }
    const timeout = Math.min(this.timeoutMs, expiresAt - this.now())
    if (timeout <= 0) throw new PluginError('expired', 'download plan already expired')
    const headers = headerObject(plan.headers, 'download plan')
    const provider = await this.#providerRequest(plan.url, {
      method: 'GET',
      headers,
      signal,
      timeoutMs: timeout,
      expected: [200],
    })
    const bytes = await this.#readBody(provider, 'provider object', signal)
    const declared = provider.headers?.get?.('content-length')
    return this.#verifyObject(bytes, { size, sha256: reference.sha256, declaredLength: declared })
  }

  async #readPlanText(response) {
    const declared = response.headers?.get?.('content-length')
    if (declared !== null && declared !== undefined && declared !== '') {
      const length = Number(declared)
      if (!Number.isSafeInteger(length) || length < 0 || length > MAX_PLAN_BYTES) {
        throw new PluginError('protocol_version_incompatible', 'download plan is oversized')
      }
    }
    let text
    try {
      text = await response.text()
    } catch {
      throw new PluginError('unavailable', 'download plan read failed')
    }
    if (Buffer.byteLength(text, 'utf8') > MAX_PLAN_BYTES) {
      throw new PluginError('protocol_version_incompatible', 'download plan is oversized')
    }
    return text
  }

  async #readBody(response, label, signal = null) {
    let bytes
    try {
      bytes = new Uint8Array(await response.arrayBuffer())
    } catch {
      throw new PluginError('unavailable', `${label} stream failed`)
    }
    // A body that completed after cancellation is late and must be discarded.
    if (signal?.aborted) throw new PluginError('unavailable', `${label} transfer cancelled`)
    return bytes
  }

  #verifyObject(bytes, { size, sha256, declaredLength }) {
    if (declaredLength !== null && declaredLength !== undefined && declaredLength !== '') {
      const length = Number(declaredLength)
      if (!Number.isSafeInteger(length) || length !== size) {
        throw new PluginError('invalid_argument', 'relay object length does not match the reference')
      }
    }
    if (bytes.length !== size) {
      throw new PluginError('invalid_argument', 'relay object is truncated or oversized')
    }
    if (!bytesEqual(sha256Bytes(bytes), sha256)) {
      throw new PluginError('payload_digest_mismatch', 'relay object digest does not match the reference')
    }
    return bytes
  }

  async delete({ objectId }) {
    const signedAt = this.now()
    const response = await this.#request(`/v1/relay/objects/${objectId}`, {
      method: 'DELETE',
      headers: this.#hostHeaders(objectId, signedAt),
      expected: [200],
    })
    try {
      return this.#parseJson('whalerein.v1.RelayObjectDeleteResult', await response.text(), 'delete')
    } catch {
      // A bounded cancel is best effort; the caller already failed.
      return { cancelled: false }
    }
  }
}

export { validateTransportBudget }