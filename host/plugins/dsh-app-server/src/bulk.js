import { randomUUID } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, rpcError } from './constants.js'

// A 16 MiB relay payload can expand sixfold when JSON escapes control bytes.
// Keep the local frame ceiling intact even when a complete result is larger.
const LIMIT = 100 * 1024 * 1024
const CHUNK = 2 * 1024 * 1024
const LEASE_MS = 60_000
const METHODS = new Set(['session.state', 'session.send', 'queue.read', 'queue.update'])

export function bulkQuota() {
  let bytes = 0
  return {
    reserve(size) {
      if (bytes + size > LIMIT) throw rpcError(ERROR.LIMIT_EXCEEDED, 'bulk budget exhausted')
      bytes += size
    },
    release(size) { bytes -= size },
  }
}

export function bulkMethods(client, quota, invoke) {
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

  function start(size, fields) {
    if (transfers.size >= 4) throw rpcError(ERROR.LIMIT_EXCEEDED, 'too many bulk transfers')
    quota.reserve(size)
    const id = randomUUID()
    transfers.set(id, { size, offset: 0, timer: setTimeout(() => close(id), LEASE_MS).unref(), ...fields })
    return id
  }

  function requireTransfer(id, kind) {
    const transfer = transfers.get(id)
    if (transfer?.kind !== kind) throw rpcError(ERROR.NOT_FOUND, 'bulk transfer not found')
    return transfer
  }

  async function execute(method, params) {
    if (!METHODS.has(method) || !params || typeof params !== 'object' || Array.isArray(params)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk invocation')
    }
    client.signal.throwIfAborted()
    const result = await invoke(method, params)
    const data = Buffer.from(JSON.stringify(result))
    if (data.length <= MAX_FRAME_BYTES / 2) return { result }
    if (data.length > LIMIT) throw rpcError(ERROR.RESPONSE_TOO_LARGE, 'bulk response too large')
    client.signal.throwIfAborted()
    return { id: start(data.length, { kind: 'reply', data }), size: data.length }
  }

  return {
    'bulk.open'({ method, size }) {
      if (!METHODS.has(method) || !Number.isSafeInteger(size) || size <= 0 || size > LIMIT) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk length or method')
      }
      return { id: start(size, { kind: 'request', method, chunks: [] }) }
    },
    'bulk.write'({ id, offset, data }) {
      const upload = requireTransfer(id, 'request')
      if (offset !== upload.offset || typeof data !== 'string' || data.length > 4 * Math.ceil(CHUNK / 3)) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk chunk')
      }
      const chunk = Buffer.from(data, 'base64')
      if (chunk.length !== Math.min(CHUNK, upload.size - upload.offset) ||
          chunk.toString('base64') !== data) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid bulk chunk')
      }
      upload.chunks.push(chunk)
      upload.offset += chunk.length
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
      return { data: reply.data.subarray(offset, offset + CHUNK).toString('base64') }
    },
    'bulk.close'({ id }) {
      close(id)
      return { ok: true }
    },
  }
}
