import test from 'node:test'
import assert from 'node:assert/strict'
import { ed25519 } from '@noble/curves/ed25519.js'
import { createHash, randomBytes } from 'node:crypto'
import { createServer } from 'node:http'
import { mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  RELAY_PART_BYTES, RelayObjectClient, relayFenceSignedText, relayPartIntents, relaySignedText,
  validatePayloadReference,
} from '../src/access/relay-client.js'
import { authorizationPublicKey } from '../src/security/host-auth.js'
import { hex, sha256Bytes } from '../src/security/digest.js'
import { codec } from '../src/protocol.js'

const proto = codec()
const privateKey = new Uint8Array(randomBytes(32))
const publicKey = authorizationPublicKey(privateKey)
const ORIGIN = 'https://access.example'
const HOST = 'host-1'

function client({ fetch, logger, now = () => 1_700_000_000_000 } = {}) {
  return new RelayObjectClient({
    origin: ORIGIN,
    hostId: HOST,
    privateKey,
    codec: proto,
    fetch,
    now,
    logger,
  })
}

function verify(text, signature) {
  return ed25519.verify(signature, new TextEncoder().encode(text), publicKey)
}

function jsonResponse(value, status = 200, headers = {}) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { 'content-type': 'application/json', ...headers },
  })
}

const ciphertext = new Uint8Array(randomBytes(256))

test('the fixed signed text forms match the wire contract exactly', () => {
  assert.equal(
    relaySignedText('reserve', {
      relayVersion: 6, hostId: 'h', deviceId: 'd', sessionId: 's', channelId: 'c',
      purpose: 'PAYLOAD_PURPOSE_RESULT', partId: '', ciphertextBytes: 12,
      sha256Hex: 'a'.repeat(64), expiresAt: 5, signedAt: 6,
    }),
    `whalerein/v1/relay|reserve|6|h|d|s|c|PAYLOAD_PURPOSE_RESULT||12|${'a'.repeat(64)}|5|6`,
  )
  assert.equal(
    relaySignedText('upload', { relayVersion: 6, objectId: 'o', ciphertextBytes: 1, sha256Hex: 'b'.repeat(64), signedAt: 2 }),
    `whalerein/v1/relay|upload|6|o|1|${'b'.repeat(64)}|2`,
  )
  assert.equal(
    relaySignedText('finish', { relayVersion: 6, objectId: 'o', ciphertextBytes: 1, sha256Hex: 'b'.repeat(64), signedAt: 2 }),
    `whalerein/v1/relay|finish|6|o|1|${'b'.repeat(64)}|2`,
  )
  assert.equal(
    relaySignedText('object', { relayVersion: 6, objectId: 'o', signedAt: 2 }),
    'whalerein/v1/relay|object|6|o|2',
  )
})


test('verify authenticates a cache hit and maps 404/409 to dead objects', async () => {
  const objectId = 'a'.repeat(32)
  const calls = []
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return new Response(null, { status: 204 })
    },
  })
  const found = await relay.verify(objectId, { deviceId: 'device-1' })
  assert.deepEqual(found, { outcome: 'found' })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/objects/${objectId}/verify`)
  assert.equal(calls[0].options.method, 'POST')
  const headers = calls[0].options.headers
  assert.equal(headers['WhaleRein-Relay-Epoch'], '6')
  assert.equal(headers['WhaleRein-Host-Id'], HOST)
  assert.equal(headers['WhaleRein-Device-Id'], 'device-1')
  const signedAt = Number(headers['WhaleRein-Host-Signed-At-Unix-Ms'])
  assert.equal(
    verify(
      relaySignedText('object', { relayVersion: 6, objectId, signedAt }),
      Buffer.from(headers['WhaleRein-Host-Signature'], 'base64url'),
    ),
    true,
  )

  const missing = client({ fetch: async () => new Response(null, { status: 404 }) })
  assert.deepEqual(await missing.verify(objectId), { outcome: 'missing' })
  const mismatch = client({ fetch: async () => new Response(null, { status: 409 }) })
  assert.deepEqual(await mismatch.verify(objectId), { outcome: 'mismatch' })
  const down = client({ fetch: async () => new Response(null, { status: 503 }) })
  await assert.rejects(down.verify(objectId), (error) => error.code === 'unavailable')
  const failed = client({ fetch: async () => { throw new Error('network') } })
  await assert.rejects(failed.verify(objectId), (error) => error.code === 'unavailable')
  await assert.rejects(relay.verify('not-an-object'), (error) => error.code === 'invalid_argument')
})

test('the attachment fence signs the exact scope text and tolerates an old Access', async () => {
  const calls = []
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return new Response(null, { status: 204 })
    },
  })
  assert.deepEqual(await relay.fenceScope('session-1'), { fenced: true })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/attachments/fence`)
  assert.equal(calls[0].options.method, 'POST')
  assert.equal(calls[0].options.headers['WhaleRein-Relay-Epoch'], '6')
  assert.equal(calls[0].options.headers['WhaleRein-Host-Id'], HOST)
  assert.equal(calls[0].options.headers['content-type'], 'application/json')
  const body = JSON.parse(calls[0].options.body)
  assert.equal(body.host_id, HOST)
  assert.equal(body.scope, 'session-1')
  assert.equal(typeof body.signed_at_unix_ms, 'number')
  assert.equal(
    verify(
      relayFenceSignedText(HOST, 'session-1', body.signed_at_unix_ms),
      Buffer.from(body.signature, 'base64url'),
    ),
    true,
    'the fence signature text is whalerein/v1/relay|fence|{host}|{scope}|{signed_at}',
  )

  const older = client({ fetch: async () => new Response(null, { status: 404 }) })
  assert.deepEqual(await older.fenceScope('session-1'), { fenced: false })
  await assert.rejects(relay.fenceScope(''), (error) => error.code === 'invalid_argument')
  await assert.rejects(relay.fenceScope('x'.repeat(257)), (error) => error.code === 'invalid_argument')
})

