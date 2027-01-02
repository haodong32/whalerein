import { createHash, randomBytes } from 'node:crypto'
import { stat } from 'node:fs/promises'

import { ERROR, rpcError } from './constants.js'

const DEFAULT_CHUNK = 1024 * 1024
const MAX_CHUNK = 4 * DEFAULT_CHUNK
const MAX_HANDLES = 16
const FALLBACK_MEDIA_TYPE = 'application/octet-stream'

export function normalizeMediaType(value) {
  return typeof value === 'string' && value.length > 0 && value.length <= 128 && !/[^A-Za-z0-9/+._-]/.test(value)
    ? value
    : FALLBACK_MEDIA_TYPE
}

function parseReference(value) {
  let ref
  try {
    ref = typeof value === 'string' ? JSON.parse(value) : value
  } catch {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
  }
  if (!ref || !/^sha256:[a-f0-9]{64}$/.test(ref.attachmentId) || !Number.isSafeInteger(ref.bytes) || ref.bytes < 0) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
  }
  return ref
}

async function readPart(entry, limit) {
  const output = Buffer.allocUnsafe(limit)
  let length = 0
  async function refill() {
    while (entry.remaining.length === 0 && !entry.ended) {
      const { done, value } = await entry.iterator.next()
      if (done) entry.ended = true
      else entry.remaining = value
    }
  }
  while (length < limit) {
    await refill()
    if (entry.ended) break
    const take = entry.remaining.subarray(0, limit - length)
    output.set(take, length)
    length += take.length
    entry.remaining = entry.remaining.subarray(take.length)
  }
  // Advancing one chunk lets an exact multiple of the limit terminate on the
  // last data response and completes native integrity verification.
  await refill()
  return output.subarray(0, length)
}

