// Test relay object client for attachment object uploads.
//
// It records the exact spool path and ciphertext identity a Host would send,
// never keeps a path after the call returns, and returns the same reference
// shape Access publishes from `finish`.
import { readFileSync } from 'node:fs'

export function fakeAttachmentRelay({ failWith = null } = {}) {
  let sequence = 0
  const relay = {
    calls: [],
    objects: [],
    failWith,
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
  }
  return relay
}