test('the direct-part manifest is ordered, 8 MiB except the last, and bounded', () => {
  const ciphertext = new Uint8Array((2 * RELAY_PART_BYTES) + 7)
  for (let index = 0; index < ciphertext.length; index += 1) ciphertext[index] = index % 253
  const parts = relayPartIntents(ciphertext)
  assert.equal(parts.length, 3)
  assert.deepEqual(parts.map((part) => part.part_number), [1, 2, 3])
  assert.deepEqual(parts.map((part) => part.part_bytes), [RELAY_PART_BYTES, RELAY_PART_BYTES, 7])
  const md5 = (bytes) => createHash('md5').update(bytes).digest('base64')
  assert.equal(Buffer.from(parts[0].md5).toString('base64'), md5(ciphertext.subarray(0, RELAY_PART_BYTES)))
  assert.equal(Buffer.from(parts[2].md5).toString('base64'), md5(ciphertext.subarray(2 * RELAY_PART_BYTES)))
  assert.throws(() => relayPartIntents(new Uint8Array(0)), (error) => error.code === 'invalid_argument')
  assert.throws(() => relayPartIntents(new Uint8Array(1), 0), (error) => error.code === 'invalid_argument')
  assert.throws(() => relayPartIntents(new Uint8Array(10_001), 1), (error) => error.code === 'payload_too_large')
})

test('reserve carries the epoch, exact scope, digest and a valid Host signature', async () => {
  const calls = []
  const reservation = {
    objectId: 'a'.repeat(32),
    ownerNodeId: 'node-1',
    uploadPath: `/v1/relay/objects/${'a'.repeat(32)}`,
    maxBytes: ciphertext.length,
    expiresAtUnixMs: 1_700_000_060_000,
    uploadTimeoutMs: 120_000,
  }
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return jsonResponse(reservation)
    },
  })
  const result = await relay.reserve({
    deviceId: 'device-1', sessionId: 'session-1', channelId: 'channel-1',
    purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext, expiresAt: 1_700_000_060_000,
  })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/objects`)
  assert.equal(calls[0].options.method, 'POST')
  const body = JSON.parse(calls[0].options.body)
  assert.equal(body.relay_version, 6, 'proto3 JSON keeps the required epoch')
  assert.equal(body.host_id, HOST)
  assert.equal(body.device_id, 'device-1')
  assert.equal(body.purpose, 'PAYLOAD_PURPOSE_RESULT')
  assert.equal(Number(body.ciphertext_bytes), ciphertext.length)
  assert.equal(body.sha256, Buffer.from(sha256Bytes(ciphertext)).toString('base64'))
  assert.equal(body.expires_at_unix_ms, '1700000060000')
  const expected = relaySignedText('reserve', {
    relayVersion: 6, hostId: HOST, deviceId: 'device-1', sessionId: 'session-1',
    channelId: 'channel-1', purpose: 'PAYLOAD_PURPOSE_RESULT', partId: '',
    ciphertextBytes: ciphertext.length, sha256Hex: hex(sha256Bytes(ciphertext)),
    expiresAt: 1_700_000_060_000, signedAt: 1_700_000_000_000,
  })
  assert.equal(verify(expected, new Uint8Array(Buffer.from(body.signature, 'base64'))), true)
  assert.equal(result.object_id, reservation.objectId)
  assert.equal(result.owner_node_id, 'node-1')
  assert.equal(result.max_bytes, ciphertext.length)
})

test('upload uses the reserved upload path with exact length, epoch and signed headers', async () => {
  const calls = []
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return new Response(null, { status: 204 })
    },
  })
  const reservation = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1',
    upload_path: `/v1/relay/objects/${'a'.repeat(32)}`,
    max_bytes: ciphertext.length, expires_at_unix_ms: 1_700_000_060_000, upload_timeout_ms: 1000,
  }
  await relay.upload({ reservation, ciphertext })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/objects/${'a'.repeat(32)}`)
  assert.equal(calls[0].options.method, 'PUT')
  assert.equal(calls[0].options.headers['WhaleRein-Relay-Epoch'], '6')
  assert.equal(calls[0].options.headers['WhaleRein-Host-Signed-At-Unix-Ms'], '1700000000000')
  assert.equal(calls[0].options.headers['content-length'], String(ciphertext.length))
  const expected = relaySignedText('upload', {
    relayVersion: 6, objectId: reservation.object_id, ciphertextBytes: ciphertext.length,
    sha256Hex: hex(sha256Bytes(ciphertext)), signedAt: 1_700_000_000_000,
  })
  assert.equal(verify(expected, new Uint8Array(Buffer.from(calls[0].options.headers['WhaleRein-Host-Signature'], 'base64url'))), true)
})

