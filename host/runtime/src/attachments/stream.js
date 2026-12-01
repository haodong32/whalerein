// STREAM AEAD framing for one attachment relay object.
//
// The wire profile is fixed by proto/v1/WIRE.md and the Rust reference in
// host/hub/src/transport/attachment_stream.rs: 1 MiB plaintext frames, each
// sealed with ChaCha20-Poly1305, prefixed by `u32 BE ciphertext_len`. The
// ChaCha nonce is the 7-byte attachment nonce, the 4-byte big-endian frame
// counter and a one-byte last-frame flag. Associated data is
// `whalerein/attachment/v4|<nonce_hex>|<plaintext_bytes>`.
import { chacha20poly1305 } from '@noble/ciphers/chacha.js'

export const ATTACHMENT_FRAME_BYTES = 1024 * 1024
export const ATTACHMENT_NONCE_BYTES = 7
export const ATTACHMENT_TAG_BYTES = 16
const MAX_FRAME_COUNTER = 0xfffffffe

function asBytes(value) {
  if (value instanceof Uint8Array) return value
  throw new TypeError('attachment byte value must be a Uint8Array')
}

/** Exact STREAM nonce for one frame. */
export function frameNonce(prefix, counter, last) {
  if (!(prefix instanceof Uint8Array) || prefix.length !== ATTACHMENT_NONCE_BYTES) {
    throw new TypeError('attachment nonce must be 7 bytes')
  }
  if (!Number.isSafeInteger(counter) || counter < 0 || counter > MAX_FRAME_COUNTER) {
    throw new TypeError('attachment frame counter invalid')
  }
  const nonce = new Uint8Array(ATTACHMENT_NONCE_BYTES + 5)
  nonce.set(prefix, 0)
  nonce[7] = (counter >>> 24) & 0xff
  nonce[8] = (counter >>> 16) & 0xff
  nonce[9] = (counter >>> 8) & 0xff
  nonce[10] = counter & 0xff
  nonce[11] = last ? 1 : 0
  return nonce
}

/** Exact associated data for one attachment object. */
export function attachmentAad(nonce, plaintextBytes) {
  if (!(nonce instanceof Uint8Array) || nonce.length !== ATTACHMENT_NONCE_BYTES) {
    throw new TypeError('attachment nonce must be 7 bytes')
  }
  if (!Number.isSafeInteger(plaintextBytes) || plaintextBytes < 0) {
    throw new TypeError('attachment plaintext length invalid')
  }
  const nonceHex = Buffer.from(nonce).toString('hex')
  return Buffer.from(`whalerein/attachment/v4|${nonceHex}|${plaintextBytes}`, 'utf8')
}

/**
 * Incremental frame encryptor. Only one plaintext frame and one ciphertext
 * frame are held at a time, so spooling never buffers the whole attachment.
 */
export class FrameEncryptor {
  #key
  #prefix
  #aad
  #counter = 0
  #buffer = Buffer.alloc(0)
  #finished = false

  constructor(key, nonce, aad) {
    if (!(key instanceof Uint8Array) || key.length !== 32) {
      throw new TypeError('attachment key must be 32 bytes')
    }
    if (!(aad instanceof Uint8Array)) throw new TypeError('attachment associated data invalid')
    frameNonce(nonce, 0, false)
    this.#key = key
    this.#prefix = nonce
    this.#aad = aad
  }

  #seal(plaintext, last) {
    const cipher = chacha20poly1305(this.#key, frameNonce(this.#prefix, this.#counter, last), this.#aad)
    const sealed = cipher.encrypt(asBytes(plaintext))
    const frame = Buffer.allocUnsafe(4 + sealed.length)
    frame.writeUInt32BE(sealed.length, 0)
    frame.set(sealed, 4)
    if (!last) this.#counter += 1
    return frame
  }

  /** Append plaintext and return every complete encrypted frame. */
  push(data) {
    if (this.#finished) throw new TypeError('attachment encryptor is finished')
    const chunk = asBytes(data)
    if (chunk.length === 0) return Buffer.alloc(0)
    this.#buffer = Buffer.concat([this.#buffer, chunk])
    const frames = []
    while (this.#buffer.length >= ATTACHMENT_FRAME_BYTES) {
      const frame = this.#buffer.subarray(0, ATTACHMENT_FRAME_BYTES)
      this.#buffer = this.#buffer.subarray(ATTACHMENT_FRAME_BYTES)
      frames.push(this.#seal(frame, false))
    }
    return frames.length === 0 ? Buffer.alloc(0) : Buffer.concat(frames)
  }

  /** Seal the final (possibly empty) frame exactly once. */
  finish() {
    if (this.#finished) throw new TypeError('attachment encryptor is finished')
    this.#finished = true
    const frame = this.#seal(this.#buffer, true)
    this.#buffer = Buffer.alloc(0)
    return frame
  }
}