export function createAttachments(
  service,
  { imageBudget = 64 * 1024 * 1024, ttlMs = 60_000, workspaceImages = null } = {},
) {
  const hasNative = typeof service?.readImage === 'function' && typeof service?.readFileStream === 'function'
  if (!hasNative && !workspaceImages) return {}
  const clients = new WeakMap()
  let reservedImages = 0

  function handles(client) {
    let table = clients.get(client)
    if (!table) {
      table = new Map()
      clients.set(client, table)
      client.cleanups.add(() => Promise.allSettled([...table.keys()].map(handle => close({ handle }, client))))
    }
    return table
  }

  async function close({ handle }, client) {
    const table = clients.get(client)
    const entry = table?.get(handle)
    if (entry) {
      table.delete(handle)
      clearTimeout(entry.timer)
      entry.controller.abort()
      try {
        await entry.opening
        await entry.pulling
      } catch {
        // A read cancelled by close has no result to retain.
      }
      reservedImages -= entry.reserved
      await entry.iterator?.return?.()
      entry.data = null
      entry.last = null
    }
    return { ok: true }
  }

  async function open({ session_id, attachment_ref }, client) {
    if (typeof session_id !== 'string' || !session_id) throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    const ref = parseReference(attachment_ref)
    const table = handles(client)
    if (table.size >= MAX_HANDLES) {
      // Evict the oldest idle completed handle before rejecting so a busy
      // multi-device Host does not hit the cap because of finished transfers
      // waiting for their TTL.
      let evicted = false
      for (const [existingHandle, existing] of table.entries()) {
        if (existing.last?.final && !existing.pulling && !existing.opening) {
          await close({ handle: existingHandle }, client)
          evicted = true
          break
        }
      }
      if (!evicted && table.size >= MAX_HANDLES) {
        throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
      }
    }
    const handle = randomBytes(16).toString('hex')
    const controller = new AbortController()
    const signal = AbortSignal.any([client.signal, controller.signal])
    const workspaceEntry = workspaceImages?.lookup?.(session_id, ref.attachmentId) ?? null
    const mediaType = workspaceEntry ? normalizeMediaType(workspaceEntry.mediaType) : normalizeMediaType(ref.mediaType)
    const isImage = mediaType.startsWith('image/') || (Number.isFinite(ref.width) && Number.isFinite(ref.height))
    const entry = {
      controller, reserved: 0, total: ref.bytes, offset: 0, remaining: Buffer.alloc(0), ended: false,
      pullingOffset: null, pullingLimit: 0, hash: createHash('sha256'), expires: Date.now() + ttlMs,
    }
    table.set(handle, entry)
    entry.timer = setTimeout(() => { void close({ handle }, client).catch(() => {}) }, ttlMs).unref()

    async function load() {
      if (workspaceEntry) {
        const size = workspaceEntry.bytes
        if (size > imageBudget - reservedImages) throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
        reservedImages += size
        entry.reserved = size
        const stored = await workspaceImages.readImage(session_id, ref.attachmentId, signal)
        const data = stored?.data
        if (!(data instanceof Uint8Array)) throw rpcError(ERROR.NOT_FOUND, 'not_found')
        if (data.length > imageBudget - reservedImages + size) throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
        reservedImages += data.length - size
        entry.reserved = data.length
        entry.data = data
        entry.total = data.length
      } else if (!hasNative) {
        throw rpcError(ERROR.NOT_FOUND, 'not_found')
      } else if (isImage) {
        const path = service.imageHostPath?.(ref)
        const size = path ? (await stat(path)).size : ref.bytes
        signal.throwIfAborted()
        if (size > imageBudget - reservedImages) throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
        reservedImages += size
        entry.reserved = size
        const stored = await service.readImage(ref, signal)
        const data = stored?.data
        if (!(data instanceof Uint8Array)) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
        if (data.length > imageBudget - reservedImages + size) throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
        reservedImages += data.length - size
        entry.reserved = data.length
        entry.data = data
        entry.total = data.length
      } else {
        entry.iterator = service.readFileStream(ref, signal)[Symbol.asyncIterator]()
      }
    }

    try {
      entry.opening = load()
      await entry.opening
      signal.throwIfAborted()
    } catch (error) {
      await close({ handle }, client)
      if (error.code === 'ATTACHMENT_NOT_FOUND' || error.code === 'ENOENT') throw rpcError(ERROR.NOT_FOUND, 'not_found')
      throw error
    } finally {
      entry.opening = null
    }
    return {
      handle, media_type: mediaType, name: typeof ref.name === 'string' ? ref.name : '', size: entry.total,
      max_chunk_bytes: MAX_CHUNK, expires_at_unix_ms: entry.expires,
    }
  }

  async function pull({ handle, offset, max_bytes = DEFAULT_CHUNK }, client) {
    const entry = clients.get(client)?.get(handle)
    if (!entry) throw rpcError(ERROR.NOT_FOUND, 'not_found')
    if (!Number.isSafeInteger(offset) || offset < 0 || !Number.isSafeInteger(max_bytes) || max_bytes < 1) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    }
    const limit = Math.min(max_bytes, MAX_CHUNK)
    if (entry.last?.offset === offset) {
      // Replay the last chunk only when the new request can still bound it.
      // The transfer already consumed those bytes, so changing to a smaller
      // chunk size requires reopening the handle.
      if (entry.last.length > limit) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'retry max_bytes is smaller than the last chunk')
      }
      return entry.last
    }
    if (offset !== entry.offset || entry.last?.final) throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    if (entry.pulling) {
      // A concurrent pull may only replay the chunk that is actually in flight
      // at the same offset; any other position is a non-sequential request.
      if (offset !== entry.pullingOffset) throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
      if (entry.pullingLimit > limit) {
        throw rpcError(ERROR.GUARD_MISMATCH, 'max_bytes is smaller than the chunk being read')
      }
      return entry.pulling
    }

    async function read() {
      const bytes = entry.data ? entry.data.subarray(offset, offset + limit) : await readPart(entry, limit)
      entry.controller.signal.throwIfAborted()
      entry.hash.update(bytes)
      entry.offset += bytes.length
      const final = entry.data ? entry.offset >= entry.total : entry.ended
      if (entry.offset > entry.total || (final && entry.offset !== entry.total)) {
        throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
      }
      if (final && entry.data) {
        entry.data = null
        reservedImages -= entry.reserved
        entry.reserved = 0
      }
      entry.last = {
        offset, length: bytes.length, data_base64: Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength).toString('base64'), final,
        ...(final ? { total_size: entry.offset, sha256_hex: entry.hash.digest('hex') } : {}),
      }
      return entry.last
    }

    try {
      entry.pullingOffset = offset
      entry.pullingLimit = limit
      entry.pulling = read()
      return await entry.pulling
    } catch (error) {
      entry.pulling = null
      await close({ handle }, client)
      if (error.code === 'ATTACHMENT_NOT_FOUND') throw rpcError(ERROR.NOT_FOUND, 'not_found')
      throw error
    } finally {
      entry.pulling = null
      entry.pullingOffset = null
      entry.pullingLimit = 0
    }
  }

  return { 'attachment.open': open, 'attachment.pull': pull, 'attachment.close': close }
}