test('finish publishes only after the exact ciphertext and returns the object metadata', async () => {
  const calls = []
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return jsonResponse({
        objectId: 'a'.repeat(32), ownerNodeId: 'node-1', purpose: 'PAYLOAD_PURPOSE_RESULT',
        ciphertextBytes: ciphertext.length, sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
        expiresAtUnixMs: 1_700_000_060_000,
      })
    },
  })
  const object = await relay.finish({ objectId: 'a'.repeat(32), ciphertext })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/objects/${'a'.repeat(32)}/finish`)
  const body = JSON.parse(calls[0].options.body)
  assert.equal(body.relay_version, 6)
  assert.equal(Number(body.ciphertext_bytes), ciphertext.length)
  assert.equal(verify(
    relaySignedText('finish', {
      relayVersion: 6, objectId: 'a'.repeat(32), ciphertextBytes: ciphertext.length,
      sha256Hex: hex(sha256Bytes(ciphertext)), signedAt: 1_700_000_000_000,
    }),
    new Uint8Array(Buffer.from(body.signature, 'base64')),
  ), true)
  assert.equal(object.object_id, 'a'.repeat(32))
})

test('fetch verifies exact length and SHA-256; a truncated, oversized or corrupt body is terminal', async () => {
  const reference = {
    object_id: 'a'.repeat(32),
    owner_node_id: 'node-1',
    ciphertext_bytes: ciphertext.length,
    sha256: sha256Bytes(ciphertext),
    expires_at_unix_ms: 1_700_000_060_000,
    purpose: 'PAYLOAD_PURPOSE_EVENT',
  }
  const get = (body, headers = {}) => client({
    fetch: async () => new Response(body, {
      status: 200,
      headers: { 'content-type': 'application/octet-stream', 'content-length': String(body.length), ...headers },
    }),
  })
  const body = await get(ciphertext).fetch({ reference, purpose: 'PAYLOAD_PURPOSE_EVENT' })
  assert.deepEqual(Buffer.from(body), Buffer.from(ciphertext))

  await assert.rejects(
    get(ciphertext.subarray(1)).fetch({ reference, purpose: 'PAYLOAD_PURPOSE_EVENT' }),
    (error) => ['invalid_argument', 'payload_digest_mismatch'].includes(error.code),
  )
  const corrupted = Uint8Array.from(ciphertext)
  corrupted[0] ^= 0xff
  await assert.rejects(
    get(corrupted).fetch({ reference, purpose: 'PAYLOAD_PURPOSE_EVENT' }),
    (error) => error.code === 'payload_digest_mismatch',
  )
  await assert.rejects(
    get(ciphertext).fetch({ reference, purpose: 'PAYLOAD_PURPOSE_RESULT' }),
    (error) => error.code === 'forbidden',
  )
})

test('wrong-owner, expired, quota and storage pressure responses are typed failures', async () => {
  const cases = [
    [409, 'conflict', 'wrong_owner_path'],
    [410, 'expired', ''],
    [429, 'rate_limited', 'quota_exceeded'],
    [503, 'unavailable', 'storage_pressure'],
  ]
  for (const [status, code, reason] of cases) {
    const relay = client({
      fetch: async () => jsonResponse({ code, reason }, status),
    })
    await assert.rejects(
      relay.reserve({
        deviceId: 'device-1', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext,
        expiresAt: 1_700_000_060_000,
      }),
      (error) => error.code === code && (reason === '' || error.reason === reason),
      `${status} maps to ${code}`,
    )
  }
})

test('diagnostics never contain ciphertext, filenames or signing material', async () => {
  const records = []
  const logger = { debug: (event, fields) => records.push({ event, ...fields }), info: () => {}, warn: () => {} }
  const relay = client({
    logger,
    fetch: async (url, options) => {
      if (options.method === 'POST' && url.endsWith('/v1/relay/objects')) {
        return jsonResponse({
          objectId: 'a'.repeat(32), ownerNodeId: 'node-1',
          uploadPath: `/v1/relay/objects/${'a'.repeat(32)}`,
          maxBytes: ciphertext.length, expiresAtUnixMs: 1_700_000_060_000, uploadTimeoutMs: 1000,
        })
      }
      if (options.method === 'PUT') return new Response(null, { status: 204 })
      return jsonResponse({
        objectId: 'a'.repeat(32), purpose: 'PAYLOAD_PURPOSE_RESULT',
        ciphertextBytes: ciphertext.length, sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
      })
    },
  })
  const reservation = await relay.reserve({
    deviceId: 'device-1', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext,
    expiresAt: 1_700_000_060_000,
  })
  await relay.upload({ reservation, ciphertext })
  await relay.finish({ objectId: reservation.object_id, ciphertext })
  const text = JSON.stringify(records)
  assert.equal(text.includes(Buffer.from(ciphertext).toString('base64')), false)
  assert.equal(text.includes(hex(ciphertext)), false)
  assert.equal(text.includes(Buffer.from(privateKey).toString('base64')), false)
})

test('validatePayloadReference rejects expired, malformed and oversized references', () => {
  const good = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1', ciphertext_bytes: 10,
    sha256: new Uint8Array(32), expires_at_unix_ms: 2_000, purpose: 'PAYLOAD_PURPOSE_REQUEST',
  }
  assert.doesNotThrow(() => validatePayloadReference(good, { envelopeBytes: 100, now: () => 1000 }))
  assert.throws(() => validatePayloadReference(good, { envelopeBytes: 9, now: () => 1000 }), (error) => error.code === 'payload_too_large')
  assert.throws(() => validatePayloadReference({ ...good, object_id: 'bad' }, { now: () => 1000 }), (error) => error.code === 'invalid_argument')
  assert.throws(() => validatePayloadReference({ ...good, sha256: new Uint8Array(1) }, { now: () => 1000 }), (error) => error.code === 'invalid_argument')
  assert.throws(() => validatePayloadReference(good, { now: () => 3000 }), (error) => error.code === 'expired')
  assert.throws(
    () => validatePayloadReference(good, { now: () => 1000, purpose: 'PAYLOAD_PURPOSE_RESULT' }),
    (error) => error.code === 'forbidden',
  )
})

test('the relay client validates its configured origin, identity and transport before any request', () => {
  for (const options of [
    { origin: 'not a url', hostId: HOST, privateKey },
    { origin: 'ftp://access.example', hostId: HOST, privateKey },
    { origin: 'https://user:pass@access.example', hostId: HOST, privateKey },
    { origin: 'https://access.example/?q=1', hostId: HOST, privateKey },
    { origin: ORIGIN, hostId: '', privateKey },
    { origin: ORIGIN, hostId: HOST, privateKey: new Uint8Array(1) },
    { origin: ORIGIN, hostId: HOST, privateKey, fetch: null },
  ]) {
    assert.throws(() => new RelayObjectClient({ codec: proto, fetch: async () => new Response('{}'), ...options }), (error) => error.code === 'invalid_argument' || error.code === 'unavailable')
  }
  assert.throws(
    () => relaySignedText('other', {}),
    (error) => error.code === 'invalid_argument',
  )
})

test('an absolute upload path must stay on the configured origin', async () => {
  const calls = []
  const relay = client({
    fetch: async (url, options) => {
      calls.push({ url, options })
      return new Response(null, { status: 204 })
    },
  })
  const reservation = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1',
    max_bytes: ciphertext.length, expires_at_unix_ms: 1_700_000_060_000, upload_timeout_ms: 1000,
  }
  await relay.upload({ reservation: { ...reservation, upload_path: `${ORIGIN}/v1/relay/objects/${reservation.object_id}` }, ciphertext })
  assert.equal(calls[0].url, `${ORIGIN}/v1/relay/objects/${reservation.object_id}`)
  await assert.rejects(
    relay.upload({ reservation: { ...reservation, upload_path: 'https://evil.example/v1/relay/objects/x' }, ciphertext }),
    (error) => error.code === 'forbidden',
  )
})

test('malformed reserve/finish responses and length mismatches fail explicitly', async () => {
  const invalidCiphertext = client({ fetch: async () => jsonResponse({}) })
  await assert.rejects(
    invalidCiphertext.reserve({ deviceId: 'd', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext: new Uint8Array(0), expiresAt: 1_700_000_060_000 }),
    (error) => error.code === 'invalid_argument',
  )

  const nonJson = client({ fetch: async () => new Response('not json', { status: 200 }) })
  await assert.rejects(
    nonJson.reserve({ deviceId: 'd', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext, expiresAt: 1_700_000_060_000 }),
    (error) => error.code === 'protocol_version_incompatible',
  )

  const noRouting = client({ fetch: async () => jsonResponse({ objectId: 'bad' }) })
  await assert.rejects(
    noRouting.reserve({ deviceId: 'd', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext, expiresAt: 1_700_000_060_000 }),
    (error) => error.code === 'protocol_version_incompatible',
  )

  const wrongLength = client({ fetch: async () => new Response(null, { status: 204 }) })
  await assert.rejects(
    wrongLength.upload({
      reservation: {
        object_id: 'a'.repeat(32), owner_node_id: 'node-1', max_bytes: ciphertext.length + 1,
        expires_at_unix_ms: 1_700_000_060_000, upload_timeout_ms: 1000,
      },
      ciphertext,
    }),
    (error) => error.code === 'invalid_argument',
  )

  const wrongObject = client({
    fetch: async () => jsonResponse({ objectId: 'b'.repeat(32), ciphertextBytes: ciphertext.length }),
  })
  await assert.rejects(
    wrongObject.finish({ objectId: 'a'.repeat(32), ciphertext }),
    (error) => error.code === 'protocol_version_incompatible',
  )
})

test('delete is bounded and an unmapped HTTP status becomes unavailable', async () => {
  const badDelete = client({ fetch: async () => new Response('not json', { status: 200 }) })
  assert.deepEqual(await badDelete.delete({ objectId: 'a'.repeat(32) }), { cancelled: false })

  const unmapped = client({ fetch: async () => jsonResponse({}, 418) })
  await assert.rejects(
    unmapped.delete({ objectId: 'a'.repeat(32) }),
    (error) => error.code === 'unavailable',
  )
})

test('fetch rejects a reference that is already expired before making a request', async () => {
  let calls = 0
  const relay = client({ fetch: async () => { calls++; return new Response(ciphertext) } })
  const reference = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1', ciphertext_bytes: ciphertext.length,
    sha256: sha256Bytes(ciphertext), expires_at_unix_ms: 1_699_999_999_999,
    purpose: 'PAYLOAD_PURPOSE_REQUEST',
  }
  await assert.rejects(relay.fetch({ reference }), (error) => error.code === 'expired')
  assert.equal(calls, 0)
})

test('malformed reference metadata is rejected before any fetch', () => {
  const good = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1', ciphertext_bytes: 10,
    sha256: new Uint8Array(32), expires_at_unix_ms: 2_000, purpose: 'PAYLOAD_PURPOSE_REQUEST',
  }
  for (const bad of [
    null,
    { ...good, owner_node_id: '' },
    { ...good, ciphertext_bytes: 0 },
    { ...good, expires_at_unix_ms: 0 },
    { ...good, object_id: 'short' },
  ]) {
    assert.throws(() => validatePayloadReference(bad, { now: () => 1000 }), (error) => error.code === 'invalid_argument')
  }
})

test('invalid upload routing, invalid JSON values and failed streams are typed', async () => {
  const relay = client({ fetch: async () => new Response(null, { status: 204 }) })
  const reservation = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1', max_bytes: ciphertext.length,
    expires_at_unix_ms: 1_700_000_060_000, upload_timeout_ms: 1000,
  }
  await assert.rejects(
    relay.upload({ reservation: { ...reservation, upload_path: 'https://[' }, ciphertext }),
    (error) => error.code === 'invalid_argument',
  )

  const invalidValue = client({
    fetch: async () => jsonResponse({ objectId: 'a'.repeat(32), maxBytes: 'not-a-number' }),
  })
  await assert.rejects(
    invalidValue.reserve({ deviceId: 'd', purpose: 'PAYLOAD_PURPOSE_RESULT', ciphertext, expiresAt: 1_700_000_060_000 }),
    (error) => error.code === 'protocol_version_incompatible',
  )

  const plainError = client({ fetch: async () => new Response('not json', { status: 500 }) })
  await assert.rejects(
    plainError.delete({ objectId: 'a'.repeat(32) }),
    (error) => error.code === 'unavailable',
  )
})

test('a stream failure or a body without a length header is never a complete object', async () => {
  const reference = {
    object_id: 'a'.repeat(32), owner_node_id: 'node-1', ciphertext_bytes: ciphertext.length,
    sha256: sha256Bytes(ciphertext), expires_at_unix_ms: 1_700_000_060_000,
    purpose: 'PAYLOAD_PURPOSE_REQUEST',
  }
  const streamFailure = client({
    fetch: async () => ({
      status: 200, redirected: false,
      headers: { get: (name) => (name === 'content-type' ? 'application/octet-stream' : String(ciphertext.length)) },
      arrayBuffer: async () => { throw new Error('stream reset') },
    }),
  })
  await assert.rejects(streamFailure.fetch({ reference }), (error) => error.code === 'unavailable')

  const shortBody = client({
    fetch: async () => ({
      status: 200, redirected: false,
      headers: { get: (name) => (name === 'content-type' ? 'application/octet-stream' : null) },
      arrayBuffer: async () => ciphertext.subarray(1),
    }),
  })
  await assert.rejects(shortBody.fetch({ reference }), (error) => error.code === 'invalid_argument')
})


// --- Local HTTP fixtures for the epoch-6 physical modes ----------------------
//
// These tests exercise real HTTP request shapes (headers, bodies, content
// types) against loopback servers. Access and the provider are separate
// origins so the tests can prove that provider requests never carry a
// WhaleRein credential.

function requestBody(request) {
  return new Promise((resolve, reject) => {
    const chunks = []
    request.on('data', (chunk) => chunks.push(chunk))
    request.on('end', () => resolve(Buffer.concat(chunks)))
    request.on('error', reject)
  })
}

function sendJson(response, value, status = 200, headers = {}) {
  const body = Buffer.from(JSON.stringify(value))
  response.writeHead(status, {
    'content-type': 'application/json',
    'content-length': String(body.length),
    ...headers,
  })
  response.end(body)
}

async function serve(handler) {
  const server = createServer((request, response) => {
    Promise.resolve(handler(request, response)).catch(() => {
      if (!response.headersSent) response.writeHead(500)
      response.end()
    })
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  const { port } = server.address()
  return {
    origin: `http://127.0.0.1:${port}`,
    close: () => new Promise((resolve) => {
      server.closeAllConnections?.()
      server.close(() => resolve())
    }),
  }
}

