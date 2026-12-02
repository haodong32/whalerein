// Test relay object client for attachment object uploads.
//
// It records the exact spool path and ciphertext identity a Host would send,
// never keeps a path after the call returns, and returns the same reference
// shape Access publishes from `finish`.
import { readFileSync } from 'node:fs'

/**
 * @param {object} [options]
 * @param {string|null} [options.failWith] upload failure code.
 * @param {'found'|'missing'|'mismatch'|(() => string)} [options.verifyOutcome]
 *   Access verify answer; a function is evaluated per call.
 */
export function fakeAttachmentRelay({ failWith = null, verifyOutcome = 'found' } = {}) {
  let sequence = 0
  const relay = {
    calls: [],
    objects: [],
    deleted: [],
    fences: [],
    verifies: [],
    failWith,
    verifyOutcome,
    async uploadFile(options) {
      this.calls.push(options)
      if (this.failWith) {
        throw Object.assign(new Error(this.failWith), { code: this.failWith })
      }
      const ciphertext = readFileSync(options.path)
      if (ciphertext.length !== options.bytes) {
        throw Object.assign(new Error('spool length mismatch'), { code: 'invalid_argument' })
      }
      sequence += 1
      const object = {
        object_id: sequence.toString(16).padStart(32, 'a'),
        owner_node_id: 'node-1',
        ciphertext_bytes: ciphertext.length,
        sha256: options.sha256,
        expires_at_unix_ms: options.expiresAt,
        purpose: options.purpose,
      }
      this.objects.push({ ciphertext, scope: options, object })
      return object
    },
    async verify(objectId, { deviceId = '' } = {}) {
      this.verifies.push({ objectId, deviceId })
      const outcome = typeof this.verifyOutcome === 'function'
        ? this.verifyOutcome({ objectId, deviceId })
        : this.verifyOutcome
      if (outcome instanceof Error) throw outcome
      return { outcome }
    },
    async delete({ objectId } = {}) {
      this.deleted.push(objectId)
      return { cancelled: true }
    },
    async fenceScope(scope) {
      this.fences.push(scope)
      if (this.failFence) throw Object.assign(new Error('fence unavailable'), { code: 'unavailable' })
      return { fenced: true }
    },
  }
  return relay
}
