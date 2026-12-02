// Real-path Attachment smoke test.
//
// This runs the production RelayObjectClient HTTP code against a loopback
// Access-shaped server: reserve (including the epoch-6 S3/access-http mode
// negotiation), upload, finish, verify, fence and download. The server checks
// the wire body, every Host signature and the attachment scope header, and the
// downloaded ciphertext is decrypted with the independent STREAM decoder.
import test from 'node:test'
import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import { mkdtempSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { ed25519 } from '@noble/curves/ed25519.js'
import { RelayObjectClient, relayFenceSignedText, relaySignedText } from '../src/access/relay-client.js'
import { AttachmentSpool } from '../src/attachments/spool.js'
import { attachmentAad } from '../src/attachments/stream.js'
import { authorizationPublicKey } from '../src/security/host-auth.js'
import { hex, sha256Bytes } from '../src/security/digest.js'
import { codec } from '../src/protocol.js'
import { decryptFrames } from './support/attachment-crypto.js'

const HOST = 'host-1'
const DEVICE = 'device-1'
const SESSION = 'session-1'
const NOW = 1_700_000_000_000
const OBJECT_ID = 'c'.repeat(32)
const privateKey = new Uint8Array(randomBytes(32))
const publicKey = authorizationPublicKey(privateKey)

function requestBody(request) {
  return new Promise((resolve, reject) => {
    const chunks = []
    request.on('data', (chunk) => chunks.push(chunk))
    request.on('end', () => resolve(Buffer.concat(chunks)))
    request.on('error', reject)
  })
}

function sendJson(response, value, status = 200) {
  const body = JSON.stringify(value)
  response.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) })
  response.end(body)
}

function serve(handler, failures = []) {
  const server = createServer((request, response) => {
    Promise.resolve(handler(request, response)).catch((error) => {
      failures.push(error)
      if (!response.headersSent) response.writeHead(500)
      response.end()
    })
  })
  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address()
      resolve({
        origin: `http://127.0.0.1:${port}`,
        close: () => new Promise((done) => {
          server.closeAllConnections?.()
          server.close(() => done())
        }),
      })
    })
  })
}

function signedByHost(headers, text) {
  const signature = Buffer.from(headers['whalerein-host-signature'] ?? '', 'base64url')
  return ed25519.verify(signature, new TextEncoder().encode(text), publicKey)
}