function loopbackClient(origin, overrides = {}) {
  return new RelayObjectClient({
    origin, hostId: HOST, privateKey, codec: proto,
    // The full Node test run executes files in parallel on a busy host; a
    // loopback fixture must not confuse CPU starvation with a transport fault.
    now: () => 1_700_000_000_000, timeoutMs: 30_000, ...overrides,
  })
}

test('an s3 reservation uploads each declared part directly and finishes with ascending ETags', async () => {
  const NOW = 1_700_000_000_000
  const objectId = 'a'.repeat(32)
  const ciphertext = new Uint8Array(RELAY_PART_BYTES + 5)
  for (let index = 0; index < ciphertext.length; index += 1) ciphertext[index] = index % 251
  const providerCalls = []
  const accepted = {}

  const provider = await serve(async (request, response) => {
    const body = await requestBody(request)
    providerCalls.push({ url: request.url, headers: request.headers, body })
    const number = Number(request.url.split('/').at(-1))
    response.writeHead(200, { etag: `"etag-${number}"` })
    response.end()
  })

  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const reservation = JSON.parse(body.toString('utf8'))
      accepted.reserve = reservation
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        upload_path: '',
        max_bytes: ciphertext.length,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
        upload_id: 'upload-1',
        part_expires_at_unix_ms: NOW + 60_000,
        upload_parts: reservation.part_intents.map((part, index) => ({
          part_number: part.part_number,
          part_bytes: part.part_bytes,
          md5: part.md5,
          url: `${provider.origin}/part/${part.part_number}`,
          headers: [
            { name: 'Content-MD5', value: part.md5 },
            { name: 'x-part-index', value: String(index) },
          ],
          expires_at_unix_ms: NOW + 60_000,
        })),
      })
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${objectId}/finish`) {
      accepted.finish = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        purpose: 'PAYLOAD_PURPOSE_EVENT',
        ciphertext_bytes: ciphertext.length,
        sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
        expires_at_unix_ms: NOW + 60_000,
      })
      return
    }
    response.writeHead(404)
    response.end()
  })

  try {
    const relay = loopbackClient(access.origin)
    const reservation = await relay.reserve({
      deviceId: 'device-1', channelId: 'channel-1', purpose: 'PAYLOAD_PURPOSE_EVENT',
      ciphertext, expiresAt: NOW + 60_000,
    })
    assert.equal(reservation.upload_path, '')
    assert.equal(reservation.upload_parts.length, 2)
    assert.equal(accepted.reserve.relay_version, 6)
    assert.deepEqual(accepted.reserve.part_intents.map((part) => Number(part.part_number)), [1, 2])
    assert.deepEqual(accepted.reserve.part_intents.map((part) => Number(part.part_bytes)), [RELAY_PART_BYTES, 5])
    const md5 = (bytes) => createHash('md5').update(bytes).digest('base64')
    assert.equal(accepted.reserve.part_intents[0].md5, md5(ciphertext.subarray(0, RELAY_PART_BYTES)))
    assert.equal(accepted.reserve.part_intents[1].md5, md5(ciphertext.subarray(RELAY_PART_BYTES)))

    const uploaded = await relay.upload({ reservation, ciphertext })
    assert.equal(providerCalls.length, 2)
    assert.deepEqual(providerCalls.map((call) => call.url), ['/part/1', '/part/2'])
    assert.deepEqual(providerCalls.map((call) => call.body.length), [RELAY_PART_BYTES, 5])
    assert.deepEqual(Buffer.from(providerCalls[0].body), Buffer.from(ciphertext.subarray(0, RELAY_PART_BYTES)))
    assert.deepEqual(Buffer.from(providerCalls[1].body), Buffer.from(ciphertext.subarray(RELAY_PART_BYTES)))
    for (const call of providerCalls) {
      assert.equal(call.headers['content-md5'], md5(call.body))
      assert.equal(call.headers.authorization, undefined)
      assert.equal(Object.keys(call.headers).some((name) => name.startsWith('whalerein-')), false)
    }
    assert.deepEqual(
      uploaded.completed_parts.map((part) => [part.part_number, part.etag, part.part_bytes]),
      [[1, '"etag-1"', RELAY_PART_BYTES], [2, '"etag-2"', 5]],
    )
    await relay.finish({ objectId, ciphertext, completedParts: uploaded.completed_parts })
    assert.deepEqual(
      accepted.finish.completed_parts.map((part) => [Number(part.part_number), part.etag, Number(part.part_bytes)]),
      [[1, '"etag-1"', RELAY_PART_BYTES], [2, '"etag-2"', 5]],
    )
  } finally {
    await access.close()
    await provider.close()
  }
})

test('an access-http deployment negotiates the empty manifest once and keeps the local PUT', async () => {
  const NOW = 1_700_000_000_000
  const objectId = 'b'.repeat(32)
  const ciphertext = new Uint8Array(randomBytes(64))
  const reserveBodies = []
  const uploads = []
  let finishes = null

  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const parsed = JSON.parse(body.toString('utf8'))
      reserveBodies.push(parsed)
      if (reserveBodies.length === 1) {
        // The epoch-6 access-http answer to an S3-only manifest.
        sendJson(response, { code: 'conflict', reason: 'backend_mismatch' }, 409)
        return
      }
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        upload_path: `/v1/relay/objects/${objectId}`,
        max_bytes: ciphertext.length,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
      })
      return
    }
    if (request.method === 'PUT' && request.url === `/v1/relay/objects/${objectId}`) {
      uploads.push({ headers: request.headers, body })
      response.writeHead(204)
      response.end()
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${objectId}/finish`) {
      finishes = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        purpose: 'PAYLOAD_PURPOSE_RESULT',
        ciphertext_bytes: ciphertext.length,
        sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
        expires_at_unix_ms: NOW + 60_000,
      })
      return
    }
    response.writeHead(404)
    response.end()
  })

  try {
    const relay = loopbackClient(access.origin)
    const reservation = await relay.reserve({
      deviceId: 'device-1', channelId: 'channel-1', purpose: 'PAYLOAD_PURPOSE_RESULT',
      ciphertext, expiresAt: NOW + 60_000,
    })
    assert.equal(reserveBodies.length, 2, 'the refused S3 manifest is retried exactly once')
    assert.equal(reserveBodies[0].part_intents.length, 1)
    assert.equal(reserveBodies[1].part_intents?.length ?? 0, 0)
    assert.notEqual(reservation.upload_path, '')
    assert.equal(reservation.upload_parts.length, 0)
    const uploaded = await relay.upload({ reservation, ciphertext })
    assert.deepEqual(uploaded.completed_parts, [])
    assert.equal(uploads.length, 1)
    assert.equal(uploads[0].headers['whalerein-relay-epoch'], '6')
    assert.equal(uploads[0].headers.authorization, undefined)
    assert.deepEqual(Buffer.from(uploads[0].body), Buffer.from(ciphertext))
    await relay.finish({ objectId, ciphertext })
    assert.deepEqual(finishes.completed_parts ?? [], [])
  } finally {
    await access.close()
  }
})

