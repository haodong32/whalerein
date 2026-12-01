// One encrypted attachment spool file.
//
// Native bytes are encrypted as they arrive and written to an owner-only
// temporary file. The spool owns the file from creation until `finish`, and the
// finished object owns it until `dispose`. A failed create, push, finish or
// upload therefore never leaves a `whalerein-attachment-*` file behind.
import { createHash, randomBytes } from 'node:crypto'
import { open, unlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { ATTACHMENT_FRAME_BYTES, FrameEncryptor } from './stream.js'

function tempPath(dir) {
  return join(dir, `whalerein-attachment-${randomBytes(16).toString('hex')}`)
}

async function unlinkQuietly(path) {
  if (typeof path !== 'string' || path === '') return
  try {
    await unlink(path)
  } catch {
    // Removal is best effort and idempotent; a successful upload or a crashed
    // process may already have removed the file.
  }
}

/** A finished spool owns its path and removes it on dispose. */
export class SpooledAttachment {
  constructor(path, { plaintextBytes, plaintextSha256, ciphertextBytes, ciphertextSha256 }) {
    this.path = path
    this.plaintextBytes = plaintextBytes
    this.plaintextSha256 = plaintextSha256
    this.ciphertextBytes = ciphertextBytes
    this.ciphertextSha256 = ciphertextSha256
    this.disposed = false
  }

  async dispose() {
    if (this.disposed) return
    this.disposed = true
    await unlinkQuietly(this.path)
  }
}

/** Create and incrementally fill one encrypted spool file. */
export class AttachmentSpool {
  #handle
  #path
  #encryptor
  #plaintext = createHash('sha256')
  #ciphertext = createHash('sha256')
  #plaintextBytes = 0
  #ciphertextBytes = 0
  #finished = false
  #disposed = false

  constructor(handle, path, encryptor) {
    this.#handle = handle
    this.#path = path
    this.#encryptor = encryptor
  }

  static async create({ key, nonce, aad, dir = tmpdir() }) {
    if (typeof dir !== 'string' || dir === '') throw new TypeError('attachment spool directory invalid')
    const path = tempPath(dir)
    const handle = await open(path, 'wx', 0o600)
    try {
      return new AttachmentSpool(handle, path, new FrameEncryptor(key, nonce, aad))
    } catch (error) {
      await handle.close().catch(() => {})
      await unlinkQuietly(path)
      throw error
    }
  }

  get path() {
    return this.#path
  }

  #write(frames) {
    if (frames.length === 0) return Promise.resolve()
    this.#ciphertext.update(frames)
    this.#ciphertextBytes += frames.length
    return this.#handle.write(frames)
  }

  /** Encrypt and append native plaintext. */
  async push(data) {
    if (this.#disposed || this.#finished) throw new TypeError('attachment spool is closed')
    if (!(data instanceof Uint8Array)) throw new TypeError('attachment spool chunk invalid')
    if (data.length === 0) return
    this.#plaintext.update(data)
    this.#plaintextBytes += data.length
    await this.#write(this.#encryptor.push(data))
  }

  /** Seal the final frame, flush the file and hand over its path. */
  async finish() {
    if (this.#disposed || this.#finished) throw new TypeError('attachment spool is closed')
    this.#finished = true
    try {
      await this.#write(this.#encryptor.finish())
      await this.#handle.sync()
      await this.#handle.close()
      this.#handle = null
    } catch (error) {
      await this.#handle?.close().catch(() => {})
      this.#handle = null
      await this.dispose()
      throw error
    }
    const path = this.#path
    this.#path = null
    return new SpooledAttachment(path, {
      plaintextBytes: this.#plaintextBytes,
      plaintextSha256: this.#plaintext.digest(),
      ciphertextBytes: this.#ciphertextBytes,
      ciphertextSha256: this.#ciphertext.digest(),
    })
  }

  /** Remove an unfinished spool; safe to call more than once. */
  async dispose() {
    if (this.#disposed) return
    this.#disposed = true
    try { await this.#handle?.close() } catch { /* closing is contained */ }
    this.#handle = null
    const path = this.#path
    this.#path = null
    await unlinkQuietly(path)
  }
}

export { ATTACHMENT_FRAME_BYTES }