import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, readdirSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { AttachmentSpool } from '../src/attachments/spool.js'
import { decryptFrames } from './support/attachment-crypto.js'
import {
  ATTACHMENT_FRAME_BYTES, FrameEncryptor, attachmentAad, frameNonce,
} from '../src/attachments/stream.js'

test('attachment AAD and STREAM nonces match the fixed v4 profile', () => {
  const nonce = new Uint8Array([1, 2, 3, 4, 5, 6, 7])
  assert.equal(
    attachmentAad(nonce, 5).toString(),
    'whalerein/attachment/v4|01020304050607|5',
  )
  assert.deepEqual([...frameNonce(nonce, 0, false)], [1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0, 0])
  assert.deepEqual([...frameNonce(nonce, 0x01020304, true)], [1, 2, 3, 4, 5, 6, 7, 1, 2, 3, 4, 1])
  assert.throws(() => frameNonce(new Uint8Array(6), 0, false), TypeError)
  assert.throws(() => frameNonce(nonce, -1, false), TypeError)
  assert.throws(() => frameNonce(nonce, 0xffffffff, false), TypeError)
  assert.throws(() => attachmentAad(nonce, -1), TypeError)
})

test('the encryptor reproduces the Rust STREAM golden vector', () => {
  // Generated with RustCrypto aead 0.5.2 EncryptorBE32<ChaCha20Poly1305>,
  // key [3; 32], nonce [4; 7], AAD "aad", encrypt_last(""). This pins the
  // last-frame flag and the u32 length prefix against the Rust reference.
  const expected = Buffer.from('0000001016dd2f8a548a2dd5e1e0b2d57476e586', 'hex')
  const encryptor = new FrameEncryptor(new Uint8Array(32).fill(3), new Uint8Array(7).fill(4), Buffer.from('aad'))
  assert.deepEqual(encryptor.finish(), expected)
})

test('frame framing is 1 MiB plaintext, exact lengths and independently decryptable', () => {
  const key = new Uint8Array(32).fill(9)
  const nonce = new Uint8Array([1, 9, 8, 7, 6, 5, 4])
  const aad = attachmentAad(nonce, ATTACHMENT_FRAME_BYTES + 1)
  const plaintext = Buffer.alloc(ATTACHMENT_FRAME_BYTES + 1, 0x5a)
  const encryptor = new FrameEncryptor(key, nonce, aad)
  const frames = []
  for (let offset = 0; offset < plaintext.length; offset += 7777) {
    frames.push(encryptor.push(plaintext.subarray(offset, offset + 7777)))
  }
  frames.push(encryptor.finish())
  const sealed = Buffer.concat(frames)
  assert.equal(sealed.readUInt32BE(0), ATTACHMENT_FRAME_BYTES + 16)
  const first = 4 + ATTACHMENT_FRAME_BYTES + 16
  assert.equal(sealed.readUInt32BE(first), 1 + 16)
  assert.equal(sealed.length, first + 4 + 1 + 16)
  assert.deepEqual(decryptFrames(key, nonce, aad, sealed), plaintext)

  const empty = new FrameEncryptor(key, nonce, attachmentAad(nonce, 0))
  const emptyFrames = empty.finish()
  assert.equal(emptyFrames.readUInt32BE(0), 16)
  assert.equal(emptyFrames.length, 20)
  assert.deepEqual(decryptFrames(key, nonce, attachmentAad(nonce, 0), emptyFrames), Buffer.alloc(0))
  assert.throws(() => empty.finish(), TypeError)
  assert.throws(() => empty.push(Buffer.from('x')), TypeError)
})

test('the spool writes owner-only ciphertext, proves both digests and unlinks on dispose', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-spool-test-'))
  const key = new Uint8Array(32).fill(7)
  const nonce = new Uint8Array([7, 6, 5, 4, 3, 2, 1])
  const plaintext = Buffer.from('spooled attachment bytes')
  const aad = attachmentAad(nonce, plaintext.length)
  const spool = await AttachmentSpool.create({ key, nonce, aad, dir })
  assert.equal(readdirSync(dir).length, 1)
  await spool.push(plaintext.subarray(0, 5))
  await spool.push(plaintext.subarray(5))
  const spooled = await spool.finish()
  assert.equal(spooled.plaintextBytes, plaintext.length)
  assert.equal(spooled.ciphertextBytes, readFileSync(spooled.path).length)
  assert.equal(spooled.plaintextSha256.length, 32)
  assert.equal(spooled.ciphertextSha256.length, 32)
  const ciphertext = readFileSync(spooled.path)
  assert.deepEqual(decryptFrames(key, nonce, aad, ciphertext), plaintext)
  await spooled.dispose()
  assert.deepEqual(readdirSync(dir), [])

  const aborted = await AttachmentSpool.create({ key, nonce, aad, dir })
  await aborted.push(plaintext.subarray(0, 1))
  await aborted.dispose()
  assert.deepEqual(readdirSync(dir), [])

  const closed = await AttachmentSpool.create({ key, nonce, aad, dir })
  await closed.push(plaintext)
  const finished = await closed.finish()
  await assert.rejects(closed.push(plaintext), TypeError)
  await finished.dispose()
  assert.deepEqual(readdirSync(dir), [])
})