test('a download plan is verified against the reference before its signed URL is read', async () => {
  const NOW = 1_700_000_000_000
  const ciphertext = new Uint8Array(randomBytes(96))
  const providerCalls = []
  let accessHeaders = null

  const provider = await serve(async (request, response) => {
    providerCalls.push({ url: request.url, headers: request.headers })
    response.writeHead(200, {
      'content-type': 'application/octet-stream',
      'content-length': String(ciphertext.length),
    })
    response.end(Buffer.from(ciphertext))
  })

  const access = await serve(async (request, response) => {
    accessHeaders = request.headers
    sendJson(response, {
      url: `${provider.origin}/object?X-Amz-Signature=opaque`,
      headers: [{ name: 'x-plan-header', value: 'plan-value' }],
      expires_at_unix_ms: NOW + 30_000,
      ciphertext_bytes: ciphertext.length,
      sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
      owner_node_id: 'node-1',
    })
  })

  try {
    const relay = loopbackClient(access.origin)
    const reference = {
      object_id: 'c'.repeat(32), owner_node_id: 'node-1',
      ciphertext_bytes: ciphertext.length, sha256: sha256Bytes(ciphertext),
      expires_at_unix_ms: NOW + 60_000, purpose: 'PAYLOAD_PURPOSE_REQUEST',
    }
    const body = await relay.fetch({ reference, purpose: 'PAYLOAD_PURPOSE_REQUEST' })
    assert.deepEqual(Buffer.from(body), Buffer.from(ciphertext))
    assert.equal(accessHeaders['whalerein-relay-epoch'], '6')
    assert.equal(providerCalls.length, 1)
    assert.equal(providerCalls[0].headers['x-plan-header'], 'plan-value')
    assert.equal(providerCalls[0].headers.authorization, undefined)
    assert.equal(Object.keys(providerCalls[0].headers).some((name) => name.startsWith('whalerein-')), false)
  } finally {
    await access.close()
    await provider.close()
  }
})

