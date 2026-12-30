/**
 * `client_request_id` idempotency: replay a cached definite result for the same
 * request ID and digest, reject a reused ID with a different payload, coalesce
 * concurrent duplicates and never cache thrown errors.
 */

import { ERROR, rpcError } from './constants.js'

/** Default idempotency window: ten minutes. */
export const DEFAULT_DEDUPE_TTL_MS = 600_000

/** Default bounded cache size. */
export const DEFAULT_DEDUPE_MAX_ENTRIES = 1024

/**
 * Create a server-incarnation-scoped request dedupe book.
 *
 * @param {object} [options]
 * @param {number} [options.ttlMs=600000] how long a definite result is replayable
 * @param {number} [options.maxEntries=1024] bounded cache size
 * @param {(result: unknown) => boolean} [options.cacheable] cache predicate; results
 *   it rejects are returned but never stored (`replayed` stays false)
 * @param {() => number} [options.now] clock, injectable for tests
 */
export function createRequestDedupe({
  ttlMs = DEFAULT_DEDUPE_TTL_MS,
  maxEntries = DEFAULT_DEDUPE_MAX_ENTRIES,
  cacheable = () => true,
  now = Date.now,
} = {}) {
  if (!Number.isSafeInteger(ttlMs) || ttlMs < 1) throw new RangeError('ttlMs must be a positive integer')
  if (!Number.isSafeInteger(maxEntries) || maxEntries < 1) throw new RangeError('maxEntries must be a positive integer')
  if (typeof cacheable !== 'function') throw new TypeError('cacheable must be a function')
  if (typeof now !== 'function') throw new TypeError('now must be a function')
  const entries = new Map()
  let closed = false

  function evict(nowMs) {
    for (const [key, entry] of entries) {
      if (entry.expiresAt <= nowMs) entries.delete(key)
    }
  }

  function prune() {
    if (entries.size <= maxEntries) return
    for (const [key, entry] of entries) {
      if (entries.size <= maxEntries) break
      if (entry.state === 'done') entries.delete(key)
    }
  }

  function settle(key, entry, result) {
    for (const waiter of entry.waiters) waiter.resolve(result)
    entry.waiters.length = 0
    if (closed || !cacheable(result)) {
      entries.delete(key)
      return
    }
    entry.state = 'done'
    entry.result = result
    entry.expiresAt = now() + ttlMs
    // Keep recently replayed entries at the tail of the bounded map.
    entries.delete(key)
    entries.set(key, entry)
    prune()
  }

  /**
   * Execute `execute` once per distinct `(key, digest)` pair.
   *
   * @returns {Promise<{result: unknown, replayed: boolean}>}
   */
  async function run(key, digest, execute) {
    if (typeof key !== 'string' || key.length === 0) throw new TypeError('request dedupe key must be a non-empty string')
    if (typeof digest !== 'string' || digest.length === 0) throw new TypeError('request dedupe digest must be a non-empty string')
    if (typeof execute !== 'function') throw new TypeError('request dedupe execute must be a function')
    if (closed) throw new Error('request dedupe closed')
    const nowMs = now()
    evict(nowMs)
    const existing = entries.get(key)
    if (existing) {
      if (existing.digest !== digest) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch', { reason: 'client_request_id_reused' })
      }
      if (existing.state === 'running') {
        return {
          result: await new Promise((resolve, reject) => {
            existing.waiters.push({ resolve, reject })
          }),
          replayed: true,
        }
      }
      entries.delete(key)
      entries.set(key, existing)
      return { result: existing.result, replayed: true }
    }
    const entry = { digest, state: 'running', waiters: [], result: undefined, expiresAt: nowMs + ttlMs }
    entries.set(key, entry)
    prune()
    try {
      const result = await execute()
      settle(key, entry, result)
      return { result, replayed: false }
    } catch (error) {
      entries.delete(key)
      for (const waiter of entry.waiters) waiter.reject(error)
      entry.waiters.length = 0
      throw error
    }
  }

  function clear() {
    closed = true
    for (const entry of entries.values()) {
      for (const waiter of entry.waiters) waiter.reject(new Error('request dedupe closed'))
      entry.waiters.length = 0
    }
    entries.clear()
  }

  return { run, size: () => entries.size, clear, close: clear }
}
