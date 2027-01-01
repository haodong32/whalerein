/**
 * Bounded staged transfers for large JSON-RPC requests and replies. The
 * transfer protocol is product-neutral; the product spec supplies the method
 * allowlist and the shared staging budget.
 */

import { randomUUID } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, rpcError } from './constants.js'

const DEFAULT_LIMIT = 100 * 1024 * 1024
const DEFAULT_CHUNK = 2 * 1024 * 1024
const DEFAULT_LEASE_MS = 60_000
const DEFAULT_MAX_TRANSFERS = 4

/** Server-wide staging budget shared by every connection. */
export function bulkQuota({ limit = DEFAULT_LIMIT } = {}) {
  if (!Number.isSafeInteger(limit) || limit < 1) throw new RangeError('bulk quota limit must be a positive integer')
  let bytes = 0
  return {
    limit,
    reserve(size) {
      if (bytes + size > limit) throw rpcError(ERROR.LIMIT_EXCEEDED, 'bulk budget exhausted')
      bytes += size
    },
    release(size) { bytes -= size },
    used: () => bytes,
  }
}

/**
 * Build the `bulk.*` method handlers for one connection.
 *
 * @param {object} client transport client (`signal`, `cleanups`)
 * @param {object} quota shared {@link bulkQuota}
 * @param {(method: string, params: object) => unknown} invoke single dispatch gate
 * @param {object} [options]
 * @param {Iterable<string>} options.methods bulk allowlist from the product spec
 * @param {number} [options.chunkSize] base64 chunk size
 * @param {number} [options.leaseMs] idle transfer lease (re-armed on accepted read/write progress)
 * @param {number} [options.maxTransfers] concurrent transfers per connection
 * @param {number} [options.inlineLimit] largest inline reply before staging
 * @param {number} [options.maxSize] largest accepted transfer
 */
export function bulkMethods(client, quota, invoke, {
  methods = [],
  chunkSize = DEFAULT_CHUNK,
  leaseMs = DEFAULT_LEASE_MS,
  maxTransfers = DEFAULT_MAX_TRANSFERS,
  inlineLimit = MAX_FRAME_BYTES / 2,
  maxSize = DEFAULT_LIMIT,
} = {}) {
  const allowed = new Set(methods)
  const transfers = new Map()

  function close(id) {
    const transfer = transfers.get(id)
    if (!transfers.delete(id)) return
    clearTimeout(transfer.timer)
    quota.release(transfer.size)
  }

  client.cleanups.add(() => {
    for (const id of transfers.keys()) close(id)
  })

  function armLease(id, transfer) {
    clearTimeout(transfer.timer)
    transfer.timer = setTimeout(() => close(id), leaseMs).unref()
  }

  function start(size, fields) {
    if (transfers.size >= maxTransfers) throw rpcError(ERROR.LIMIT_EXCEEDED, 'too many bulk transfers')
    quota.reserve(size)
    const id = randomUUID()
    const transfer = { size, offset: 0, ...fields, timer: undefined }
    transfers.set(id, transfer)
    armLease(id, transfer)
    return id
  }

  function requireTransfer(id, kind) {
    const transfer = transfers.get(id)
    if (transfer?.kind !== kind) throw rpcError(ERROR.NOT_FOUND, 'bulk transfer not found')
    return transfer
  }

  async function execute(method, params) {
    if (!allowed.has(method) || params === null || typeof params !== 'object' || Array.isArray(params)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk invocation')
    }
    client.signal.throwIfAborted()
    const result = await invoke(method, params)
    const data = Buffer.from(JSON.stringify(result))
    if (data.length <= inlineLimit) return { result }
    if (data.length > maxSize) throw rpcError(ERROR.RESPONSE_TOO_LARGE, 'bulk response too large')
    client.signal.throwIfAborted()
    return { id: start(data.length, { kind: 'reply', data }), size: data.length }
  }

  return {
    'bulk.open'({ method, size }) {
      if (!allowed.has(method) || !Number.isSafeInteger(size) || size <= 0 || size > maxSize) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk length or method')
      }
      return { id: start(size, { kind: 'request', method, chunks: [] }) }
    },
    'bulk.write'({ id, offset, data }) {
      const upload = requireTransfer(id, 'request')
      if (offset !== upload.offset || typeof data !== 'string' || data.length > 4 * Math.ceil(chunkSize / 3)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk chunk')
      }
      const chunk = Buffer.from(data, 'base64')
      if (chunk.length !== Math.min(chunkSize, upload.size - upload.offset)
          || chunk.toString('base64') !== data) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk chunk')
      }
      upload.chunks.push(chunk)
      upload.offset += chunk.length
      armLease(id, upload)
      return { offset: upload.offset }
    },
    async 'bulk.exec'({ id, method, params }) {
      if (id === undefined) return execute(method, params)
      const upload = requireTransfer(id, 'request')
      if (upload.offset !== upload.size) throw rpcError(ERROR.INVALID_PARAMS, 'incomplete bulk request')
      let decoded
      try {
        decoded = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(upload.chunks, upload.size)))
      } catch {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk JSON')
      } finally {
        upload.chunks.length = 0
        close(id)
      }
      return execute(upload.method, decoded)
    },
    'bulk.read'({ id, offset }) {
      const reply = requireTransfer(id, 'reply')
      if (!Number.isSafeInteger(offset) || offset < 0 || offset >= reply.size) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk offset')
      }
      armLease(id, reply)
      return { data: reply.data.subarray(offset, offset + chunkSize).toString('base64') }
    },
    'bulk.close'({ id }) {
      close(id)
      return { ok: true }
    },
  }
}