test('malformed, mismatched, expired and wrong-mode object responses are typed failures', async () => {
  const NOW = 1_700_000_000_000
  const ciphertext = new Uint8Array(randomBytes(32))
  let current = {}
  const access = await serve(async (request, response) => {
    if (current.contentType === 'text/plain') {
      response.writeHead(200, { 'content-type': 'text/plain' })
      response.end('not an object')
      return
    }
    if (current.contentType === 'stream') {
      // An s3 deployment answering with a stream shape is a wrong-mode reply.
      response.writeHead(200, { 'content-type': 'application/octet-stream' })
      response.end(JSON.stringify(current.plan))
      return
    }
    sendJson(response, current.plan)
  })
  const reference = {
    object_id: 'd'.repeat(32), owner_node_id: 'node-1',
    ciphertext_bytes: ciphertext.length, sha256: sha256Bytes(ciphertext),
    expires_at_unix_ms: NOW + 60_000, purpose: 'PAYLOAD_PURPOSE_REQUEST',
  }
  const plan = () => ({
    url: 'http://127.0.0.1:9/object',
    headers: [],
    expires_at_unix_ms: NOW + 30_000,
    ciphertext_bytes: ciphertext.length,
    sha256: Buffer.from(sha256Bytes(ciphertext)).toString('base64'),
    owner_node_id: 'node-1',
  })
  try {
    const relay = loopbackClient(access.origin)
    for (const [label, value, code] of [
      ['foreign owner', { ...plan(), owner_node_id: 'node-2' }, 'conflict'],
      ['short length', { ...plan(), ciphertext_bytes: ciphertext.length - 1 }, 'invalid_argument'],
      ['different digest', { ...plan(), sha256: Buffer.from(new Uint8Array(32)).toString('base64') }, 'payload_digest_mismatch'],
      ['expired plan', { ...plan(), expires_at_unix_ms: NOW }, 'expired'],
      ['incomplete plan', {}, 'protocol_version_incompatible'],
    ]) {
      current = { contentType: 'json', plan: value }
      await assert.rejects(relay.fetch({ reference }), (error) => error.code === code, label)
    }
    current = { contentType: 'text/plain' }
    await assert.rejects(relay.fetch({ reference }), (error) => error.code === 'protocol_version_incompatible')
    current = { contentType: 'stream', plan: plan() }
    await assert.rejects(relay.fetch({ reference }), (error) => error.code === 'invalid_argument')
  } finally {
    await access.close()
  }
})