test('the real relay client reserves, uploads, verifies, fences and downloads a decryptable object', async () => {
  const fixtureErrors = []
  const reserveBodies = []
  const uploads = []
  const verifyRequests = []
  const fenceBodies = []
  let stored = null
  let finishBody = null

  const access = await serve(async (request, response) => {
    const body = await requestBody(request)
    if (request.method === 'POST' && request.url === '/v1/relay/objects') {
      const parsed = JSON.parse(body.toString('utf8'))
      reserveBodies.push({ parsed, headers: request.headers })
      assert.equal(parsed.relay_version, 6)
      assert.equal(parsed.host_id, HOST)
      assert.equal(parsed.device_id, DEVICE)
      assert.equal(parsed.session_id, SESSION)
      assert.equal(request.headers['whalerein-attachment-scope'], SESSION)
      const ciphertextBytes = Number(parsed.ciphertext_bytes)
      assert.equal(
        ed25519.verify(
          Buffer.from(parsed.signature, 'base64url'),
          new TextEncoder().encode(relaySignedText('reserve', {
            relayVersion: 6, hostId: HOST, deviceId: DEVICE, sessionId: SESSION,
            channelId: 'channel-1', purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
            partId: hex(sha256Bytes(Buffer.from('a1'))), ciphertextBytes,
            sha256Hex: Buffer.from(parsed.sha256, 'base64').toString('hex'),
            expiresAt: Number(parsed.expires_at_unix_ms), signedAt: NOW,
          })),
          publicKey,
        ),
        true,
        'the reserve body carries a valid Host signature',
      )
      if (parsed.part_intents.length > 0) {
        // Epoch-6 access-http deployments reject the S3-only manifest.
        sendJson(response, { code: 'conflict', reason: 'backend_mismatch' }, 409)
        return
      }
      sendJson(response, {
        object_id: OBJECT_ID,
        owner_node_id: 'node-1',
        upload_path: `/v1/relay/objects/${OBJECT_ID}`,
        max_bytes: ciphertextBytes,
        expires_at_unix_ms: NOW + 60_000,
        upload_timeout_ms: 30_000,
      })
      return
    }
    if (request.method === 'PUT' && request.url === `/v1/relay/objects/${OBJECT_ID}`) {
      assert.equal(request.headers['content-length'], String(body.length))
      assert.equal(
        signedByHost(request.headers, relaySignedText('upload', {
          relayVersion: 6, objectId: OBJECT_ID, ciphertextBytes: body.length,
          sha256Hex: hex(sha256Bytes(body)),
          signedAt: NOW,
        })),
        true,
      )
      uploads.push({ headers: request.headers, body })
      stored = body
      response.writeHead(204)
      response.end()
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${OBJECT_ID}/finish`) {
      finishBody = JSON.parse(body.toString('utf8'))
      assert.equal(Number(finishBody.ciphertext_bytes), stored.length)
      assert.equal(Buffer.from(finishBody.sha256, 'base64').toString('hex'), hex(sha256Bytes(stored)))
      assert.equal(
        ed25519.verify(
          Buffer.from(finishBody.signature, 'base64url'),
          new TextEncoder().encode(relaySignedText('finish', {
            relayVersion: 6, objectId: OBJECT_ID, ciphertextBytes: stored.length,
            sha256Hex: hex(sha256Bytes(stored)), signedAt: NOW,
          })),
          publicKey,
        ),
        true,
      )
      sendJson(response, {
        object_id: OBJECT_ID,
        owner_node_id: 'node-1',
        purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
        ciphertext_bytes: stored.length,
        sha256: Buffer.from(sha256Bytes(stored)).toString('base64'),
        expires_at_unix_ms: NOW + 60_000,
      })
      return
    }
    if (request.method === 'POST' && request.url === `/v1/relay/objects/${OBJECT_ID}/verify`) {
      verifyRequests.push(request.headers)
      assert.equal(request.headers['whalerein-relay-epoch'], '6')
      assert.equal(request.headers['whalerein-host-id'], HOST)
      assert.equal(request.headers['whalerein-device-id'], DEVICE)
      assert.equal(
        signedByHost(request.headers, relaySignedText('object', {
          relayVersion: 6, objectId: OBJECT_ID, signedAt: NOW,
        })),
        true,
      )
      response.writeHead(204)
      response.end()
      return
    }
    if (request.method === 'POST' && request.url === '/v1/relay/attachments/fence') {
      const parsed = JSON.parse(body.toString('utf8'))
      fenceBodies.push(parsed)
      assert.equal(request.headers['whalerein-relay-epoch'], '6')
      assert.equal(parsed.host_id, HOST)
      assert.equal(parsed.scope, SESSION)
      assert.equal(
        ed25519.verify(
          Buffer.from(parsed.signature, 'base64url'),
          new TextEncoder().encode(relayFenceSignedText(HOST, SESSION, parsed.signed_at_unix_ms)),
          publicKey,
        ),
        true,
      )
      response.writeHead(204)
      response.end()
      return
    }
    if (request.method === 'GET' && request.url === `/v1/relay/objects/${OBJECT_ID}`) {
      assert.equal(
        signedByHost(request.headers, relaySignedText('object', {
          relayVersion: 6, objectId: OBJECT_ID, signedAt: NOW,
        })),
        true,
      )
      response.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': stored.length })
      response.end(stored)
      return
    }
    response.writeHead(404)
    response.end()
  }, fixtureErrors)

  const spoolDir = mkdtempSync(join(tmpdir(), 'whalerein-smoke-spool-'))
  const client = new RelayObjectClient({
    origin: access.origin,
    hostId: HOST,
    privateKey,
    codec: codec(),
    now: () => NOW,
    timeoutMs: 30_000,
  })
  const key = randomBytes(32)
  const nonce = randomBytes(7)
  const plaintext = Buffer.from('real-path attachment smoke: reserve, upload, fence and decrypt')
  const aad = attachmentAad(nonce, plaintext.length)
  const spool = await AttachmentSpool.create({ key, nonce, aad, dir: spoolDir })
  let sealed = null
  try {
    await spool.push(plaintext)
    sealed = await spool.finish()
    const object = await client.uploadFile({
      path: sealed.path,
      bytes: sealed.ciphertextBytes,
      sha256: sealed.ciphertextSha256,
      deviceId: DEVICE,
      sessionId: SESSION,
      channelId: 'channel-1',
      purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
      partId: hex(sha256Bytes(Buffer.from('a1'))),
      expiresAt: NOW + 60_000,
    })
    assert.equal(object.object_id, OBJECT_ID)
    assert.equal(Number(object.ciphertext_bytes), sealed.ciphertextBytes)
    assert.equal(reserveBodies.length, 2, 'the S3 manifest is refused once, then access-http is used')
    assert.equal(reserveBodies[0].parsed.part_intents.length, 1)
    assert.equal(reserveBodies[1].parsed.part_intents.length, 0)
    assert.equal(uploads.length, 1)
    assert.equal(finishBody !== null, true)

    assert.deepEqual(await client.verify(OBJECT_ID, { deviceId: DEVICE }), { outcome: 'found' })
    assert.equal(verifyRequests.length, 1)
    assert.deepEqual(await client.fenceScope(SESSION), { fenced: true })
    assert.equal(fenceBodies.length, 1)

    const downloaded = await client.fetch({
      reference: {
        object_id: OBJECT_ID,
        owner_node_id: 'node-1',
        ciphertext_bytes: Number(object.ciphertext_bytes),
        sha256: object.sha256,
        expires_at_unix_ms: Number(object.expires_at_unix_ms),
        purpose: object.purpose,
      },
      envelopeBytes: 1024 * 1024,
    })
    assert.deepEqual(decryptFrames(key, nonce, aad, Buffer.from(downloaded)), plaintext)
  } catch (error) {
    // Surface a fixture assertion instead of the client's generic 500.
    throw fixtureErrors[0] ?? error
  } finally {
    await sealed?.dispose()
    await spool.dispose()
    await access.close()
  }
})
