// Independent STREAM frame decryption through Node's OpenSSL implementation.
import assert from 'node:assert/strict'
import { createDecipheriv } from 'node:crypto'

export function decryptFrames(key, prefix, aad, frames) {
  const plaintext = []
  let rest = frames
  let counter = 0
  while (rest.length > 0) {
    assert.ok(rest.length >= 4, 'frame length prefix')
    const length = rest.readUInt32BE(0)
    assert.ok(length >= 16 && length <= 4 + rest.length, 'frame ciphertext length')
    rest = rest.subarray(4)
    const sealed = rest.subarray(0, length)
    rest = rest.subarray(length)
    const last = rest.length === 0
    const iv = Buffer.alloc(12)
    Buffer.from(prefix).copy(iv, 0)
    iv.writeUInt32BE(counter, 7)
    iv[11] = last ? 1 : 0
    const decipher = createDecipheriv(
      'chacha20-poly1305', Buffer.from(key), iv, { authTagLength: 16 },
    )
    decipher.setAAD(Buffer.from(aad))
    decipher.setAuthTag(sealed.subarray(sealed.length - 16))
    plaintext.push(Buffer.concat([
      decipher.update(sealed.subarray(0, sealed.length - 16)),
      decipher.final(),
    ]))
    if (!last) counter += 1
  }
  return Buffer.concat(plaintext)
}