test('cancelling a stalled direct part upload aborts the provider request without finishing', async () => {
  const NOW = 1_700_000_000_000
  const objectId = 'e'.repeat(32)
  const ciphertext = new Uint8Array(randomBytes(48))
  let release
  let started
  const providerStarted = new Promise((resolve) => { started = resolve })
  let finishCalls = 0

  const provider = await serve(async (request, response) => {
    started()
    await new Promise((resolve) => { release = resolve })
    try {
      response.writeHead(200, { etag: '"late"' })
      response.end()
    } catch {
      // The client already cancelled; a closed socket is expected.
    }
  })

  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const parsed = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        upload_path: '',
        max_bytes: ciphertext.length,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
        part_expires_at_unix_ms: NOW + 60_000,
        upload_parts: parsed.part_intents.map((part) => ({
          part_number: part.part_number,
          part_bytes: part.part_bytes,
          md5: part.md5,
          url: `${provider.origin}/part/${part.part_number}`,
          headers: [{ name: 'Content-MD5', value: part.md5 }],
          expires_at_unix_ms: NOW + 60_000,
        })),
      })
      return
    }
    if (request.url.endsWith('/finish')) finishCalls += 1
    response.writeHead(404)
    response.end()
  })

  try {
    const relay = loopbackClient(access.origin)
    const reservation = await relay.reserve({
      deviceId: 'device-1', channelId: 'channel-1', purpose: 'PAYLOAD_PURPOSE_EVENT',
      ciphertext, expiresAt: NOW + 60_000,
    })
    const controller = new AbortController()
    const pending = relay.upload({ reservation, ciphertext, signal: controller.signal })
    await providerStarted
    controller.abort()
    await assert.rejects(pending, (error) => error.code === 'unavailable')
    release?.()
    assert.equal(finishCalls, 0)
  } finally {
    release?.()
    await access.close()
    await provider.close()
  }
})

// --- File-backed attachment object uploads ---------------------------------

function spoolFile(bytes) {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-relay-file-'))
  const path = join(dir, 'attachment.spool')
  writeFileSync(path, bytes)
  return path
}

test('uploadFile streams an access-http spool after one manifest negotiation', async () => {
  const NOW = 1_700_000_000_000
  const objectId = 'e'.repeat(32)
  const ciphertext = randomBytes(4096)
  const path = spoolFile(ciphertext)
  const digest = sha256Bytes(ciphertext)
  const reserveBodies = []
  let reserveHeaders = null
  let upload = null
  let finish = null
  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const parsed = JSON.parse(body.toString('utf8'))
      reserveBodies.push(parsed)
      reserveHeaders = request.headers
      if (reserveBodies.length === 1) {
        sendJson(response, { code: 'conflict', reason: 'backend_mismatch' }, 409)
        return
      }
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        upload_path: `/v1/relay/objects/${objectId}`,
        max_bytes: ciphertext.length,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
      })
      return
    }
    if (request.method === 'PUT' && request.url === `/v1/relay/objects/${objectId}`) {
      upload = { headers: request.headers, body }
      response.writeHead(204)
      response.end()
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${objectId}/finish`) {
      finish = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
        ciphertext_bytes: ciphertext.length,
        sha256: Buffer.from(digest).toString('base64'),
        expires_at_unix_ms: NOW + 60_000,
      })
      return
    }
    response.writeHead(404)
    response.end()
  })
  try {
    const relay = loopbackClient(access.origin)
    const object = await relay.uploadFile({
      path, bytes: ciphertext.length, sha256: digest,
      deviceId: 'device-1', sessionId: 'session-1', channelId: 'channel-1',
      purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART', partId: 'f'.repeat(64),
      expiresAt: NOW + 60_000,
    })
    assert.equal(reserveBodies.length, 2)
    assert.equal(reserveBodies[0].part_intents.length, 1)
    assert.equal(reserveBodies[0].purpose, 'PAYLOAD_PURPOSE_ATTACHMENT_PART')
    assert.equal(reserveBodies[1].part_intents?.length ?? 0, 0)
    assert.equal(reserveHeaders['whalerein-attachment-scope'], 'session-1')
    assert.equal(upload.headers['whalerein-relay-epoch'], '6')
    assert.equal(upload.headers['content-length'], String(ciphertext.length))
    assert.deepEqual(Buffer.from(upload.body), ciphertext)
    assert.deepEqual(finish.completed_parts ?? [], [])
    assert.equal(finish.sha256, Buffer.from(digest).toString('base64'))
    assert.equal(object.object_id, objectId)
    assert.equal(object.purpose, 'PAYLOAD_PURPOSE_ATTACHMENT_PART')
  } finally {
    await access.close()
  }
})

test('uploadFile reads one direct part at a time from the spool', async () => {
  const NOW = 1_700_000_000_000
  const objectId = 'f'.repeat(32)
  const ciphertext = randomBytes(RELAY_PART_BYTES + 7)
  const path = spoolFile(ciphertext)
  const digest = sha256Bytes(ciphertext)
  const providerCalls = []
  let finish = null
  const provider = await serve(async (request, response) => {
    providerCalls.push({ url: request.url, headers: request.headers, body: await requestBody(request) })
    response.writeHead(200, { etag: `"etag-${providerCalls.length}"` })
    response.end()
  })
  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const reservation = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        upload_path: '',
        max_bytes: ciphertext.length,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
        part_expires_at_unix_ms: NOW + 60_000,
        upload_parts: reservation.part_intents.map((part) => ({
          part_number: part.part_number,
          part_bytes: part.part_bytes,
          md5: part.md5,
          url: `${provider.origin}/part/${part.part_number}`,
          headers: [{ name: 'Content-MD5', value: part.md5 }],
          expires_at_unix_ms: NOW + 60_000,
        })),
      })
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${objectId}/finish`) {
      finish = JSON.parse(body.toString('utf8'))
      sendJson(response, {
        object_id: objectId,
        owner_node_id: 'node-1',
        purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
        ciphertext_bytes: ciphertext.length,
        sha256: Buffer.from(digest).toString('base64'),
        expires_at_unix_ms: NOW + 60_000,
      })
      return
    }
    response.writeHead(404)
    response.end()
  })
  try {
    const relay = loopbackClient(access.origin)
    await relay.uploadFile({
      path, bytes: ciphertext.length, sha256: digest,
      deviceId: 'device-1', channelId: 'channel-1',
      purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART', expiresAt: NOW + 60_000,
    })
    assert.deepEqual(providerCalls.map((call) => call.body.length), [RELAY_PART_BYTES, 7])
    assert.deepEqual(Buffer.from(providerCalls[0].body), ciphertext.subarray(0, RELAY_PART_BYTES))
    assert.deepEqual(Buffer.from(providerCalls[1].body), ciphertext.subarray(RELAY_PART_BYTES))
    assert.deepEqual(
      finish.completed_parts.map((part) => [Number(part.part_number), part.etag, Number(part.part_bytes)]),
      [[1, '"etag-1"', RELAY_PART_BYTES], [2, '"etag-2"', 7]],
    )
  } finally {
    await access.close()
    await provider.close()
  }
})

test('uploadFile rejects a missing, truncated or wrongly declared spool before reserving', async () => {
  const relay = loopbackClient('http://127.0.0.1:9')
  const path = spoolFile(Buffer.from('abc'))
  const digest = sha256Bytes(Buffer.from('abc'))
  await assert.rejects(
    relay.uploadFile({ path, bytes: 4, sha256: digest, deviceId: 'd', channelId: 'c', purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART', expiresAt: Date.now() + 60_000 }),
    (error) => error.code === 'invalid_argument',
  )
  await assert.rejects(
    relay.uploadFile({ path, bytes: 3, sha256: new Uint8Array(31), deviceId: 'd', channelId: 'c', purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART', expiresAt: Date.now() + 60_000 }),
    (error) => error.code === 'invalid_argument',
  )
  await assert.rejects(
    relay.uploadFile({ path: `${path}.missing`, bytes: 3, sha256: digest, deviceId: 'd', channelId: 'c', purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART', expiresAt: Date.now() + 60_000 }),
    (error) => error.code === 'invalid_argument',
  )
})
